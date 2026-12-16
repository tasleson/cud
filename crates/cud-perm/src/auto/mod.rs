//! Auto mode: a classifier model decides the calls that would otherwise ask the user.
//!
//! See the crate documentation for where it sits in the order of evaluation. The pieces:
//!
//! * `sanitize`: allow rules that grant arbitrary code execution are ignored.
//! * `project`: the reasoning-blind view of the conversation the classifier gets.
//! * `slots` and [`prompt`]: the policy text and the fixed prompt template.
//! * `verdict`: reading the classifier's answers.
//! * `classifier`: the [`Classifier`] trait and the two-stage model-backed one.
//! * `caps`: counting blocks, with the limits that bring a person back in.

mod caps;
mod classifier;
mod config;
mod project;
pub mod prompt;
mod sanitize;
mod slots;
mod verdict;

pub use caps::{CapHit, Caps, Denials, MAX_CONSECUTIVE, MAX_TOTAL};
pub use classifier::{
    Classified, Classifier, ClassifyError, DEFAULT_STAGE1_MAX_TOKENS, DEFAULT_STAGE2_MAX_TOKENS,
    DEFAULT_TIMEOUT, Judgement, ModelClassifier, ModelSettings, ModelUse, ScriptedClassifier,
};
pub use config::{ApprovalMode, ClassifierConfig, PolicyConfig, SlotConfig};
pub use project::{Call, Item, Limits, Projection, Rendered, render_call};
pub use sanitize::{Ignored, note as sanitize_note, sanitize};
pub use slots::{
    DEFAULT_ALLOW_EXCEPTIONS, DEFAULT_BLOCK_RULES, EnvironmentInfo, PolicySlots, detect_environment,
};
pub use verdict::{Authorization, ParseError, Stage2, Verdict, parse_stage1, parse_stage2};
