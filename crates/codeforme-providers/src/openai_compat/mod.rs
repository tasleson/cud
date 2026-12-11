//! OpenAI Chat Completions (streaming) for OpenAI and compatible servers
//! (Ollama, vLLM, OpenRouter, Groq, LM Studio, ...).

mod stream;

use crate::common::{build_client, join_url, redact, resolve_api_key, sensitive_header};
use crate::retry::{RetryPolicy, send_with_retry};
use crate::sse::decode_response;
use async_trait::async_trait;
use codeforme_core::{
    ChatRequest, ContentBlock, EventStream, Message, Provider, ProviderError, Role,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

pub use stream::OpenAiDecoder;

pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const OPENAI_API_KEY_ENV: &str = "OPENAI_API_KEY";
pub const CHAT_COMPLETIONS_PATH: &str = "/chat/completions";
pub const DEFAULT_MAX_TOKENS_PARAM: &str = "max_tokens";
const READ_TIMEOUT: Duration = Duration::from_secs(300);
/// Recent prompts remembered per model to estimate server-side prefix reuse.
const RECENT_PROMPTS: usize = 8;
const TOOL_ERROR_PREFIX: &str = "ERROR: ";

#[derive(Clone)]
pub struct OpenAiCompatConfig {
    /// Name used in logs and the ledger.
    pub name: String,
    /// Base URL including any version path, e.g. `http://localhost:11434/v1`.
    pub base_url: String,
    /// Env var holding the API key. `None` for servers that need no key.
    pub api_key_env: Option<String>,
    /// Explicit key; takes precedence over the environment.
    pub api_key: Option<String>,
    /// Request field for the output limit (`max_completion_tokens` for newer OpenAI models).
    pub max_tokens_param: String,
    pub retry: RetryPolicy,
}

impl fmt::Debug for OpenAiCompatConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatConfig")
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("api_key_env", &self.api_key_env)
            .field("api_key", &redact(&self.api_key))
            .field("max_tokens_param", &self.max_tokens_param)
            .field("retry", &self.retry)
            .finish()
    }
}

impl OpenAiCompatConfig {
    pub fn openai() -> Self {
        OpenAiCompatConfig {
            name: "openai".into(),
            base_url: OPENAI_BASE_URL.into(),
            api_key_env: Some(OPENAI_API_KEY_ENV.into()),
            api_key: None,
            max_tokens_param: "max_completion_tokens".into(),
            retry: RetryPolicy::default(),
        }
    }

    pub fn custom(name: impl Into<String>, base_url: impl Into<String>) -> Self {
        OpenAiCompatConfig {
            name: name.into(),
            base_url: base_url.into(),
            api_key_env: None,
            api_key: None,
            max_tokens_param: DEFAULT_MAX_TOKENS_PARAM.into(),
            retry: RetryPolicy::default(),
        }
    }
}

pub struct OpenAiCompatProvider {
    client: reqwest::Client,
    config: OpenAiCompatConfig,
    authorization: Option<reqwest::header::HeaderValue>,
    recent: Mutex<PromptRing>,
}

/// Recent prompts, newest last, each tagged with its model. Servers that keep a prompt
/// prefix cache (LM Studio, llama.cpp) reuse it without reporting cached tokens, so the
/// bytes a new prompt shares with a recent one give an approximate hit ratio.
#[derive(Debug, Default)]
struct PromptRing {
    prompts: VecDeque<(String, String)>,
}

impl PromptRing {
    /// Fraction of `prompt` shared (as a byte prefix) with the best recent prompt for
    /// `model`. Bytes, not tokens: a server still reprocesses at least the last token, so
    /// this slightly overstates reuse.
    fn shared_ratio(&self, model: &str, prompt: &str) -> f64 {
        let shared = self
            .prompts
            .iter()
            .filter(|(m, _)| m == model)
            .map(|(_, p)| common_prefix_len(p.as_bytes(), prompt.as_bytes()))
            .max()
            .unwrap_or(0);
        match prompt.len() {
            0 => 0.0,
            total => shared as f64 / total as f64,
        }
    }

    /// Remember a prompt the server accepted. An identical prompt is replaced, not duplicated.
    fn remember(&mut self, model: &str, prompt: String) {
        self.prompts.retain(|(m, p)| !(m == model && *p == prompt));
        self.prompts.push_back((model.to_string(), prompt));
        while self.prompts.len() > RECENT_PROMPTS {
            self.prompts.pop_front();
        }
    }
}

fn common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// What the server's chat template sees, in order: tools (most templates render them
/// into the system area), then the messages as sent.
fn prompt_bytes(body: &Value) -> String {
    let part = |k: &str| body.get(k).map(Value::to_string).unwrap_or_default();
    format!("{}\n{}", part("tools"), part("messages"))
}

impl fmt::Debug for OpenAiCompatProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl OpenAiCompatProvider {
    pub fn new(config: OpenAiCompatConfig) -> Result<Self, ProviderError> {
        let authorization = resolve_api_key(&config.api_key, config.api_key_env.as_deref())?
            .map(|k| sensitive_header(&format!("Bearer {k}")))
            .transpose()?;
        Ok(OpenAiCompatProvider {
            client: build_client(READ_TIMEOUT)?,
            config,
            authorization,
            recent: Mutex::default(),
        })
    }

    fn url(&self) -> String {
        join_url(&self.config.base_url, CHAT_COMPLETIONS_PATH)
    }
}

/// Separates the texts of messages merged by [`merge_same_role`].
const MERGE_SEPARATOR: &str = "\n\n";

fn text_of(m: &Value) -> &str {
    m["content"].as_str().unwrap_or("")
}

/// Join adjacent plain `user` messages, and an assistant message without tool calls with
/// the assistant message after it. Strict chat templates on local servers reject two
/// messages of one role in a row, and the history can hold them after a crash or a cancel.
/// `tool` messages are never merged, and an assistant message with tool calls must keep
/// its results right behind it. Only the request is shaped; the result depends on nothing
/// but the messages, so the cached prefix stays byte-stable.
fn merge_same_role(messages: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for m in messages {
        let role = m["role"].as_str().unwrap_or("");
        if let Some(last) = out.last_mut() {
            let joins = last["role"] == m["role"]
                && match role {
                    "user" => true,
                    "assistant" => last.get("tool_calls").is_none(),
                    _ => false,
                };
            if joins {
                let text = match (text_of(last), text_of(&m)) {
                    ("", b) => b.to_string(),
                    (a, "") => a.to_string(),
                    (a, b) => format!("{a}{MERGE_SEPARATOR}{b}"),
                };
                last["content"] = if text.is_empty() {
                    Value::Null
                } else {
                    text.into()
                };
                if let Some(calls) = m.get("tool_calls") {
                    last["tool_calls"] = calls.clone();
                }
                continue;
            }
        }
        out.push(m);
    }
    out
}

fn messages_json(system: &str, messages: &[Message]) -> Vec<Value> {
    let mut out = vec![json!({"role": "system", "content": system})];
    for m in messages {
        match m.role {
            Role::User => {
                // Tool results become separate `tool` messages; plain text stays a user message.
                let text = m.text();
                for b in &m.content {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } = b
                    {
                        let content = if *is_error {
                            format!("{TOOL_ERROR_PREFIX}{content}")
                        } else {
                            content.clone()
                        };
                        out.push(json!({"role": "tool", "tool_call_id": tool_use_id, "content": content}));
                    }
                }
                if !text.is_empty() {
                    out.push(json!({"role": "user", "content": text}));
                }
            }
            Role::Assistant => {
                let calls: Vec<Value> = m
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::ToolUse { id, name, input } => Some(json!({
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": input.to_string()},
                        })),
                        _ => None,
                    })
                    .collect();
                // Thinking blocks are Anthropic-specific and are not sent.
                let text = m.text();
                if text.is_empty() && calls.is_empty() {
                    // e.g. a turn that held only thinking: `content: null` alone is invalid.
                    continue;
                }
                let mut msg = json!({"role": "assistant", "content": if text.is_empty() { Value::Null } else { text.into() }});
                if !calls.is_empty() {
                    msg["tool_calls"] = calls.into();
                }
                out.push(msg);
            }
        }
    }
    merge_same_role(out)
}

pub fn build_request_body(req: &ChatRequest, config: &OpenAiCompatConfig) -> Value {
    let mut body = json!({
        "model": req.model,
        "messages": messages_json(&req.system, &req.messages),
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    // Left unset unless configured: local models have their own limits and some servers
    // reject values above the model's context.
    if let Some(n) = req.max_tokens {
        body[config.max_tokens_param.as_str()] = json!(n);
    }
    if !req.tools.is_empty() {
        body["tools"] = req
            .tools
            .iter()
            .map(|t| {
                json!({"type": "function", "function": {
                    "name": t.name, "description": t.description, "parameters": t.input_schema,
                }})
            })
            .collect::<Vec<_>>()
            .into();
    }
    body
}

#[async_trait]
impl Provider for OpenAiCompatProvider {
    fn name(&self) -> &str {
        &self.config.name
    }

    async fn stream(&self, request: ChatRequest) -> Result<EventStream, ProviderError> {
        let body = build_request_body(&request, &self.config);
        let prompt = prompt_bytes(&body);
        let ring = || self.recent.lock().unwrap_or_else(|e| e.into_inner());
        let ratio = ring().shared_ratio(&request.model, &prompt);
        let url = self.url();
        let resp = send_with_retry(&self.config.retry, || {
            let mut rb = self.client.post(&url).json(&body);
            if let Some(auth) = &self.authorization {
                rb = rb.header(reqwest::header::AUTHORIZATION, auth.clone());
            }
            rb
        })
        .await?;
        // Only once the server accepted it: a rejected prompt was never cached there.
        ring().remember(&request.model, prompt);
        Ok(decode_response(
            resp,
            OpenAiDecoder::with_prefix_ratio(ratio),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codeforme_core::ToolSpec;

    #[test]
    fn request_maps_history_and_tools() {
        let req = ChatRequest {
            model: "m".into(),
            system: "sys".into(),
            messages: vec![
                Message::user_text("go"),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        thinking: "x".into(),
                        signature: "s".into(),
                    },
                    ContentBlock::ToolUse {
                        id: "c1".into(),
                        name: "n".into(),
                        input: json!({"a": 1}),
                    },
                    ContentBlock::ToolUse {
                        id: "c2".into(),
                        name: "n".into(),
                        input: json!({}),
                    },
                ]),
                Message::user(vec![
                    ContentBlock::ToolResult {
                        tool_use_id: "c1".into(),
                        content: "ok".into(),
                        is_error: false,
                    },
                    ContentBlock::ToolResult {
                        tool_use_id: "c2".into(),
                        content: "bad".into(),
                        is_error: true,
                    },
                ]),
            ],
            tools: vec![ToolSpec {
                name: "n".into(),
                description: "d".into(),
                input_schema: json!({"type": "object"}),
            }],
            max_tokens: Some(100),
            hints: Default::default(),
        };
        let body = build_request_body(&req, &OpenAiCompatConfig::custom("x", "http://h/v1"));
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
        assert_eq!(body["max_tokens"], 100);
        assert_eq!(
            body["tools"][0]["function"]["parameters"],
            json!({"type": "object"})
        );
        let m = body["messages"].as_array().unwrap();
        assert_eq!(m.len(), 5); // system, user, assistant, tool, tool
        assert_eq!(m[2]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(m[2]["tool_calls"][0]["function"]["arguments"], "{\"a\":1}");
        assert_eq!(
            m[3],
            json!({"role": "tool", "tool_call_id": "c1", "content": "ok"})
        );
        assert_eq!(m[4]["content"], "ERROR: bad");
        let body = build_request_body(&req, &OpenAiCompatConfig::openai());
        assert_eq!(body["max_completion_tokens"], 100);
        let unset = ChatRequest {
            max_tokens: None,
            hints: Default::default(),
            ..req
        };
        let body = build_request_body(&unset, &OpenAiCompatConfig::openai());
        assert!(body.get("max_completion_tokens").is_none() && body.get("max_tokens").is_none());
    }

    #[test]
    fn assistant_messages_without_text_or_calls_are_skipped() {
        let req = ChatRequest {
            model: "m".into(),
            system: "s".into(),
            messages: vec![
                Message::user_text("a"),
                Message::assistant(vec![ContentBlock::Thinking {
                    thinking: "x".into(),
                    signature: "s".into(),
                }]),
                Message::user_text("b"),
            ],
            tools: vec![],
            max_tokens: None,
            hints: Default::default(),
        };
        let body = build_request_body(&req, &OpenAiCompatConfig::custom("x", "http://h"));
        let roles: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        // the dropped message leaves the two users adjacent, which are then merged
        assert_eq!(roles, ["system", "user"]);
    }

    /// One message in the history: (role, text, tool call ids it makes, tool result ids).
    type Turn = (Role, &'static str, Vec<&'static str>, Vec<&'static str>);

    /// The role and content expected to be sent for each message after the system prompt.
    type Expected = Vec<(&'static str, &'static str)>;

    fn history(turns: &[Turn]) -> Vec<Message> {
        turns
            .iter()
            .map(|(role, text, calls, results)| {
                let mut content = Vec::new();
                for id in results {
                    content.push(ContentBlock::ToolResult {
                        tool_use_id: (*id).into(),
                        content: "r".into(),
                        is_error: false,
                    });
                }
                if !text.is_empty() {
                    content.push(ContentBlock::Text {
                        text: (*text).into(),
                    });
                }
                for id in calls {
                    content.push(ContentBlock::ToolUse {
                        id: (*id).into(),
                        name: "n".into(),
                        input: json!({}),
                    });
                }
                Message {
                    role: *role,
                    content,
                }
            })
            .collect()
    }

    fn render(h: &[Message]) -> Vec<Value> {
        messages_json("sys", h)
    }

    #[test]
    fn adjacent_same_role_messages_merge_but_never_across_tool_messages() {
        use Role::{Assistant as A, User as U};
        // (history, (role, content) of the messages sent after the system one)
        let cases: Vec<(Vec<Turn>, Expected)> = vec![
            (
                vec![(U, "a", vec![], vec![]), (U, "b", vec![], vec![])],
                vec![("user", "a\n\nb")],
            ),
            (
                vec![
                    (U, "a", vec![], vec![]),
                    (A, "x", vec![], vec![]),
                    (A, "y", vec![], vec![]),
                    (U, "b", vec![], vec![]),
                ],
                vec![("user", "a"), ("assistant", "x\n\ny"), ("user", "b")],
            ),
            // a user message made of a tool result and text: the result stays its own
            // message, and the user message after it is not folded into the one before
            (
                vec![
                    (U, "go", vec![], vec![]),
                    (A, "", vec!["c1"], vec![]),
                    (U, "note", vec![], vec!["c1"]),
                    (U, "again", vec![], vec![]),
                ],
                vec![
                    ("user", "go"),
                    ("assistant", ""),
                    ("tool", "r"),
                    ("user", "note\n\nagain"),
                ],
            ),
            // an assistant message with tool calls keeps its results right behind it
            (
                vec![
                    (A, "", vec!["c1"], vec![]),
                    (A, "late", vec![], vec![]),
                    (U, "", vec![], vec!["c1"]),
                ],
                vec![("assistant", ""), ("assistant", "late"), ("tool", "r")],
            ),
        ];
        for (turns, expected) in cases {
            let got: Vec<(String, String)> = render(&history(&turns))
                .iter()
                .skip(1)
                .map(|m| (m["role"].as_str().unwrap().into(), text_of(m).into()))
                .collect();
            let want: Vec<(String, String)> = expected
                .into_iter()
                .map(|(r, c)| (r.into(), c.into()))
                .collect();
            assert_eq!(got, want, "{turns:?}");
        }
    }

    #[test]
    fn merged_history_is_a_stable_prefix_of_the_next_request() {
        let mut h = history(&[
            (Role::User, "first", vec![], vec![]),
            (Role::User, "after a cancel", vec![], vec![]),
            (Role::Assistant, "answer", vec![], vec![]),
            (Role::User, "more", vec![], vec![]),
        ]);
        let before = render(&h);
        h.extend(history(&[
            (Role::Assistant, "again", vec![], vec![]),
            (Role::User, "next", vec![], vec![]),
        ]));
        let after = render(&h);
        // system, merged user, assistant, user
        assert_eq!(before.len(), 4);
        assert_eq!(
            serde_json::to_string(&before).unwrap(),
            serde_json::to_string(&after[..4]).unwrap()
        );
    }

    #[test]
    fn prompt_ring_prefix_ratio() {
        let mut ring = PromptRing::default();
        // (model, prompt, expected ratio against what was pushed before)
        for (model, prompt, want) in [
            ("m", "0123456789", 0.0),           // no history
            ("m", "0123456789", 1.0),           // identical
            ("m", "0123456789abcdefghij", 0.5), // extended at the end
            ("m", "X123456789abcdefghij", 0.0), // first byte changed
            ("other", "0123456789", 0.0),       // different model never matches
        ] {
            let got = ring.shared_ratio(model, prompt);
            ring.remember(model, prompt.to_string());
            assert!((got - want).abs() < 1e-9, "{model} {prompt}: {got}");
        }
    }

    #[test]
    fn prompt_ring_evicts_oldest() {
        let mut ring = PromptRing::default();
        ring.remember("m", "first-prompt".into());
        for i in 0..RECENT_PROMPTS {
            ring.remember("m", format!("{i}-filler"));
        }
        assert_eq!(ring.prompts.len(), RECENT_PROMPTS);
        assert_eq!(ring.shared_ratio("m", "first-prompt"), 0.0);
    }

    #[test]
    fn prompt_bytes_put_tools_before_messages() {
        let body = json!({"messages": [1], "tools": [2]});
        assert_eq!(prompt_bytes(&body), "[2]\n[1]");
    }

    #[test]
    fn debug_never_shows_the_key() {
        let mut cfg = OpenAiCompatConfig::custom("x", "http://h");
        cfg.api_key = Some("sk-SECRET".into());
        let p = OpenAiCompatProvider::new(cfg.clone()).unwrap();
        for dbg in [format!("{cfg:?}"), format!("{p:?}")] {
            assert!(!dbg.contains("SECRET"), "{dbg}");
        }
        assert!(p.authorization.as_ref().unwrap().is_sensitive());
    }

    #[test]
    fn keyless_server_needs_no_env() {
        assert!(
            OpenAiCompatProvider::new(OpenAiCompatConfig::custom(
                "ollama",
                "http://localhost:11434/v1"
            ))
            .is_ok()
        );
        let mut cfg = OpenAiCompatConfig::custom("g", "http://x");
        cfg.api_key_env = Some("CODEFORME_TEST_SURELY_UNSET_KEY".into());
        assert!(
            OpenAiCompatProvider::new(cfg)
                .err()
                .unwrap()
                .to_string()
                .contains("CODEFORME_TEST_SURELY_UNSET_KEY")
        );
    }
}
