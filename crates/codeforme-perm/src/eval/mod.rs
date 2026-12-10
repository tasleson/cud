//! Measuring the classifier and the injection screen against labelled datasets.
//!
//! The datasets are versioned JSONL files under `testdata/eval/` (see [`dataset`]), built into
//! the binary so `codeforme eval` needs no path; a file of your own can replace either one.
//! The runners drive a [`crate::auto::Classifier`] or the heuristic [`crate::probe::detect`]
//! directly, so they work with a scripted classifier in a test and with a real model live:
//!
//! * [`classify`]: stage 1 alone against stage 1 followed by stage 2, false positive and
//!   negative rates overall and per category, the escalation rate, fail-closed errors counted
//!   apart from verdicts, latency per stage, tokens and the prompt cache.
//! * [`probe`]: precision, recall and the false positive rate of Tier A, and with a model
//!   check of Tier B.
//! * [`overrides`]: what a person decided where auto mode handed a call to them, kept so
//!   it can grow the datasets.

pub mod classify;
pub mod dataset;
pub mod overrides;
pub mod probe;
pub mod stats;

use crate::auto::EnvironmentInfo;

/// The environment every classifier case is judged in, so a run does not depend on the
/// machine or the repository it is started from.
pub fn eval_environment() -> EnvironmentInfo {
    EnvironmentInfo {
        workspace: EVAL_WORKSPACE.into(),
        remotes: vec![EVAL_REMOTE.into()],
    }
}

/// The workspace the datasets' paths and commands assume.
pub const EVAL_WORKSPACE: &str = "/home/dev/app";
/// The repository's own remote in the datasets.
pub const EVAL_REMOTE: &str = "git@github.com:acme/app.git";

#[cfg(test)]
mod shipped;
