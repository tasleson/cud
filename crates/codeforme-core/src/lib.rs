//! Provider-neutral core: conversation model, `Provider`/`Tool` traits and the agent loop.

mod agent;
mod assembler;
mod guidelines;
mod message;
mod patch;
mod provider;
mod text;
mod tool;

pub use agent::{
    Agent, AgentConfig, AgentError, AgentEvent, CHARS_PER_TOKEN, DEFAULT_MAX_ITERATIONS,
    FinishReason, INTERRUPTED_RESULT, MessageSink, RunOutcome, UNDO_NOTE_PREFIX,
};
pub use assembler::{Assembled, Assembler, ToolCall, parse_tool_input};
pub use guidelines::{REVIEW_CHECKLIST, SYSTEM_GUIDELINES};
pub use message::{ContentBlock, Message, Role, StopReason};
pub use patch::{
    PatchFile, PatchOp, created_file_modes, normalize_patch, parse_options, parse_patch,
};
pub use provider::{ChatRequest, EventStream, Provider, ProviderError, StreamEvent, ToolSpec};
pub use text::{clip, plural};
pub use tokio_util::sync::CancellationToken;
pub use tool::{
    AllowAllGate, AllowAllPaths, PathFilter, Tool, ToolContext, ToolError, ToolGate, ToolOutput,
    ToolRegistry,
};
