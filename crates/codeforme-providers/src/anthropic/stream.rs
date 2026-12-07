//! Decoder for Anthropic streaming events.

use crate::sse::{Decoder, SseEvent};
use codeforme_core::{ProviderError, StopReason, StreamEvent};
use codeforme_usage::TokenUsage;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Default, Deserialize)]
struct CacheCreation {
    #[serde(default)]
    ephemeral_5m_input_tokens: u64,
    #[serde(default)]
    ephemeral_1h_input_tokens: u64,
}

/// Usage as sent on the wire; every field is optional because `message_delta`
/// repeats only some of them.
#[derive(Debug, Default, Deserialize)]
struct WireUsage {
    input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation: Option<CacheCreation>,
}

/// Fold a wire snapshot into the running totals.
///
/// Plain counters are cumulative, so take the max. The cache-write group is
/// different: the aggregate (`cache_creation_input_tokens`) and the per-TTL split
/// (`cache_creation`) describe the same tokens, so they must be updated together
/// or the same tokens get billed twice (a per-field max of a start split of 60+40
/// and a delta aggregate of 100 would yield 140).
fn apply_usage(cur: &mut TokenUsage, w: WireUsage) {
    let max = |cur: &mut u64, new: Option<u64>| *cur = (*cur).max(new.unwrap_or(0));
    max(&mut cur.input, w.input_tokens);
    max(&mut cur.cache_read, w.cache_read_input_tokens);
    max(&mut cur.output, w.output_tokens);
    if let Some(c) = w.cache_creation {
        cur.cache_write_5m = c.ephemeral_5m_input_tokens;
        cur.cache_write_1h = c.ephemeral_1h_input_tokens;
    } else if let Some(total) = w.cache_creation_input_tokens {
        // An aggregate-only snapshot keeps an earlier split that already sums to it;
        // otherwise all writes are the default 5m TTL.
        if cur.cache_write() != total {
            cur.cache_write_5m = total;
            cur.cache_write_1h = 0;
        }
    }
}

fn stop_reason(reason: &str, category: Option<String>) -> StopReason {
    match reason {
        "end_turn" => StopReason::EndTurn,
        "max_tokens" => StopReason::MaxTokens,
        "tool_use" => StopReason::ToolUse,
        "stop_sequence" => StopReason::StopSequence,
        "refusal" => StopReason::Refusal { category },
        "pause_turn" => StopReason::PauseTurn,
        other => StopReason::Other {
            reason: other.to_string(),
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    ToolUse,
    Other,
}

#[derive(Debug, Default)]
pub struct AnthropicDecoder {
    usage: TokenUsage,
    blocks: HashMap<u64, BlockKind>,
    stop: Option<StopReason>,
    stopped: bool,
}

fn str_at<'a>(v: &'a Value, ptr: &str) -> Option<&'a str> {
    v.pointer(ptr).and_then(Value::as_str)
}

impl AnthropicDecoder {
    fn usage_event(&mut self, v: Option<&Value>) -> Option<StreamEvent> {
        let wire: WireUsage = serde_json::from_value(v?.clone()).ok()?;
        apply_usage(&mut self.usage, wire);
        Some(StreamEvent::Usage(self.usage))
    }
}

impl Decoder for AnthropicDecoder {
    fn on_event(&mut self, ev: SseEvent) -> Result<Vec<StreamEvent>, ProviderError> {
        let v: Value = serde_json::from_str(&ev.data)
            .map_err(|e| ProviderError::Decode(format!("bad SSE JSON ({e}): {}", ev.data)))?;
        let kind = v
            .get("type")
            .and_then(Value::as_str)
            .or(ev.event.as_deref())
            .unwrap_or("");
        let index = v.get("index").and_then(Value::as_u64).unwrap_or(0);
        let mut out = Vec::new();
        match kind {
            "message_start" => out.extend(self.usage_event(v.pointer("/message/usage"))),
            "content_block_start" => {
                let block = v.get("content_block").unwrap_or(&Value::Null);
                match str_at(block, "/type") {
                    Some("text") => {
                        self.blocks.insert(index, BlockKind::Other);
                        if let Some(t) = str_at(block, "/text").filter(|t| !t.is_empty()) {
                            out.push(StreamEvent::TextDelta(t.into()));
                        }
                    }
                    Some("thinking") => {
                        self.blocks.insert(index, BlockKind::Other);
                        if let Some(t) = str_at(block, "/thinking").filter(|t| !t.is_empty()) {
                            out.push(StreamEvent::ThinkingDelta(t.into()));
                        }
                    }
                    Some("redacted_thinking") => {
                        self.blocks.insert(index, BlockKind::Other);
                        out.push(StreamEvent::RedactedThinking(
                            str_at(block, "/data").unwrap_or_default().into(),
                        ));
                    }
                    Some("tool_use") => {
                        self.blocks.insert(index, BlockKind::ToolUse);
                        out.push(StreamEvent::ToolUseStart {
                            id: str_at(block, "/id").unwrap_or_default().into(),
                            name: str_at(block, "/name").unwrap_or_default().into(),
                        });
                    }
                    _ => {
                        self.blocks.insert(index, BlockKind::Other);
                    }
                }
            }
            "content_block_delta" => {
                let d = v.get("delta").unwrap_or(&Value::Null);
                match str_at(d, "/type") {
                    Some("text_delta") => out.push(StreamEvent::TextDelta(
                        str_at(d, "/text").unwrap_or_default().into(),
                    )),
                    Some("thinking_delta") => out.push(StreamEvent::ThinkingDelta(
                        str_at(d, "/thinking").unwrap_or_default().into(),
                    )),
                    Some("signature_delta") => out.push(StreamEvent::SignatureDelta(
                        str_at(d, "/signature").unwrap_or_default().into(),
                    )),
                    Some("input_json_delta") => out.push(StreamEvent::InputJsonDelta(
                        str_at(d, "/partial_json").unwrap_or_default().into(),
                    )),
                    _ => {} // unknown delta kinds are ignored for forward compatibility
                }
            }
            "content_block_stop" => {
                if self.blocks.remove(&index) == Some(BlockKind::ToolUse) {
                    out.push(StreamEvent::ToolUseStop);
                }
            }
            "message_delta" => {
                if let Some(r) = str_at(&v, "/delta/stop_reason") {
                    let category = str_at(&v, "/delta/stop_details/category").map(str::to_owned);
                    self.stop = Some(stop_reason(r, category));
                }
                out.extend(self.usage_event(v.get("usage")));
            }
            "message_stop" => {
                self.stopped = true;
                let reason = self.stop.take().ok_or_else(|| {
                    ProviderError::Stream("message_stop without a stop_reason".into())
                })?;
                out.push(StreamEvent::Stop { reason });
            }
            // A mid-stream error (e.g. overloaded_error) is surfaced, not retried: output
            // may already have been shown to the user and tools may have been scheduled,
            // so silently replaying the request could duplicate visible text.
            "error" => {
                let ty = str_at(&v, "/error/type").unwrap_or("error");
                let msg = str_at(&v, "/error/message").unwrap_or("unknown error");
                return Err(ProviderError::Stream(format!("{ty}: {msg}")));
            }
            _ => {} // ping and unknown events
        }
        Ok(out)
    }

    fn on_end(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        if self.stopped {
            Ok(Vec::new())
        } else {
            Err(ProviderError::Stream(
                "connection closed before message_stop".into(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::decode_str;
    use codeforme_core::{Assembler, ContentBlock};
    use serde_json::json;

    const TOOL_USE: &str = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-opus-5-5","stop_reason":null,"usage":{"input_tokens":12,"cache_creation_input_tokens":100,"cache_read_input_tokens":900,"output_tokens":1,"cache_creation":{"ephemeral_5m_input_tokens":60,"ephemeral_1h_input_tokens":40}}}}

event: ping
data: {"type": "ping"}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Reading "}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"it."}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"read_file","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\": \"src/ma"}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"in.rs\", \"offset\""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":": 5}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":42}}

event: message_stop
data: {"type":"message_stop"}

"#;

    const THINKING: &str = r#"event: message_start
data: {"type":"message_start","message":{"usage":{"input_tokens":5,"cache_creation_input_tokens":7,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me "}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"think."}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"EqQBCkYI"}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"+/AB=="}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"ENCRYPTED"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: content_block_start
data: {"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"Done."}}

event: content_block_stop
data: {"type":"content_block_stop","index":2}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":20}}

event: message_stop
data: {"type":"message_stop"}

"#;

    const REFUSAL: &str = r#"event: message_start
data: {"type":"message_start","message":{"usage":{"input_tokens":3,"output_tokens":0}}}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{"category":"cyber"}},"usage":{"output_tokens":0}}

event: message_stop
data: {"type":"message_stop"}

"#;

    const ERROR: &str = r#"event: message_start
data: {"type":"message_start","message":{"usage":{"input_tokens":3,"output_tokens":0}}}

event: error
data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}

"#;

    const TRUNCATED: &str =
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{}}\n\n";

    fn decode(fixture: &str, chunk: usize) -> Result<Vec<StreamEvent>, ProviderError> {
        decode_str(&mut AnthropicDecoder::default(), fixture, chunk)
    }

    fn assemble(events: Vec<StreamEvent>) -> codeforme_core::Assembled {
        let mut a = Assembler::new();
        events.into_iter().for_each(|e| a.push(e));
        a.finish().unwrap()
    }

    #[test]
    fn tool_use_with_split_input_json() {
        // Chunk sizes exercise SSE framing splits at every position class.
        for chunk in [1, 5, 64, 100_000] {
            let done = assemble(decode(TOOL_USE, chunk).unwrap());
            assert_eq!(done.stop, StopReason::ToolUse);
            assert_eq!(done.message.text(), "Reading it.");
            assert_eq!(done.calls.len(), 1);
            assert_eq!(done.calls[0].name, "read_file");
            assert_eq!(
                done.calls[0].input,
                Ok(json!({"path": "src/main.rs", "offset": 5}))
            );
            let u = done.usage;
            assert_eq!(
                (
                    u.input,
                    u.cache_write_5m,
                    u.cache_write_1h,
                    u.cache_read,
                    u.output
                ),
                (12, 60, 40, 900, 42)
            );
        }
    }

    #[test]
    fn thinking_signature_and_redacted_roundtrip() {
        let done = assemble(decode(THINKING, 17).unwrap());
        assert_eq!(
            done.message.content,
            vec![
                ContentBlock::Thinking {
                    thinking: "Let me think.".into(),
                    signature: "EqQBCkYI+/AB==".into()
                },
                ContentBlock::RedactedThinking {
                    data: "ENCRYPTED".into()
                },
                ContentBlock::Text {
                    text: "Done.".into()
                },
            ]
        );
        assert_eq!(done.stop, StopReason::EndTurn);
        // No cache_creation breakdown: all writes count as 5m.
        assert_eq!(
            (
                done.usage.cache_write_5m,
                done.usage.cache_write_1h,
                done.usage.output
            ),
            (7, 0, 20)
        );
    }

    #[test]
    fn cache_write_split_and_aggregate_are_not_double_counted() {
        // (message_start usage, message_delta usage, expected (5m, 1h))
        let cases = [
            // The reported bug: start has the split, delta repeats only the total.
            (
                r#"{"input_tokens":1,"cache_creation_input_tokens":100,"cache_creation":{"ephemeral_5m_input_tokens":60,"ephemeral_1h_input_tokens":40}}"#,
                r#"{"output_tokens":9,"cache_creation_input_tokens":100}"#,
                (60, 40),
            ),
            // Delta carries its own split: newest wins.
            (
                r#"{"cache_creation_input_tokens":100}"#,
                r#"{"output_tokens":9,"cache_creation":{"ephemeral_5m_input_tokens":70,"ephemeral_1h_input_tokens":30}}"#,
                (70, 30),
            ),
            // Aggregate only, twice: counted once.
            (
                r#"{"cache_creation_input_tokens":100}"#,
                r#"{"cache_creation_input_tokens":100}"#,
                (100, 0),
            ),
            // Aggregate grew and no split on record: all 5m.
            (
                r#"{"cache_creation_input_tokens":10}"#,
                r#"{"cache_creation_input_tokens":25}"#,
                (25, 0),
            ),
        ];
        for (start, delta, want) in cases {
            let fixture = format!(
                "data: {{\"type\":\"message_start\",\"message\":{{\"usage\":{start}}}}}\n\n\
                 data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{delta}}}\n\n\
                 data: {{\"type\":\"message_stop\"}}\n\n"
            );
            let u = assemble(decode(&fixture, 1000).unwrap()).usage;
            assert_eq!(
                (u.cache_write_5m, u.cache_write_1h),
                want,
                "{start} / {delta}"
            );
        }
    }

    #[test]
    fn refusal_carries_category() {
        let done = assemble(decode(REFUSAL, 9).unwrap());
        assert_eq!(
            done.stop,
            StopReason::Refusal {
                category: Some("cyber".into())
            }
        );
    }

    #[test]
    fn error_and_truncation_are_errors() {
        let e = decode(ERROR, 1000).unwrap_err().to_string();
        assert!(
            e.contains("overloaded_error") && e.contains("Overloaded"),
            "{e}"
        );
        assert!(decode(TRUNCATED, 1000).is_err());
    }

    #[test]
    fn stop_reason_table() {
        for (raw, want) in [
            ("end_turn", StopReason::EndTurn),
            ("max_tokens", StopReason::MaxTokens),
            ("tool_use", StopReason::ToolUse),
            ("stop_sequence", StopReason::StopSequence),
            ("pause_turn", StopReason::PauseTurn),
            (
                "weird",
                StopReason::Other {
                    reason: "weird".into(),
                },
            ),
        ] {
            assert_eq!(stop_reason(raw, None), want);
        }
    }
}
