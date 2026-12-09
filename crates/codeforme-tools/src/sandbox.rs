//! Best-effort Linux sandbox for the shell tool, built on Landlock.
//!
//! The sandboxed command may read the whole file system but may only write inside the
//! workspace, `/tmp` and the device nodes in `/dev` (plus any configured extra paths).
//! The workspace's `.git` directory is inside the workspace, so it is writable too:
//! Landlock rights are inherited by everything beneath a directory and cannot be taken
//! away for a subdirectory, and granting each top-level entry except `.git` instead would
//! stop the command from creating new top-level files and directories (`target/`).
//!
//! This is NOT a security boundary. It stops accidents (a stray `> ~/.bashrc`, a build
//! script scribbling outside the project), not an adversary: the network is not
//! restricted, reads are unrestricted, `/tmp` is shared with other processes, and a
//! kernel without Landlock (or with it disabled) runs commands unsandboxed. Do not rely
//! on it against a hostile model.

use codeforme_sandbox::confine;
use landlock::RulesetCreated;
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    /// Restrict writes with Landlock where the kernel supports it.
    #[default]
    Landlock,
    Off,
}

#[derive(Debug, Clone, Default)]
pub struct SandboxConfig {
    pub mode: SandboxMode,
    /// Extra writable directories (e.g. a cargo home).
    pub extra_write_paths: Vec<PathBuf>,
    /// Names of environment variables that hold secrets of the configuration (the
    /// `api_key_env` of each provider), which `lint` removes from the environment of the
    /// linters it starts, on top of its built-in list.
    pub scrub_env: Vec<String>,
}

/// A sandbox ready to be applied in a child process.
pub enum Prepared {
    Off,
    /// Landlock is unavailable; the reason is shown to the model.
    Unavailable(String),
    Enforced(Box<RulesetCreated>),
}

/// Build the ruleset in the parent, where allocation and error handling are safe. Only
/// [`apply_in_child`] runs after `fork`.
pub fn prepare(config: &SandboxConfig, workspace: &std::path::Path) -> Prepared {
    if config.mode == SandboxMode::Off {
        return Prepared::Off;
    }
    // Insist that the kernel really supports Landlock before pretending to sandbox.
    if let Err(e) = confine::available() {
        return Prepared::Unavailable(format!("Landlock is not available on this system ({e})"));
    }
    match confine::build(workspace, &config.extra_write_paths) {
        Ok(r) => Prepared::Enforced(Box::new(r)),
        Err(e) => Prepared::Unavailable(format!("could not build the sandbox ({e})")),
    }
}

pub use confine::{RESTRICT_FAILED_ERRNO, apply_in_child};

/// True when Landlock can be used here (for tests and diagnostics).
pub fn supported() -> bool {
    matches!(
        prepare(&SandboxConfig::default(), std::path::Path::new("/")),
        Prepared::Enforced(_)
    )
}
