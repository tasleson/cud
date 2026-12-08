//! Provider-neutral core: conversation model, `Provider`/`Tool` traits and the agent loop.

mod agent;
mod assembler;
mod message;
mod provider;
mod tool;

pub use agent::{
    Agent, AgentConfig, AgentError, AgentEvent, CHARS_PER_TOKEN, DEFAULT_MAX_ITERATIONS,
    FinishReason, RunOutcome,
};
pub use assembler::{Assembled, Assembler, ToolCall, parse_tool_input};
pub use message::{ContentBlock, Message, Role, StopReason};
pub use provider::{ChatRequest, EventStream, Provider, ProviderError, StreamEvent, ToolSpec};
pub use tokio_util::sync::CancellationToken;
pub use tool::{Tool, ToolContext, ToolError, ToolGate, ToolOutput, ToolRegistry};
