//! LLM provider implementations. The `Provider` trait itself lives in `cud-core`
//! and is re-exported here.

pub mod anthropic;
mod common;
pub mod mock;
pub mod openai_compat;
pub mod retry;
pub mod sse;

pub use anthropic::{AnthropicConfig, AnthropicProvider, Effort};
pub use cud_core::{ChatRequest, EventStream, Provider, ProviderError, StreamEvent, ToolSpec};
pub use mock::MockProvider;
pub use openai_compat::{OpenAiCompatConfig, OpenAiCompatProvider};
pub use retry::RetryPolicy;
