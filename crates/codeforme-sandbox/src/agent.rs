//! Running the agent itself inside the sandbox: the caller's side.
//!
//! The process that starts the agent stays behind as a thin wrapper. It starts the helper
//! (with the request on a descriptor, so that the standard streams stay the terminal's),
//! passes signals on, waits, and then tells the caller whether the agent ever started: if
//! the set-up failed the caller may still run the agent without the sandbox, which is its
//! decision (see [`Outcome::NotStarted`]).
//!
//! The wrapper must be single-threaded while it waits (as it is when `main` calls it, before
//! any runtime exists) and is not the process that stays: the caller either exits with the
//! agent's status or goes on as the unconfined agent itself.

use crate::launch::{Helper, Launch, launch_streaming};
use crate::spec::Spec;
use crate::sys;
use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::sync::atomic::{AtomicI32, Ordering};

/// How the agent's run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The agent ran and ended with this status (128 plus the signal number if a signal ended it).
    Exited(i32),
    /// The agent never started, and nothing of it has run.
    NotStarted {
        /// Why, from the helper's report.
        reason: String,
        /// A refusal on purpose (a path that must be hidden could not be): the caller must
        /// not run the agent without the sandbox to get around it.
        refused: bool,
    },
}

/// Host process id of the helper, for the signal handler.
static HELPER_PID: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward(sig: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    // The agent shares our terminal and foreground group: what the terminal sent us it sent
    // to the agent too.
    // SAFETY: `info` comes from the kernel, as `SA_SIGINFO` handlers get it.
    if unsafe { sys::from_the_kernel(info) } {
        return;
    }
    let pid = HELPER_PID.load(Ordering::Relaxed);
    if pid > 0 {
        // SAFETY: kill(2) is async-signal-safe.
        unsafe { libc::kill(pid, sig) };
    }
}

/// Make the child die if this process does, even by SIGKILL. `parent` is this process's id,
/// taken before the fork: a parent that died in between left the child with another one and
/// the signal would never come.
fn die_with_parent(parent: libc::pid_t) -> io::Result<()> {
    // SAFETY: prctl and getppid take plain integers and are async-signal-safe.
    unsafe {
        if libc::prctl(
            libc::PR_SET_PDEATHSIG,
            libc::SIGKILL as libc::c_ulong,
            0,
            0,
            0,
        ) < 0
        {
            return Err(io::Error::last_os_error());
        }
        if libc::getppid() != parent {
            return Err(io::Error::other(
                "the process that started the helper has ended",
            ));
        }
    }
    Ok(())
}

/// Whether this process is the agent of a sandbox that [`run`] made: the environment has
/// the marker and the token of that launch, and the token is also in the file init left in the
/// sandbox's private `/tmp`. A marker that was merely inherited (from a codeforme that ran in
/// a container, or in a user namespace of its own) has no such file next to it, and the
/// token is made for each launch, so it cannot be guessed. Any doubt is a `false`.
pub fn verify_token() -> bool {
    let marker = std::env::var_os(crate::CONFINED_ENV);
    let token = std::env::var(crate::AGENT_TOKEN_ENV).unwrap_or_default();
    if marker.as_deref() != Some(std::ffi::OsStr::new(crate::CONFINED_VALUE)) || token.is_empty() {
        return false;
    }
    std::fs::read_to_string(crate::AGENT_TOKEN_FILE).is_ok_and(|t| t == token)
}

/// A token for one launch: 128 random bits in hexadecimal.
fn new_token() -> io::Result<String> {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Run `spec` (an agent request, see [`Spec::agent`]) through `helper` on the caller's
/// terminal and wait for it. The request gets a token of its own (see [`verify_token`]).
pub fn run(helper: &Helper, spec: &Spec) -> io::Result<Outcome> {
    debug_assert!(spec.agent);
    let mut spec = spec.clone();
    spec.agent_token = new_token()?;
    let spec = &spec;
    spec.validate().map_err(io::Error::other)?;
    let Launch {
        mut command,
        mut status,
        _helper,
        ..
    } = launch_streaming(helper, spec)?;
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: the closure only makes async-signal-safe syscalls.
    unsafe { command.pre_exec(move || die_with_parent(parent)) };
    // Signals wait until the helper's pid is known, so none is lost.
    sys::block_forwarded();
    sys::install_forwarder(forward);
    let spawned = command.spawn();
    // The command owns the writing end of the status pipe, which must close.
    drop(command);
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            sys::remove_forwarder();
            sys::unblock_forwarded();
            return Err(e);
        }
    };
    HELPER_PID.store(child.id() as i32, Ordering::Relaxed);
    sys::unblock_forwarded();
    let exit = child.wait();
    HELPER_PID.store(0, Ordering::Relaxed);
    // The caller may go on to run the agent itself, with its own handlers.
    sys::remove_forwarder();
    let exit = exit?;
    let report = status.poll();
    if report.started() {
        let code = exit
            .code()
            .unwrap_or_else(|| 128 + exit.signal().unwrap_or(0));
        return Ok(Outcome::Exited(code));
    }
    let reason = report
        .error
        .clone()
        .or_else(|| report.exec_error.as_ref().map(|(_, t)| t.clone()))
        .unwrap_or_else(|| format!("the sandbox helper ended ({exit}) before the agent started"));
    Ok(Outcome::NotStarted {
        reason,
        refused: report.refused,
    })
}
