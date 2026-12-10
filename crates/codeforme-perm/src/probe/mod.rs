//! The injection probe: screening tool output for prompt injection before the agent reads it.
//!
//! Text that tools bring in (web pages, files, commit messages, command output) can address
//! the agent as if it were the user. The agent loop gives such output to an
//! [`InjectionScreen`] before it enters the conversation; when the screen flags it, the loop
//! appends a notice that tells the agent to treat the content as data and to go on with what
//! the user asked (see [`codeforme_core::OutputScreen`]). The content itself is never dropped
//! or changed.
//!
//! Two tiers decide:
//!
//! * Tier A, [`detect`], is always on: a heuristic detector that scores signals (override
//!   phrases, fake turn markers and chat template tokens, requests aimed at an agent to run
//!   commands or send secrets, invisible Unicode, encoded payloads). It runs in this process
//!   and costs nothing.
//! * Tier B, [`llm`], is optional (`llm = true`): a model confirms or clears what Tier A
//!   flagged, and with `llm_scope = "web"` also looks at web content Tier A passed. It fails
//!   closed: when it cannot answer, the warning stays. It is billed as its own request kind.
//!
//! In auto mode a flagged output also taints the rest of the run for the classifier: its
//! prompt gets one fixed line saying that a recent tool output looked like an injection, so
//! it should be strict. The classifier never sees the output itself.

mod config;
pub mod detect;
pub mod llm;
mod screen;

pub use config::{LlmScope, ProbeConfig, ToolOverrides};
pub use screen::{InjectionScreen, LLM_ONLY_SIGNAL, LLM_SAMPLE_CHARS};

#[cfg(test)]
pub(crate) mod testutil;
