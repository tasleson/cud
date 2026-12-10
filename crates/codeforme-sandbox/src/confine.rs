//! The Landlock ruleset: reads everywhere, writes only in the workspace, `/tmp`, the device
//! nodes of `/dev` and some extra directories, and no connecting to abstract unix sockets
//! made outside it.
//!
//! It is the whole sandbox when the namespace backend is unavailable, and a second layer
//! inside the namespace. Landlock rights apply to everything beneath a directory and cannot
//! be taken away for a subdirectory, which is why it cannot protect `.git` (the namespace
//! backend does that with a read-only mount).

use landlock::{
    ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreated, RulesetCreatedAttr, Scope,
};
use std::path::{Path, PathBuf};

const TMP_DIR: &str = "/tmp";
const DEV_DIR: &str = "/dev";
/// ABI used when building rules; older kernels degrade gracefully (best effort).
const TARGET_ABI: ABI = ABI::V3;
/// Oldest ABI we insist on before claiming to sandbox anything.
const MIN_ABI: ABI = ABI::V1;

/// The errno [`apply_in_child`] reports when the restriction could not be applied.
pub const RESTRICT_FAILED_ERRNO: i32 = libc::EPERM;

/// Whether the kernel supports Landlock at all.
pub fn available() -> Result<(), landlock::RulesetError> {
    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(MIN_ABI))
        .and_then(|r| r.create())
        .map(drop)
}

/// Whether the kernel can stop the command from connecting to abstract unix sockets of
/// processes outside it (Landlock ABI 6, Linux 6.12).
pub fn abstract_sockets_scoped() -> bool {
    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .scope(Scope::AbstractUnixSocket)
        .and_then(|r| r.create())
        .is_ok()
}

/// A ruleset that only scopes abstract unix sockets and handles no file access: the layer for
/// the agent itself. A Landlock domain with file rights also forbids changing the mount
/// layout, which the shell sandbox the agent starts must do; one without them does not.
/// `None` where the kernel cannot scope abstract sockets (before Linux 6.12).
pub fn build_scope_only() -> Result<Option<RulesetCreated>, landlock::RulesetError> {
    if !abstract_sockets_scoped() {
        return Ok(None);
    }
    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .scope(Scope::AbstractUnixSocket)?
        .create()
        .map(Some)
}

fn rule(path: &Path, access: landlock::BitFlags<AccessFs>) -> Option<PathBeneath<PathFd>> {
    // Missing optional paths are simply not granted.
    PathFd::new(path)
        .ok()
        .map(|fd| PathBeneath::new(fd, access))
}

/// Build the ruleset: allocation and error handling happen here, in a place where they are
/// safe. Only [`apply_in_child`] may run after a `fork` of a multi-threaded process.
pub fn build(
    workspace: &Path,
    extra_write_paths: &[PathBuf],
) -> Result<RulesetCreated, landlock::RulesetError> {
    let read = AccessFs::from_read(TARGET_ABI);
    let all = AccessFs::from_all(TARGET_ABI);
    // Device nodes need write (and truncate for `>`), but no creating or deleting.
    let dev = AccessFs::from_read(TARGET_ABI) | AccessFs::WriteFile | AccessFs::Truncate;
    let mut rules = vec![
        rule(Path::new("/"), read),
        rule(Path::new(TMP_DIR), all),
        rule(Path::new(DEV_DIR), dev),
        rule(workspace, all),
    ];
    rules.extend(extra_write_paths.iter().map(|p| rule(p, all)));
    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(all)?
        // Abstract unix sockets belong to the network namespace, which the command shares
        // with the host unless the network is off: the session bus, X11 and other services
        // listen there and no mount can hide them. A domain may only connect to the ones
        // made inside it. Kernels before 6.12 leave this out (best effort).
        .scope(Scope::AbstractUnixSocket)?
        .create()?;
    for r in rules.into_iter().flatten() {
        ruleset = ruleset.add_rule(r)?;
    }
    Ok(ruleset)
}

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
