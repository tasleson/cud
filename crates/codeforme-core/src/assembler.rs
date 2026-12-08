//! Rebuilds an assistant [`Message`] from normalized stream events.

use crate::message::{ContentBlock, Message, StopReason};
use crate::provider::{ProviderError, StreamEvent};
use codeforme_usage::TokenUsage;
use serde_json::{Map, Value};

/// A tool call whose input JSON may have failed to parse.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// `Err` carries a parse/shape error for the model to read.
    pub input: Result<Value, String>,
}

#[derive(Debug)]
struct OpenTool {
    id: String,
    name: String,
    json: String,
}

#[derive(Debug, Default)]
pub struct Assembler {
    blocks: Vec<ContentBlock>,
    calls: Vec<ToolCall>,
    open_tool: Option<OpenTool>,
    /// Last thinking block can still receive deltas (no signature yet).
    thinking_open: bool,
    usage: TokenUsage,
    stop: Option<StopReason>,
    /// The server sent at least one usage snapshot.
    saw_usage: bool,
    /// Characters of model output seen so far (text, reasoning, tool names and input).
    streamed_chars: u64,
}

/// Parse tool input defensively: empty means `{}`, anything but an object is an error.
pub fn parse_tool_input(raw: &str) -> Result<Value, String> {
    if raw.trim().is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(v @ Value::Object(_)) => Ok(v),
        Ok(other) => Err(format!(
            "tool input must be a JSON object, got {}",
            kind(&other)
        )),
        Err(e) => Err(format!("invalid JSON in tool input: {e}")),
    }
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

impl Assembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, ev: StreamEvent) {
        let chars = |s: &str| s.chars().count() as u64;
        match &ev {
            StreamEvent::TextDelta(t)
            | StreamEvent::ThinkingDelta(t)
            | StreamEvent::InputJsonDelta(t) => self.streamed_chars += chars(t),
            StreamEvent::ToolUseStart { name, .. } => self.streamed_chars += chars(name),
            StreamEvent::Usage(_) => self.saw_usage = true,
            _ => {}
        }
        match ev {
            StreamEvent::TextDelta(t) => {
                self.thinking_open = false;
                match self.blocks.last_mut() {
                    Some(ContentBlock::Text { text }) if self.open_tool.is_none() => {
                        text.push_str(&t)
                    }
                    _ => self.blocks.push(ContentBlock::Text { text: t }),
                }
            }
            StreamEvent::ThinkingDelta(t) => {
                match self.blocks.last_mut() {
                    Some(ContentBlock::Thinking { thinking, .. }) if self.thinking_open => {
                        thinking.push_str(&t)
                    }
                    _ => self.blocks.push(ContentBlock::Thinking {
                        thinking: t,
                        signature: String::new(),
                    }),
                }
                self.thinking_open = true;
            }
            StreamEvent::SignatureDelta(s) => {
                match self.blocks.last_mut() {
                    Some(ContentBlock::Thinking { signature, .. }) => signature.push_str(&s),
                    _ => self.blocks.push(ContentBlock::Thinking {
                        thinking: String::new(),
                        signature: s,
                    }),
                }
                self.thinking_open = false;
            }
            StreamEvent::RedactedThinking(data) => {
                self.thinking_open = false;
                self.blocks.push(ContentBlock::RedactedThinking { data });
            }
            StreamEvent::ToolUseStart { id, name } => {
                self.thinking_open = false;
                self.finish_tool();
                self.open_tool = Some(OpenTool {
                    id,
                    name,
                    json: String::new(),
                });
            }
            StreamEvent::InputJsonDelta(d) => {
                if let Some(t) = &mut self.open_tool {
                    t.json.push_str(&d);
                }
            }
            StreamEvent::ToolUseStop => self.finish_tool(),
            StreamEvent::Usage(u) => self.usage.merge_max(&u),
            StreamEvent::Stop { reason } => {
                self.finish_tool();
                self.stop = Some(reason);
            }
        }
    }

    fn finish_tool(&mut self) {
        if let Some(t) = self.open_tool.take() {
            let input = parse_tool_input(&t.json);
            // The API requires an object in history even if the model sent garbage.
            let echoed = input.clone().unwrap_or_else(|_| Value::Object(Map::new()));
            self.blocks.push(ContentBlock::ToolUse {
                id: t.id.clone(),
                name: t.name.clone(),
                input: echoed,
            });
            self.calls.push(ToolCall {
                id: t.id,
                name: t.name,
                input,
            });
        }
    }

    /// The text streamed so far, if there is any: what a cancelled turn showed the user.
    pub fn partial_text(&self) -> Option<String> {
        let text: String = self
            .blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        (!text.trim().is_empty()).then_some(text)
    }

    pub fn usage(&self) -> TokenUsage {
        self.usage
    }

    /// Whether the server reported any usage for this response.
    pub fn saw_usage(&self) -> bool {
        self.saw_usage
    }

    /// Characters of output streamed so far; the basis for output token estimates.
    pub fn streamed_chars(&self) -> u64 {
        self.streamed_chars
    }

    /// Finish; errors if the stream never reported a stop reason.
    pub fn finish(mut self) -> Result<Assembled, ProviderError> {
        self.finish_tool();
        let stop = self
            .stop
            .ok_or_else(|| ProviderError::Stream("stream ended without a stop reason".into()))?;
        Ok(Assembled {
            message: Message::assistant(self.blocks),
            calls: self.calls,
            usage: self.usage,
            saw_usage: self.saw_usage,
            streamed_chars: self.streamed_chars,
            stop,
        })
    }
}

#[derive(Debug)]
pub struct Assembled {
    pub message: Message,
    pub calls: Vec<ToolCall>,
    pub usage: TokenUsage,
    pub saw_usage: bool,
    pub streamed_chars: u64,
    pub stop: StopReason,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_input_table() {
        for (raw, ok) in [
            ("", Some(json!({}))),
            ("  ", Some(json!({}))),
            (r#"{"a":1}"#, Some(json!({"a":1}))),
            (r#"{"a":"#, None),
            ("[1]", None),
            ("\"s\"", None),
            ("not json", None),
        ] {
            assert_eq!(parse_tool_input(raw).ok(), ok, "{raw:?}");
        }
    }

    #[test]
    fn assembles_thinking_text_and_split_tool_input() {
        let mut a = Assembler::new();
        for ev in [
            StreamEvent::ThinkingDelta("a".into()),
            StreamEvent::ThinkingDelta("b".into()),
            StreamEvent::SignatureDelta("sig".into()),
            StreamEvent::TextDelta("hi ".into()),
            StreamEvent::TextDelta("there".into()),
            StreamEvent::ToolUseStart {
                id: "t1".into(),
                name: "read_file".into(),
            },
            StreamEvent::InputJsonDelta("{\"pa".into()),
            StreamEvent::InputJsonDelta("th\":\"x\"}".into()),
            StreamEvent::ToolUseStop,
            StreamEvent::Usage(TokenUsage {
                input: 3,
                ..Default::default()
            }),
            StreamEvent::Usage(TokenUsage {
                output: 9,
                ..Default::default()
            }),
            StreamEvent::Stop {
                reason: StopReason::ToolUse,
            },
        ] {
            a.push(ev);
        }
        let done = a.finish().unwrap();
        assert_eq!(
            done.message.content,
            vec![
                ContentBlock::Thinking {
                    thinking: "ab".into(),
                    signature: "sig".into()
                },
                ContentBlock::Text {
                    text: "hi there".into()
                },
                ContentBlock::ToolUse {
                    id: "t1".into(),
                    name: "read_file".into(),
                    input: json!({"path":"x"})
                },
            ]
        );
        assert_eq!((done.usage.input, done.usage.output), (3, 9));
        assert_eq!(done.calls[0].input, Ok(json!({"path":"x"})));
    }

    #[test]
    fn missing_stop_is_an_error() {
        assert!(Assembler::new().finish().is_err());
    }
}
