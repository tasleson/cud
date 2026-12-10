//! The provider abstraction. Implementations live in `codeforme-providers`.

use crate::message::{Message, StopReason};
use async_trait::async_trait;
use codeforme_usage::TokenUsage;
use futures::stream::BoxStream;
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("API key not set: export {env} (or configure `api_key_env` for this provider)")]
    MissingApiKey { env: String },
    #[error("HTTP error: {0}")]
    Http(String),
    #[error("API error (HTTP {status}): {message}")]
    Api { status: u16, message: String },
    #[error("stream error: {0}")]
    Stream(String),
    #[error("could not decode provider response: {0}")]
    Decode(String),
}

/// A tool as advertised to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Optional requests to the provider about how to serve one call. A provider that cannot
/// act on one ignores it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestHints {
    /// Mark the system prompt as a cache prefix, so a second request that differs only
    /// after it (the classifier's second stage) reads it from the cache.
    pub cache_system: bool,
    /// No extended thinking: for short calls whose whole answer must fit a small
    /// `max_tokens`.
    pub no_thinking: bool,
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub model: String,
    /// Must be byte-stable across turns so prompt caching works.
    pub system: String,
    pub messages: Vec<Message>,
    /// Sorted deterministically by name.
    pub tools: Vec<ToolSpec>,
    /// Output cap; `None` lets the provider/server choose its default.
    pub max_tokens: Option<u32>,
    pub hints: RequestHints,
}

/// Normalized streaming events.
///
/// Content blocks arrive sequentially. A `ThinkingDelta` after a
/// `SignatureDelta` starts a new thinking block.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    TextDelta(String),
    ThinkingDelta(String),
    SignatureDelta(String),
    RedactedThinking(String),
    ToolUseStart {
        id: String,
        name: String,
    },
    /// Raw fragment of the tool input JSON; fragments may split anywhere.
    InputJsonDelta(String),
    ToolUseStop,
    /// A cumulative usage snapshot; consumers merge by per-field max.
    Usage(TokenUsage),
    Stop {
        reason: StopReason,
    },
}

pub type EventStream = BoxStream<'static, Result<StreamEvent, ProviderError>>;

#[async_trait]
pub trait Provider: Send + Sync {
    /// Short name for logs and the usage ledger, e.g. `anthropic`.
    fn name(&self) -> &str;

    /// Start a streaming completion.
    async fn stream(&self, request: ChatRequest) -> Result<EventStream, ProviderError>;
}
