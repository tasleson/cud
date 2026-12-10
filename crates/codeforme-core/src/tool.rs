//! Tool abstraction and registry.

use crate::message::Message;
use crate::provider::ToolSpec;
use crate::screen::OutputTrust;
use async_trait::async_trait;
use codeforme_usage::TokenUsage;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// The request was refused on policy grounds (e.g. path outside the workspace).
    #[error("denied: {0}")]
    Denied(String),
    #[error("{0}")]
    Failed(String),
}

impl ToolError {
    /// Deserialize tool input, mapping failures to `InvalidInput`.
    pub fn parse_input<T: serde::de::DeserializeOwned>(input: Value) -> Result<T, ToolError> {
        serde_json::from_value(input).map_err(|e| ToolError::InvalidInput(e.to_string()))
    }
}

/// Decides which workspace paths a directory-walking tool must not reveal. The
/// permission layer implements it from its `deny` rules, so tools such as `grep` and
/// `git_diff` cannot list or print what `read_file` would be refused.
pub trait PathFilter: Send + Sync + std::fmt::Debug {
    /// `rel` is a workspace-relative, `/`-separated path (`""` is the root itself).
    fn is_denied(&self, rel: &str) -> bool;
}

/// A filter that hides nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAllPaths;

impl PathFilter for AllowAllPaths {
    fn is_denied(&self, _: &str) -> bool {
        false
    }
}

/// Environment handed to every tool call.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub workspace_root: PathBuf,
    /// Paths the calling tool must leave out of listings, searches and diffs. A context
    /// built with [`ToolContext::new`] hides nothing, explicitly ([`AllowAllPaths`]); the
    /// agent loop replaces it with the gate's filter for every call.
    pub path_filter: Arc<dyn PathFilter>,
    /// Cancelled when the user interrupts the run; long-running tools should stop.
    pub cancel: CancellationToken,
}

impl ToolContext {
    pub fn new(workspace_root: impl Into<PathBuf>) -> ToolContext {
        ToolContext {
            workspace_root: workspace_root.into(),
            path_filter: Arc::new(AllowAllPaths),
            cancel: CancellationToken::new(),
        }
    }

    pub fn with_path_filter(mut self, filter: Arc<dyn PathFilter>) -> ToolContext {
        self.path_filter = filter;
        self
    }
}

/// How the auto-mode classifier (see `codeforme-perm`) decided about one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictOutcome {
    /// The call may run.
    Allow,
    /// The call was refused; the model was told why and goes on.
    Block,
    /// The classifier could not decide (error, timeout, unusable answer), so a person was
    /// asked, or, with nobody to ask, the call was refused.
    Error,
    /// Too many calls were blocked, so a person decides this one instead of the classifier.
    Escalated,
}

/// One verdict, for the UIs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerdictReport {
    pub tool: String,
    /// One line describing the call.
    pub summary: String,
    pub outcome: VerdictOutcome,
    /// The classifier stage that decided (1 or 2); `None` when none did.
    pub stage: Option<u8>,
    pub reason: String,
}

/// Something a gate wants the agent loop to account for or show.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GateReport {
    /// A model request the gate made to reach its decision. The loop records it in the
    /// usage tracker as [`codeforme_usage::RequestKind::Classifier`].
    Request {
        provider: String,
        model: String,
        usage: TokenUsage,
    },
    Verdict(VerdictReport),
}

/// Policy hook the agent loop consults around tool calls: permission checks, and a
/// signal at the start of each batch of tool calls (one model message).
#[async_trait]
pub trait ToolGate: Send + Sync {
    /// `Err(message)` refuses the call; the message goes back to the model as an error
    /// result. Called concurrently for the calls of one turn.
    async fn authorize(&self, tool: &str, input: &Value, ctx: &ToolContext) -> Result<(), String>;

    /// The paths `tool` must not reveal while walking directories or reading history.
    /// Consulted after `authorize` succeeded. Required, so that a gate cannot forget
    /// it: one that hides nothing says so with [`AllowAllPaths`].
    fn path_filter(&self, tool: &str) -> Arc<dyn PathFilter>;

    /// A model message with tool calls is about to run; its calls form one turn.
    fn begin_turn(&self) {}

    /// A run (the work on one user prompt) starts. Whatever a gate remembered about the
    /// previous one is over.
    fn begin_run(&self) {}

    /// The output of `tool` was flagged as a likely prompt injection (see
    /// [`crate::OutputScreen`]). The gate may be stricter for the rest of the run.
    fn note_tainted(&self, _tool: &str) {}

    /// The conversation as it stands, ending with the message whose calls are about to be
    /// authorized. Lets a gate that judges calls in context (the auto-mode classifier)
    /// see what was asked and what was done.
    fn observe_transcript(&self, _messages: &[Message]) {}

    /// Requests made and verdicts reached since the last call, handed to the loop once
    /// the calls of a turn have been authorized.
    fn take_reports(&self) -> Vec<GateReport> {
        Vec::new()
    }

    /// Whether the session budget is used up, told before each batch of calls so a gate
    /// that spends money of its own (the auto-mode classifier) can stop doing so.
    fn note_budget(&self, _exhausted: bool) {}

    /// `Some(why)` ends the run after the current turn: the gate will not authorize
    /// anything more (auto mode in a headless run that blocked too many calls).
    fn halt_reason(&self) -> Option<String> {
        None
    }
}

/// A gate that permits every call. Using it is a deliberate choice to run tools without
/// any permission check (tests, or embedding with trusted tools): the agent cannot be
/// built without some gate, so a forgotten one cannot silently disable permissions.
pub struct AllowAllGate;

#[async_trait]
impl ToolGate for AllowAllGate {
    async fn authorize(&self, _: &str, _: &Value, _: &ToolContext) -> Result<(), String> {
        Ok(())
    }

    fn path_filter(&self, _: &str) -> Arc<dyn PathFilter> {
        Arc::new(AllowAllPaths)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub content: String,
}

impl ToolOutput {
    pub fn text(content: impl Into<String>) -> ToolOutput {
        ToolOutput {
            content: content.into(),
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema for the input object. Must be deterministic.
    fn input_schema(&self) -> Value;
    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError>;

    /// Whether the output can carry text written by someone else (file contents, web pages,
    /// command output). Such output is screened for prompt injection. Defaults to
    /// untrusted, so a new tool is screened until it says its output is the harness's own.
    fn output_trust(&self) -> OutputTrust {
        OutputTrust::Untrusted
    }
}

/// Name-sorted collection of tools, so the advertised list is byte-stable.
#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: impl Tool + 'static) -> &mut Self {
        self.tools.insert(tool.name().to_string(), Arc::new(tool));
        self
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Specs sorted by tool name.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .values()
            .map(|t| ToolSpec {
                name: t.name().to_string(),
                description: t.description().to_string(),
                input_schema: t.input_schema(),
            })
            .collect()
    }
}
