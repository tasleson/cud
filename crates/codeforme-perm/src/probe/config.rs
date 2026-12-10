//! `[permissions.injection_probe]`.

use serde::Deserialize;

/// Which outputs the model check looks at, besides what the heuristics flagged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmScope {
    /// Only outputs the heuristics flagged: the model confirms or clears them.
    #[default]
    Flagged,
    /// Also everything `web_fetch` and `web_search` return, to catch what the heuristics
    /// miss. Costs one request per web result.
    Web,
}

/// Per-tool changes to what is screened: the default is each tool's own declaration (see
/// [`codeforme_core::OutputTrust`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolOverrides {
    /// Screen these tools although they declare their output trusted.
    #[serde(default)]
    pub include: Vec<String>,
    /// Do not screen these tools.
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// The `[permissions.injection_probe]` table: screening what tools return for text that tries
/// to give the agent instructions (see [`crate::probe`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeConfig {
    /// The heuristic detector (Tier A). On by default: it is cheap, runs in this process and
    /// only ever adds a notice to a result.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Let a model confirm or clear what the heuristics flag (Tier B). Off by default: it
    /// costs requests, and a model reading injected text is itself a target.
    #[serde(default)]
    pub llm: bool,
    #[serde(default)]
    pub llm_scope: LlmScope,
    /// The score at which the heuristics flag an output (default 5).
    pub threshold: Option<u32>,
    #[serde(default)]
    pub tools: ToolOverrides,
    /// The model check's provider and model; unset, those of `[permissions.classifier]`, and
    /// then the session's.
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Output cap of the model check (default 32; a model that reasons first needs more).
    pub max_tokens: Option<u32>,
    /// How long the model check may take, in seconds (default 30).
    pub timeout_secs: Option<u64>,
}

fn default_enabled() -> bool {
    true
}

impl Default for ProbeConfig {
    fn default() -> ProbeConfig {
        ProbeConfig {
            enabled: true,
            llm: false,
            llm_scope: LlmScope::default(),
            threshold: None,
            tools: ToolOverrides::default(),
            provider: None,
            model: None,
            max_tokens: None,
            timeout_secs: None,
        }
    }
}
