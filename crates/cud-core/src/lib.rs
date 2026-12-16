//! Provider-neutral core: conversation model, `Provider`/`Tool` traits and the agent loop.

mod agent;
mod assembler;
mod compact;
mod guidelines;
mod message;
mod patch;
mod provider;
mod screen;
mod text;
mod tool;
mod untrusted;

pub use agent::{
    Agent, AgentConfig, AgentError, AgentEvent, CHARS_PER_TOKEN, CompactError, CompactionSink,
    DEFAULT_MAX_ITERATIONS, FinishReason, INTERRUPTED_RESULT, MessageSink, REVIEW_PROMPT_PREFIX,
    RequestTiming, RunOutcome, UNDO_NOTE_PREFIX, is_harness_text,
};
pub use assembler::{Assembled, Assembler, ToolCall, parse_tool_input};
pub use compact::{
    Compaction, CompactionConfig, CompactionMeta, CompactionPlan, CompactionReport,
    DEFAULT_COMPACT_THRESHOLD_PCT, DEFAULT_KEEP_TURNS, SUMMARY_ACK, SUMMARY_PREFIX, SUMMARY_SYSTEM,
    apply_compaction, carries_notice, is_summary_ack, is_summary_text, plan_compaction,
    should_compact, summary_message, summary_message_for, summary_request, transcript_budget,
};
pub use guidelines::{REVIEW_CHECKLIST, SYSTEM_GUIDELINES};
pub use message::{ContentBlock, Message, Role, StopReason};
pub use patch::{
    PatchFile, PatchOp, created_file_modes, normalize_patch, parse_options, parse_patch,
};
pub use provider::{
    ChatRequest, EventStream, Provider, ProviderError, RequestHints, StreamEvent, ToolSpec,
};
pub use screen::{
    Finding, LlmCheck, OutputScreen, OutputTrust, ScreenRequest, Screened, append_escape_note,
    append_notice, escape_notice_markers, has_notice, notice_close, notice_open,
};
pub use text::{clip, plural};
pub use tokio_util::sync::CancellationToken;
pub use tool::{
    AllowAllGate, AllowAllPaths, GateReport, PathFilter, Tool, ToolContext, ToolError, ToolGate,
    ToolOutput, ToolRegistry, VerdictOutcome, VerdictReport,
};
pub use untrusted::{UNTRUSTED_CLOSE, UNTRUSTED_OPEN, fence_untrusted, neutralise_close};
