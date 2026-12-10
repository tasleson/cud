//! Auto mode: a classifier model decides the calls that would otherwise ask the user.
//!
//! See the crate documentation for where it sits in the order of evaluation. The pieces:
//!
//! * [`sanitize`]: allow rules that grant arbitrary code execution are ignored.
//! * [`project`]: the reasoning-blind view of the conversation the classifier gets.
//! * [`slots`] and [`prompt`]: the policy text and the fixed prompt template.
//! * [`verdict`]: reading the classifier's answers.
//! * [`classifier`]: the [`Classifier`] trait and the two-stage model-backed one.
//! * [`caps`]: counting blocks, with the limits that bring a person back in.

mod config;
mod sanitize;

pub use config::{ApprovalMode, ClassifierConfig, PolicyConfig, SlotConfig};
pub use sanitize::{Ignored, note as sanitize_note, sanitize};
