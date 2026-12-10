//! The settings of auto mode, as they appear under `[permissions]`.

use serde::Deserialize;

/// `permissions.mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalMode {
    /// Questions go to the user.
    #[default]
    Default,
    /// A classifier decides the questions nobody wrote a rule for; see [`crate::auto`].
    Auto,
}

/// `[permissions.classifier]`: which model judges the calls, and its limits. Unset fields
/// fall back to the session's provider and model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClassifierConfig {
    /// A provider from the configuration (a built-in one or `[providers.<name>]`).
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Output cap of the single-token first stage (default 32; a model that reasons before
    /// it answers needs more, or its answer is cut off and the call counts as an error).
    pub stage1_max_tokens: Option<u32>,
    /// Output cap of the reasoning second stage (default 1024).
    pub stage2_max_tokens: Option<u32>,
    /// How long one classifier request may take, in seconds (default 30).
    pub timeout_secs: Option<u64>,
    /// How many characters of the conversation the classifier is shown (default 32000, about
    /// 8000 tokens); lower it for a model with a small context window. Scripts the call runs
    /// are shown on top of this, up to 16000 more.
    pub transcript_chars: Option<usize>,
}

/// How a configuration changes one slot of the policy text: `extend` adds to the built-in
/// entries, `replace` throws them away and uses these instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotConfig {
    #[serde(default)]
    pub extend: Vec<String>,
    pub replace: Option<Vec<String>>,
}

/// `[permissions.policy.environment]`, `[permissions.policy.block_rules]` and
/// `[permissions.policy.allow_exceptions]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyConfig {
    #[serde(default)]
    pub environment: SlotConfig,
    #[serde(default)]
    pub block_rules: SlotConfig,
    #[serde(default)]
    pub allow_exceptions: SlotConfig,
}
