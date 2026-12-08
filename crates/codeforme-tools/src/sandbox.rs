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

use landlock::{
    ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreated, RulesetCreatedAttr,
};
use serde::Deserialize;
use std::path::PathBuf;

/// Paths writable in addition to the workspace.
const TMP_DIR: &str = "/tmp";
const DEV_DIR: &str = "/dev";
/// ABI used when building rules; older kernels degrade gracefully (best effort).
const TARGET_ABI: ABI = ABI::V3;
/// Oldest ABI we insist on before claiming to sandbox anything.
const MIN_ABI: ABI = ABI::V1;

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

fn rule(path: &str, access: landlock::BitFlags<AccessFs>) -> Option<PathBeneath<PathFd>> {
    // Missing optional paths are simply not granted.
    PathFd::new(path)
        .ok()
        .map(|fd| PathBeneath::new(fd, access))
}

/// Build the ruleset in the parent, where allocation and error handling are safe. Only
/// [`apply_in_child`] runs after `fork`.
pub fn prepare(config: &SandboxConfig, workspace: &std::path::Path) -> Prepared {
    if config.mode == SandboxMode::Off {
        return Prepared::Off;
    }
    // Insist that the kernel really supports Landlock before pretending to sandbox.
    let probe = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(MIN_ABI))
        .and_then(|r| r.create());
    if let Err(e) = probe {
        return Prepared::Unavailable(format!("Landlock is not available on this system ({e})"));
    }
    match build(config, workspace) {
        Ok(r) => Prepared::Enforced(Box::new(r)),
        Err(e) => Prepared::Unavailable(format!("could not build the sandbox ({e})")),
    }
}

fn build(
    config: &SandboxConfig,
    workspace: &std::path::Path,
) -> Result<RulesetCreated, landlock::RulesetError> {
    let read = AccessFs::from_read(TARGET_ABI);
    let all = AccessFs::from_all(TARGET_ABI);
    // Device nodes need write (and truncate for `>`), but no creating or deleting.
    let dev = AccessFs::from_read(TARGET_ABI) | AccessFs::WriteFile | AccessFs::Truncate;
    let mut rules = vec![
        rule("/", read),
        rule(TMP_DIR, all),
        rule(DEV_DIR, dev),
        rule(&workspace.to_string_lossy(), all),
    ];
    rules.extend(
        config
            .extra_write_paths
            .iter()
            .map(|p| rule(&p.to_string_lossy(), all)),
    );
    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(all)?
        .create()?;
    for r in rules.into_iter().flatten() {
        ruleset = ruleset.add_rule(r)?;
    }
    Ok(ruleset)
}

/// The errno [`apply_in_child`] reports when the restriction could not be applied.
pub const RESTRICT_FAILED_ERRNO: i32 = libc::EPERM;

/// Restrict the calling process. Meant for `pre_exec`: it runs between `fork` and `exec`
/// in a possibly multi-threaded parent, where only async-signal-safe calls are allowed.
///
/// The ruleset is held by value (not boxed) so that nothing is freed here: on success
/// `restrict_self` makes the `prctl(PR_SET_NO_NEW_PRIVS)` and `landlock_restrict_self`
/// system calls and then closes the ruleset's file descriptor, which neither allocates
/// nor frees. A failure returns the static errno [`RESTRICT_FAILED_ERRNO`], and the
/// error value (which may own heap memory) is deliberately leaked instead of dropped.
pub fn apply_in_child(ruleset: &mut Option<RulesetCreated>) -> std::io::Result<()> {
    let Some(r) = ruleset.take() else {
        return Ok(());
    };
    match r.restrict_self() {
        Ok(status) if status.ruleset != landlock::RulesetStatus::NotEnforced => Ok(()),
        other => {
            std::mem::forget(other);
            Err(std::io::Error::from_raw_os_error(RESTRICT_FAILED_ERRNO))
        }
    }
}

/// True when Landlock can be used here (for tests and diagnostics).
pub fn supported() -> bool {
    matches!(
        prepare(&SandboxConfig::default(), std::path::Path::new("/")),
        Prepared::Enforced(_)
    )
}
