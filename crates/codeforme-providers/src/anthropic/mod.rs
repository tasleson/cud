//! Anthropic Messages API over raw HTTP + SSE.

mod stream;

use crate::common::{build_client, join_url, redact, resolve_api_key, sensitive_header};
use crate::retry::{RetryPolicy, send_with_retry};
use crate::sse::decode_response;
use async_trait::async_trait;
use codeforme_core::{
    ChatRequest, ContentBlock, EventStream, Message, Provider, ProviderError, Role,
};
use serde_json::{Value, json};
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

pub use stream::AnthropicDecoder;

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub const MESSAGES_PATH: &str = "/v1/messages";
pub const API_VERSION: &str = "2026-10-21";
pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
/// Applied when the caller does not set an output cap.
pub const DEFAULT_MAX_TOKENS: u32 = 64_000;
pub const DEFAULT_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";
pub const HEADER_API_KEY: &str = "x-api-key";
pub const HEADER_VERSION: &str = "anthropic-version";
pub const HEADER_BETA: &str = "anthropic-beta";
pub const BETA_SERVER_SIDE_FALLBACK: &str = "server-side-fallback-2026-07-01";
const READ_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Effort {
    Low,
    Medium,
    #[default]
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub const ALL: [&'static str; 5] = ["low", "medium", "high", "xhigh", "max"];

    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

impl FromStr for Effort {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "low" => Ok(Effort::Low),
            "medium" => Ok(Effort::Medium),
            "high" => Ok(Effort::High),
            "xhigh" => Ok(Effort::Xhigh),
            "max" => Ok(Effort::Max),
            other => Err(format!(
                "unknown effort `{other}` (expected one of: {})",
                Effort::ALL.join(", ")
            )),
        }
    }
}

#[derive(Clone)]
pub struct AnthropicConfig {
    pub base_url: String,
    /// Environment variable holding the API key.
    pub api_key_env: String,
    /// Explicit key; takes precedence over the environment (tests).
    pub api_key: Option<String>,
    pub effort: Effort,
    /// Ask the server to fall back to another model on refusal.
    pub server_side_fallback: bool,
    pub retry: RetryPolicy,
}

impl fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicConfig")
            .field("base_url", &self.base_url)
            .field("api_key_env", &self.api_key_env)
            .field("api_key", &redact(&self.api_key))
            .field("effort", &self.effort)
            .field("server_side_fallback", &self.server_side_fallback)
            .field("retry", &self.retry)
            .finish()
    }
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        AnthropicConfig {
            base_url: DEFAULT_BASE_URL.into(),
            api_key_env: DEFAULT_API_KEY_ENV.into(),
            api_key: None,
            effort: Effort::default(),
            server_side_fallback: true,
            retry: RetryPolicy::default(),
        }
    }
}

pub struct AnthropicProvider {
    client: reqwest::Client,
    config: AnthropicConfig,
    api_key: reqwest::header::HeaderValue,
}

impl fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl AnthropicProvider {
    pub fn new(config: AnthropicConfig) -> Result<Self, ProviderError> {
        let key = resolve_api_key(&config.api_key, Some(&config.api_key_env))?
            .expect("a key is required when an env var is given");
        let api_key = sensitive_header(&key)?;
        Ok(AnthropicProvider {
            client: build_client(READ_TIMEOUT)?,
            config,
            api_key,
        })
    }

    fn url(&self) -> String {
        join_url(&self.config.base_url, MESSAGES_PATH)
    }
}

fn block_json(b: &ContentBlock) -> Option<Value> {
    Some(match b {
        ContentBlock::Text { text } => json!({"type": "text", "text": text}),
        // Thinking must be echoed unchanged; one without a signature is not ours to send.
        ContentBlock::Thinking {
            thinking,
            signature,
        } if !signature.is_empty() => {
            json!({"type": "thinking", "thinking": thinking, "signature": signature})
        }
        ContentBlock::Thinking { .. } => return None,
        ContentBlock::RedactedThinking { data } => {
            json!({"type": "redacted_thinking", "data": data})
        }
        ContentBlock::ToolUse { id, name, input } => {
            json!({"type": "tool_use", "id": id, "name": name, "input": input})
        }
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => {
            let mut v =
                json!({"type": "tool_result", "tool_use_id": tool_use_id, "content": content});
            if *is_error {
                v["is_error"] = json!(true);
            }
            v
        }
    })
}

fn message_json(m: &Message) -> Option<Value> {
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let content: Vec<Value> = m.content.iter().filter_map(block_json).collect();
    // The API rejects empty content (e.g. a turn that held only unsigned thinking).
    (!content.is_empty()).then(|| json!({"role": role, "content": content}))
}

/// Join adjacent messages of one role into a single message, keeping the order of their
/// blocks (so tool results that lead a user message still do). The API wants alternating
/// roles, and the history can hold two user messages in a row after a crash or a cancel.
/// This only shapes the request; the stored history is not touched, and the result depends
/// on nothing but the messages, so the cached prefix stays byte-stable.
fn merge_same_role(messages: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for m in messages {
        match out.last_mut() {
            Some(last) if last["role"] == m["role"] => {
                let more = m["content"].as_array().cloned().unwrap_or_default();
                if let Some(content) = last["content"].as_array_mut() {
                    content.extend(more);
                }
            }
            _ => out.push(m),
        }
    }
    out
}

/// Build the request body. Deliberately never sets temperature/top_p/top_k or
/// `tool_choice` (both rejected by current models); tools are sent in the order given,
/// which the caller keeps sorted so the cached prefix is byte-stable.
pub fn build_request_body(req: &ChatRequest, config: &AnthropicConfig) -> Value {
    let system = if req.hints.cache_system {
        // an explicit breakpoint: a later request with the same system prompt and another
        // ending still reads it from the cache
        json!([{"type": "text", "text": req.system, "cache_control": {"type": "ephemeral"}}])
    } else {
        json!(req.system)
    };
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        "stream": true,
        "system": system,
        "thinking": {"type": "adaptive"},
        "output_config": {"effort": config.effort.as_str()},
        "cache_control": {"type": "ephemeral"},
        "messages": merge_same_role(req.messages.iter().filter_map(message_json).collect()),
    });
    if req.hints.no_thinking {
        // a plain request: nothing may eat into a small `max_tokens`
        let fields = body.as_object_mut().expect("the body is an object");
        fields.remove("thinking");
        fields.remove("output_config");
    }
    if !req.tools.is_empty() {
        body["tools"] = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema,
                    "eager_input_streaming": true,
                })
            })
            .collect::<Vec<_>>()
            .into();
    }
    if config.server_side_fallback {
        body["fallbacks"] = json!("default");
    }
    body
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic"
    }

    async fn stream(&self, request: ChatRequest) -> Result<EventStream, ProviderError> {
        let body = build_request_body(&request, &self.config);
        let url = self.url();
        let resp = send_with_retry(&self.config.retry, || {
            let mut rb = self
                .client
                .post(&url)
                .header(HEADER_API_KEY, self.api_key.clone())
                .header(HEADER_VERSION, API_VERSION)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .json(&body);
            if self.config.server_side_fallback {
                rb = rb.header(HEADER_BETA, BETA_SERVER_SIDE_FALLBACK);
            }
            rb
        })
        .await?;
        Ok(decode_response(resp, AnthropicDecoder::default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codeforme_core::ToolSpec;

    fn req() -> ChatRequest {
        ChatRequest {
            model: DEFAULT_MODEL.into(),
            system: "sys".into(),
            messages: vec![
                Message::user_text("hi"),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        thinking: "t".into(),
                        signature: "sig".into(),
                    },
                    ContentBlock::ToolUse {
                        id: "a".into(),
                        name: "n".into(),
                        input: json!({"x": 1}),
                    },
                ]),
                Message::user(vec![ContentBlock::ToolResult {
                    tool_use_id: "a".into(),
                    content: "boom".into(),
                    is_error: true,
                }]),
            ],
            tools: vec![ToolSpec {
                name: "n".into(),
                description: "d".into(),
                input_schema: json!({"type": "object"}),
            }],
            max_tokens: None,
            hints: Default::default(),
        }
    }

    #[test]
    fn body_has_required_fields_and_none_of_the_forbidden() {
        let body = build_request_body(&req(), &AnthropicConfig::default());
        assert_eq!(body["stream"], true);
        assert_eq!(body["max_tokens"], 64_000);
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
        assert_eq!(body["output_config"], json!({"effort": "high"}));
        assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(body["fallbacks"], "default");
        assert_eq!(body["tools"][0]["eager_input_streaming"], true);
        for forbidden in ["temperature", "top_p", "top_k", "tool_choice"] {
            assert!(body.get(forbidden).is_none(), "{forbidden}");
        }
        assert_eq!(
            body["messages"][1]["content"][0],
            json!({"type": "thinking", "thinking": "t", "signature": "sig"})
        );
        assert_eq!(body["messages"][2]["content"][0]["is_error"], true);
    }

    #[test]
    fn hints_mark_the_system_prompt_and_drop_thinking() {
        let plain = build_request_body(&req(), &AnthropicConfig::default());
        assert_eq!(plain["system"], "sys");
        let mut r = req();
        r.hints = codeforme_core::RequestHints {
            cache_system: true,
            no_thinking: true,
        };
        let body = build_request_body(&r, &AnthropicConfig::default());
        assert_eq!(
            body["system"],
            json!([{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}])
        );
        assert!(body.get("thinking").is_none() && body.get("output_config").is_none());
        // the rest of the request is untouched
        assert_eq!(body["messages"], plain["messages"]);
    }

    #[test]
    fn explicit_max_tokens_and_empty_messages() {
        let mut r = req();
        r.max_tokens = Some(123);
        r.messages.insert(
            1,
            Message::assistant(vec![ContentBlock::Thinking {
                thinking: "x".into(),
                signature: String::new(),
            }]),
        );
        let body = build_request_body(&r, &AnthropicConfig::default());
        assert_eq!(body["max_tokens"], 123);
        // The unsigned-thinking-only message is dropped: user, assistant, user remain.
        assert_eq!(body["messages"].as_array().unwrap().len(), 3);
    }

    /// (role, blocks as text or `result:id`) per message in, the same out after merging.
    type Shape = Vec<(Role, Vec<&'static str>)>;

    /// The same as (role name, blocks) after merging.
    type Expected = Vec<(&'static str, Vec<&'static str>)>;

    fn shaped(shape: &Shape) -> Vec<Message> {
        shape
            .iter()
            .map(|(role, blocks)| Message {
                role: *role,
                content: blocks
                    .iter()
                    .map(|b| match b.strip_prefix("result:") {
                        Some(id) => ContentBlock::ToolResult {
                            tool_use_id: id.into(),
                            content: "r".into(),
                            is_error: false,
                        },
                        None => ContentBlock::Text { text: (*b).into() },
                    })
                    .collect(),
            })
            .collect()
    }

    fn body_shape(messages: Vec<Message>) -> Vec<(String, Vec<String>)> {
        let r = ChatRequest { messages, ..req() };
        let body = build_request_body(&r, &AnthropicConfig::default());
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                let blocks = m["content"].as_array().unwrap().iter().map(|b| {
                    match b["type"].as_str().unwrap() {
                        "tool_result" => format!("result:{}", b["tool_use_id"].as_str().unwrap()),
                        _ => b["text"].as_str().unwrap().to_string(),
                    }
                });
                (m["role"].as_str().unwrap().to_string(), blocks.collect())
            })
            .collect()
    }

    #[test]
    fn adjacent_messages_of_one_role_are_merged_in_block_order() {
        use Role::{Assistant as A, User as U};
        let cases: Vec<(Shape, Expected)> = vec![
            // nothing adjacent: unchanged
            (
                vec![(U, vec!["a"]), (A, vec!["b"]), (U, vec!["c"])],
                vec![
                    ("user", vec!["a"]),
                    ("assistant", vec!["b"]),
                    ("user", vec!["c"]),
                ],
            ),
            // two users in a row (a cancelled turn, then a new prompt)
            (
                vec![(U, vec!["a"]), (U, vec!["b"]), (A, vec!["c"])],
                vec![("user", vec!["a", "b"]), ("assistant", vec!["c"])],
            ),
            // tool results stay ahead of the text that follows them
            (
                vec![(A, vec!["x"]), (U, vec!["result:t1"]), (U, vec!["note"])],
                vec![
                    ("assistant", vec!["x"]),
                    ("user", vec!["result:t1", "note"]),
                ],
            ),
            // a message dropped for being empty leaves its neighbours adjacent
            (
                vec![(U, vec!["a"]), (A, vec![]), (U, vec!["b"])],
                vec![("user", vec!["a", "b"])],
            ),
            (
                vec![(U, vec!["a"]), (U, vec!["b"]), (U, vec!["c"])],
                vec![("user", vec!["a", "b", "c"])],
            ),
        ];
        for (input, expected) in cases {
            let got = body_shape(shaped(&input));
            let want: Vec<(String, Vec<String>)> = expected
                .into_iter()
                .map(|(r, b)| (r.to_string(), b.into_iter().map(String::from).collect()))
                .collect();
            assert_eq!(got, want, "{input:?}");
        }
    }

    #[test]
    fn merged_history_is_a_stable_prefix_of_the_next_request() {
        let mut history = shaped(&vec![
            (Role::User, vec!["first"]),
            (Role::User, vec!["after a cancel"]),
            (Role::Assistant, vec!["answer"]),
            (Role::User, vec!["more"]),
        ]);
        let render = |h: &[Message]| {
            let r = ChatRequest {
                messages: h.to_vec(),
                ..req()
            };
            let body = build_request_body(&r, &AnthropicConfig::default());
            body["messages"].as_array().unwrap().clone()
        };
        let before = render(&history);
        history.push(Message::assistant(vec![ContentBlock::Text {
            text: "again".into(),
        }]));
        history.push(Message::user_text("next"));
        let after = render(&history);
        assert_eq!(before.len(), 3);
        assert_eq!(
            serde_json::to_string(&before).unwrap(),
            serde_json::to_string(&after[..3]).unwrap()
        );
    }

    #[test]
    fn debug_never_shows_the_key() {
        let cfg = AnthropicConfig {
            api_key: Some("sk-ant-SECRET".into()),
            ..Default::default()
        };
        let p = AnthropicProvider::new(cfg.clone()).unwrap();
        for dbg in [format!("{cfg:?}"), format!("{p:?}")] {
            assert!(!dbg.contains("SECRET"), "{dbg}");
        }
        assert!(p.api_key.is_sensitive());
    }

    #[test]
    fn fallback_off_and_effort_configurable() {
        let cfg = AnthropicConfig {
            server_side_fallback: false,
            effort: Effort::Max,
            ..Default::default()
        };
        let body = build_request_body(&req(), &cfg);
        assert!(body.get("fallbacks").is_none());
        assert_eq!(body["output_config"]["effort"], "max");
    }

    #[test]
    fn body_is_byte_stable() {
        let a = serde_json::to_string(&build_request_body(&req(), &AnthropicConfig::default()))
            .unwrap();
        let b = serde_json::to_string(&build_request_body(&req(), &AnthropicConfig::default()))
            .unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn effort_parse_table() {
        for s in Effort::ALL {
            assert_eq!(s.parse::<Effort>().unwrap().as_str(), s);
        }
        assert!("bogus".parse::<Effort>().is_err());
    }

    #[test]
    fn missing_key_names_env_var() {
        let cfg = AnthropicConfig {
            api_key_env: "CODEFORME_TEST_SURELY_UNSET_KEY".into(),
            ..Default::default()
        };
        let err = AnthropicProvider::new(cfg).err().unwrap();
        assert!(err.to_string().contains("CODEFORME_TEST_SURELY_UNSET_KEY"));
    }
}
