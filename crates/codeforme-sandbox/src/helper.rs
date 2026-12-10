//! The helper process: the first step of the chain (see the crate docs).
//!
//! It checks that it is not privileged and not threaded, reads its request, creates the
//! namespaces, starts init, passes termination signals on to it and exits with its status.
//! It stays in the host's PID namespace, so the sandboxed command cannot see it.

use crate::init;
use crate::spec::Spec;
use crate::status::{Message, Status};
use crate::sys;
use rustix::pipe::{PipeFlags, pipe_with};
use rustix::thread::{UnshareFlags, unshare_unsafe};
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

/// Exit status of the helper (and of init) when the sandbox could not be set up.
pub const EXIT_SETUP: i32 = 125;

/// Host process id of init, for the signal handler.
static INIT_PID: AtomicI32 = AtomicI32::new(0);
/// The command is the agent, which shares the terminal's foreground group and so already has
/// the signals the terminal sends (see [`sys::from_the_kernel`]).
static FOR_AGENT: AtomicBool = AtomicBool::new(false);

extern "C" fn forward(sig: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    // SAFETY: `info` comes from the kernel, as `SA_SIGINFO` handlers get it.
    if FOR_AGENT.load(Ordering::Relaxed) && unsafe { sys::from_the_kernel(info) } {
        return;
    }
    let pid = INIT_PID.load(Ordering::Relaxed);
    if pid > 0 {
        // SAFETY: kill(2) is async-signal-safe.
        unsafe { libc::kill(pid, sig) };
    }
}

/// Where the helper finds its request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecSource {
    /// On standard input, which the helper then replaces by `/dev/null`.
    Stdin,
    /// On [`crate::SPEC_FD`]; standard input is left to the command.
    Fd,
}

/// The source selected by the helper's arguments (without the program name), or `None` if
/// they are not a helper invocation: the hidden argument and nothing after it. A binary that
/// is run by hand with extra arguments is not the helper.
pub fn helper_source<I>(args: I) -> Option<SpecSource>
where
    I: IntoIterator,
    I::Item: AsRef<OsStr>,
{
    let mut args = args.into_iter();
    let first = args.next()?;
    let source = if first.as_ref() == crate::HELPER_ARG {
        SpecSource::Stdin
    } else if first.as_ref() == crate::HELPER_FD_ARG {
        SpecSource::Fd
    } else {
        return None;
    };
    args.next().is_none().then_some(source)
}

/// Run as the helper; returns the process exit status.
pub fn helper_main(source: SpecSource) -> i32 {
    // SAFETY: nothing else in this process uses the descriptor.
    let Some(status) = (unsafe { Status::from_inherited() }) else {
        eprintln!(
            "codeforme: {} is an internal command of the shell sandbox and cannot be run by hand",
            crate::HELPER_ARG
        );
        return EXIT_SETUP;
    };
    match run(&status, source) {
        Ok(code) => code,
        Err(msg) => {
            status.send(&Message::Error(msg));
            EXIT_SETUP
        }
    }
}

/// Refuse to run with more privilege than the caller has. A setuid or file-capability helper
/// is what bubblewrap's CVE-2016-8659, CVE-2020-5291 and CVE-2026-41163 were about: the
/// sandboxed process could attack it while it held privileges. This helper has none, and
/// insists on it.
fn refuse_privileged() -> Result<(), String> {
    // SAFETY: plain queries.
    let (ruid, euid, rgid, egid, secure) = unsafe {
        (
            libc::getuid(),
            libc::geteuid(),
            libc::getgid(),
            libc::getegid(),
            libc::getauxval(libc::AT_SECURE),
        )
    };
    if ruid != euid || rgid != egid || secure != 0 {
        return Err(
            "refusing to run as a setuid or file-capability program: the sandbox helper must run with exactly the privileges of the user who started it"
                .into(),
        );
    }
    Ok(())
}

/// `unshare(CLONE_NEWUSER)` fails in a threaded process, and a clear message beats EINVAL.
fn require_single_thread() -> Result<(), String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| format!("cannot read /proc/self/status: {e}"))?;
    let threads = status
        .lines()
        .find_map(|l| l.strip_prefix("Threads:"))
        .and_then(|t| t.trim().parse::<u32>().ok());
    match threads {
        Some(1) => Ok(()),
        other => Err(format!(
            "the sandbox helper must run single-threaded, but has {} threads",
            other.map_or("an unknown number of".to_string(), |n| n.to_string())
        )),
    }
}

/// Read the request from where the caller put it.
fn read_spec(source: SpecSource) -> Result<Spec, String> {
    match source {
        SpecSource::Stdin => Spec::read_from(std::io::stdin().lock().by_ref()),
        SpecSource::Fd => {
            // SAFETY: a plain query on a descriptor number.
            if unsafe { libc::fcntl(crate::SPEC_FD, libc::F_GETFD) } < 0 {
                return Err(format!(
                    "no request on descriptor {} (the helper was started without one)",
                    crate::SPEC_FD
                ));
            }
            // SAFETY: open (checked above) and used by nothing else in this process; it is
            // closed when `file` is dropped, so the command never sees it.
            let file = unsafe { File::from_raw_fd(crate::SPEC_FD) };
            Spec::read_from(&file)
        }
    }
}

/// A standard stream that is a terminal becomes `/dev/null`: the sandboxed command must
/// never reach the user's terminal (CVE-2017-5226, TIOCSTI). So does standard input when it
/// carried the request (`stdin_was_request`); otherwise it is the command's own.
fn prepare_stdio(stdin_was_request: bool) -> Result<(), String> {
    let null = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
        .map_err(|e| format!("cannot open /dev/null: {e}"))?;
    for fd in 0..3 {
        // SAFETY: isatty and dup2 on descriptor numbers and a descriptor we own.
        unsafe {
            if ((fd == 0 && stdin_was_request) || libc::isatty(fd) == 1)
                && libc::dup2(null.as_raw_fd(), fd) < 0
            {
                return Err(format!(
                    "cannot redirect descriptor {fd}: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
    }
    Ok(())
}

fn unshare_error(e: rustix::io::Errno) -> String {
    match e {
        rustix::io::Errno::PERM | rustix::io::Errno::NOSPC | rustix::io::Errno::INVAL => format!(
            "cannot create a user namespace ({e}): unprivileged user namespaces are disabled or limited here (see user.max_user_namespaces, kernel.unprivileged_userns_clone and kernel.apparmor_restrict_unprivileged_userns, or the container policy)"
        ),
        other => format!("cannot create the namespaces: {other}"),
    }
}

fn write_map(file: &str, content: &str) -> Result<(), String> {
    std::fs::write(format!("/proc/self/{file}"), content)
        .map_err(|e| format!("cannot write /proc/self/{file}: {e}"))
}

fn run(status: &Status, source: SpecSource) -> Result<i32, String> {
    refuse_privileged()?;
    require_single_thread()?;
    let spec = read_spec(source)?;
    if spec.agent {
        // Its standard streams are the user's terminal and stay that way: the agent is
        // trusted code, and the commands it runs get no terminal from it (see `prepare_stdio`
        // in their own helper).
        if source != SpecSource::Fd {
            return Err("an agent request must come on its own descriptor".into());
        }
        FOR_AGENT.store(true, Ordering::Relaxed);
    } else {
        prepare_stdio(source == SpecSource::Stdin)?;
    }

    // The caller's own ids, kept as they are inside: the command is not root there, and
    // the files it may write belong to the same user as outside.
    // SAFETY: plain queries.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let mut flags = UnshareFlags::NEWUSER | UnshareFlags::NEWNS | UnshareFlags::NEWPID;
    if !spec.network {
        flags |= UnshareFlags::NEWNET;
    }
    // SAFETY: the process is single-threaded (checked above) and holds no descriptor
    // that must stay shared with other threads.
    unsafe { unshare_unsafe(flags) }.map_err(unshare_error)?;
    write_map("setgroups", "deny")?;
    write_map("gid_map", &format!("{gid} {gid} 1\n"))?;
    write_map("uid_map", &format!("{uid} {uid} 1\n"))?;

    // Not dumpable from here on, init inherits it: the command's own processes (same user)
    // cannot attach to the helper with ptrace. The capabilities of the new user namespace
    // are still needed by init for the mounts, which is why they are dropped in the helper
    // only after the fork (the child keeps its own copy).
    sys::set_not_dumpable()?;

    // The helper holds the writing end for as long as it lives; init sees end-of-file on
    // the reading end once the helper is gone (see `init::run`).
    let (alive_read, alive_write) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK)
        .map_err(|e| format!("cannot make a pipe: {e}"))?;
    // The signals wait until init's pid is known, so none is lost.
    sys::block_forwarded();
    sys::install_forwarder(forward);
    // SAFETY: the process is single-threaded, so the child may allocate and use locks.
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => Err(format!(
            "cannot start init: {}",
            std::io::Error::last_os_error()
        )),
        0 => {
            drop(alive_write);
            init::run(&spec, status, alive_read)
        }
        pid => {
            drop(alive_read);
            INIT_PID.store(pid, Ordering::Relaxed);
            sys::unblock_forwarded();
            status.send(&Message::Pid(pid as u32));
            // Nothing this process does from here needs a capability, and its stay in the
            // user namespace would otherwise give the command a privileged target.
            sys::drop_privileges()?;
            let _keep_open = alive_write;
            match sys::wait_any(pid) {
                Ok((_, st)) => Ok(sys::shell_status(st)),
                Err(e) => Err(format!("cannot wait for init: {e}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helper_needs_exactly_its_hidden_argument() {
        let source = |args: &[&str]| helper_source(args);
        assert_eq!(source(&["__sandbox"]), Some(SpecSource::Stdin));
        assert_eq!(source(&["__sandbox-spec-fd"]), Some(SpecSource::Fd));
        assert_eq!(source(&[]), None);
        assert_eq!(source(&["__sandbox", "run"]), None);
        assert_eq!(source(&["__sandbox-spec-fd", ""]), None);
        assert_eq!(source(&["run", "__sandbox"]), None);
        assert_eq!(source(&["__sandbox2"]), None);
    }
}
