//! Decoder for OpenAI Chat Completions streaming chunks.

use crate::sse::{Decoder, SseEvent};
use codeforme_core::{ProviderError, StopReason, StreamEvent};
use codeforme_usage::TokenUsage;
use serde_json::Value;
use std::collections::BTreeMap;

const DONE_SENTINEL: &str = "[DONE]";
const REASONING_FIELDS: [&str; 2] = ["reasoning_content", "reasoning"];

#[derive(Debug, Default)]
struct PendingTool {
    id: String,
    name: String,
    args: String,
}

#[derive(Debug, Default)]
pub struct OpenAiDecoder {
    tools: BTreeMap<u64, PendingTool>,
    finish: Option<String>,
    usage: Option<TokenUsage>,
    flushed: bool,
    /// Share of the prompt's bytes seen in a recent request, used to estimate cache reads
    /// when the server does not report them.
    prefix_ratio: f64,
}

impl OpenAiDecoder {
    pub fn with_prefix_ratio(prefix_ratio: f64) -> Self {
        OpenAiDecoder {
            prefix_ratio: prefix_ratio.clamp(0.0, 1.0),
            ..Default::default()
        }
    }
}

fn usage_of(u: &Value, prefix_ratio: f64) -> TokenUsage {
    let get = |p: &str| u.pointer(p).and_then(Value::as_u64).unwrap_or(0);
    let prompt = get("/prompt_tokens");
    let reported = u.pointer("/prompt_tokens_details/cached_tokens").is_some();
    let cached = get("/prompt_tokens_details/cached_tokens").min(prompt);
    // Only an absent field is estimated; a reported 0 is trusted. The estimate stays
    // inside `input`.
    let cache_read_est = if reported {
        0
    } else {
        ((prompt as f64 * prefix_ratio).round() as u64).min(prompt)
    };
    TokenUsage {
        // OpenAI's prompt_tokens includes cached tokens; ours is the uncached remainder.
        input: prompt - cached,
        cache_read: cached,
        output: get("/completion_tokens"),
        cache_read_est,
        ..Default::default()
    }
}

fn stop_reason(finish: Option<&str>, has_tools: bool) -> StopReason {
    match finish {
        // Some servers (Ollama) report "stop" or nothing even when tool calls were made.
        Some("stop") | None if has_tools => StopReason::ToolUse,
        Some("stop") | None => StopReason::EndTurn,
        Some("tool_calls" | "function_call") => StopReason::ToolUse,
        // Truncated or filtered output: any partial tool calls are unusable, so the
        // loop must see the real reason rather than running them.
        Some("length") => StopReason::MaxTokens,
        Some("content_filter") => StopReason::Refusal {
            category: Some("content_filter".into()),
        },
        Some(other) => StopReason::Other {
            reason: other.into(),
        },
    }
}

impl OpenAiDecoder {
    fn flush(&mut self) -> Vec<StreamEvent> {
        if self.flushed {
            return Vec::new();
        }
        self.flushed = true;
        let mut out = Vec::new();
        let has_tools = !self.tools.is_empty();
        for (index, t) in std::mem::take(&mut self.tools) {
            let id = if t.id.is_empty() {
                format!("call_{index}")
            } else {
                t.id
            };
            out.push(StreamEvent::ToolUseStart { id, name: t.name });
            if !t.args.is_empty() {
                out.push(StreamEvent::InputJsonDelta(t.args));
            }
            out.push(StreamEvent::ToolUseStop);
        }
        out.extend(self.usage.take().map(StreamEvent::Usage));
        out.push(StreamEvent::Stop {
            reason: stop_reason(self.finish.as_deref(), has_tools),
        });
        out
    }
}

impl Decoder for OpenAiDecoder {
    fn on_event(&mut self, ev: SseEvent) -> Result<Vec<StreamEvent>, ProviderError> {
        if ev.data.trim() == DONE_SENTINEL {
            return Ok(self.flush());
        }
        let v: Value = serde_json::from_str(&ev.data)
            .map_err(|e| ProviderError::Decode(format!("bad SSE JSON ({e}): {}", ev.data)))?;
        if let Some(err) = v.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(ProviderError::Stream(msg.to_string()));
        }
        let mut out = Vec::new();
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            self.usage = Some(usage_of(u, self.prefix_ratio));
        }
        let Some(choice) = v.pointer("/choices/0") else {
            return Ok(out);
        };
        let delta = choice.get("delta").unwrap_or(&Value::Null);
        // Servers disagree on the reasoning field: `reasoning_content` (DeepSeek, vLLM,
        // LM Studio) or `reasoning` (some OpenRouter/gpt-oss setups). It is unsigned, so it
        // is shown and counted but never sent back to the provider.
        let reasoning = REASONING_FIELDS
            .iter()
            .filter_map(|f| delta.get(f).and_then(Value::as_str))
            .find(|t| !t.is_empty());
        if let Some(t) = reasoning {
            out.push(StreamEvent::ThinkingDelta(t.into()));
        }
        if let Some(t) = delta
            .get("content")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            out.push(StreamEvent::TextDelta(t.into()));
        }
        for tc in delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let index = tc.get("index").and_then(Value::as_u64).unwrap_or(0);
            let t = self.tools.entry(index).or_default();
            if let Some(id) = tc.get("id").and_then(Value::as_str) {
                t.id = id.into();
            }
            if let Some(name) = tc.pointer("/function/name").and_then(Value::as_str) {
                t.name.push_str(name);
            }
            if let Some(args) = tc.pointer("/function/arguments").and_then(Value::as_str) {
                t.args.push_str(args);
            }
        }
        if let Some(f) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish = Some(f.into());
        }
        Ok(out)
    }

    fn on_end(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        // Tolerate servers that omit [DONE] as long as they sent a finish reason.
        if self.flushed || self.finish.is_some() {
            Ok(self.flush())
        } else {
            Err(ProviderError::Stream(
                "connection closed before the response finished".into(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::decode_str;
    use codeforme_core::Assembler;
    use serde_json::json;

    const TOOL_CALLS: &str = r#"data: {"id":"c","choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}

data: {"id":"c","choices":[{"index":0,"delta":{"content":"Let me look."},"finish_reason":null}]}

data: {"id":"c","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"read_file","arguments":""}}]},"finish_reason":null}]}

data: {"id":"c","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]},"finish_reason":null}]}

data: {"id":"c","choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"list_dir","arguments":"{}"}}]},"finish_reason":null}]}

data: {"id":"c","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":" \"a.rs\"}"}}]},"finish_reason":null}]}

data: {"id":"c","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}

data: {"id":"c","choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":30,"total_tokens":1030,"prompt_tokens_details":{"cached_tokens":600}}}

data: [DONE]

"#;

    const PLAIN_NO_DONE: &str = r#"data: {"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}

data: {"choices":[{"delta":{},"finish_reason":"length"}]}

"#;

    fn decode(fixture: &str, chunk: usize) -> Result<Vec<StreamEvent>, ProviderError> {
        decode_str(&mut OpenAiDecoder::default(), fixture, chunk)
    }

    #[test]
    fn streaming_tool_calls_and_usage() {
        for chunk in [1, 13, 100_000] {
            let mut a = Assembler::new();
            decode(TOOL_CALLS, chunk)
                .unwrap()
                .into_iter()
                .for_each(|e| a.push(e));
            let done = a.finish().unwrap();
            assert_eq!(done.stop, StopReason::ToolUse);
            assert_eq!(done.message.text(), "Let me look.");
            assert_eq!(done.calls.len(), 2);
            assert_eq!(done.calls[0].id, "call_a");
            assert_eq!(done.calls[0].input, Ok(json!({"path": "a.rs"})));
            assert_eq!(done.calls[1].name, "list_dir");
            // prompt_tokens includes cached tokens; input is only the remainder.
            let u = done.usage;
            assert_eq!((u.input, u.cache_read, u.output), (400, 600, 30));
        }
    }

    #[test]
    fn cache_read_estimate_only_when_server_omits_cached_tokens() {
        let usage = |details: &str| {
            serde_json::from_str::<Value>(&format!(
                r#"{{"prompt_tokens":1000,"completion_tokens":5{details}}}"#
            ))
            .unwrap()
        };
        // (usage details, expected (input, cache_read, cache_read_est))
        for (details, want) in [
            ("", (1000, 0, 800)),
            (r#","prompt_tokens_details":{}"#, (1000, 0, 800)),
            (
                r#","prompt_tokens_details":{"cached_tokens":0}"#,
                (1000, 0, 0),
            ),
            (
                r#","prompt_tokens_details":{"cached_tokens":600}"#,
                (400, 600, 0),
            ),
        ] {
            let u = usage_of(&usage(details), 0.8);
            assert_eq!((u.input, u.cache_read, u.cache_read_est), want, "{details}");
        }
        assert_eq!(usage_of(&usage(""), 3.0).cache_read_est, 1000);
    }

    #[test]
    fn missing_done_and_length_finish() {
        let evs = decode(PLAIN_NO_DONE, 7).unwrap();
        assert_eq!(
            evs.last(),
            Some(&StreamEvent::Stop {
                reason: StopReason::MaxTokens
            })
        );
    }

    #[test]
    fn reasoning_fields_become_thinking_and_are_not_text() {
        for field in ["reasoning_content", "reasoning"] {
            let fixture = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"{field}\":\"let me \"}}}}]}}\n\n\
                 data: {{\"choices\":[{{\"delta\":{{\"{field}\":\"think\"}}}}]}}\n\n\
                 data: {{\"choices\":[{{\"delta\":{{\"content\":\"answer\"}}}}]}}\n\n\
                 data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
                 data: [DONE]\n\n"
            );
            let mut a = Assembler::new();
            decode(&fixture, 11)
                .unwrap()
                .into_iter()
                .for_each(|e| a.push(e));
            let done = a.finish().unwrap();
            assert_eq!(done.message.text(), "answer", "{field}");
            assert_eq!(
                done.message.content[0],
                codeforme_core::ContentBlock::Thinking {
                    thinking: "let me think".into(),
                    signature: String::new()
                },
                "{field}"
            );
        }
    }

    #[test]
    fn truncated_output_with_partial_tool_calls_is_not_tool_use() {
        let fixture = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"function\":{\"name\":\"n\",\"arguments\":\"{\\\"a\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let evs = decode(fixture, 100).unwrap();
        assert_eq!(
            evs.last(),
            Some(&StreamEvent::Stop {
                reason: StopReason::MaxTokens
            })
        );
    }

    #[test]
    fn truncated_stream_and_error_chunk_fail() {
        assert!(
            decode(
                "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n",
                100
            )
            .is_err()
        );
        let e = decode("data: {\"error\":{\"message\":\"rate\"}}\n\n", 100).unwrap_err();
        assert!(e.to_string().contains("rate"));
    }

    #[test]
    fn stop_reason_table() {
        for (finish, tools, want) in [
            (Some("stop"), false, StopReason::EndTurn),
            (Some("stop"), true, StopReason::ToolUse),
            (Some("tool_calls"), true, StopReason::ToolUse),
            (Some("length"), false, StopReason::MaxTokens),
            (Some("length"), true, StopReason::MaxTokens),
            (None, true, StopReason::ToolUse),
            (
                Some("content_filter"),
                true,
                StopReason::Refusal {
                    category: Some("content_filter".into()),
                },
            ),
            (
                Some("content_filter"),
                false,
                StopReason::Refusal {
                    category: Some("content_filter".into()),
                },
            ),
            (Some("x"), false, StopReason::Other { reason: "x".into() }),
        ] {
            assert_eq!(stop_reason(finish, tools), want);
        }
    }
}
