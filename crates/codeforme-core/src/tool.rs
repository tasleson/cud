//! Tool abstraction and registry.

use crate::provider::ToolSpec;
use async_trait::async_trait;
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
