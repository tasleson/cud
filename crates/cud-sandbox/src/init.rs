//! Init: PID 1 of the new PID namespace.
//!
//! It builds the mounts while it still holds the capabilities of the user namespace, gives
//! up every one of them, runs the command in a process group of its own, passes signals on
//! to that group and reaps orphans until the command exits. When init exits the kernel kills
//! every other process of the namespace, which is the point: nothing outlives the command.
//!
//! An agent (see [`Spec::agent`]) is run differently: it stays in the process group it was
//! started in, which is the terminal's, receives signals alone and not as a group, and gets only
//! Landlock's scope.

use crate::confine;
use crate::helper::EXIT_SETUP;
use crate::mounts;
use crate::spec::Spec;
use crate::status::{Message, Status};
use crate::sys;
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

/// Status of init when the program could not be executed, as a shell reports it.
const EXIT_EXEC_FAILED: i32 = 127;
/// First descriptor the command must not inherit: 0, 1, 2 are its streams and 3 is the
/// status pipe (close-on-exec), which it must not keep either.
const FIRST_CLOSED_FD: libc::c_uint = 4;

/// Process group of the command, for the signal handler (its pid, for the agent).
static COMMAND_GROUP: AtomicI32 = AtomicI32::new(0);
/// The command is the agent: it is not in a group of its own, so signals go to it alone, and
/// not those the terminal has sent to it already.
static FOR_AGENT: AtomicBool = AtomicBool::new(false);

extern "C" fn forward(sig: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    let agent = FOR_AGENT.load(Ordering::Relaxed);
    // SAFETY: `info` comes from the kernel, as `SA_SIGINFO` handlers get it.
    if agent && unsafe { sys::from_the_kernel(info) } {
        return;
    }
    let group = COMMAND_GROUP.load(Ordering::Relaxed);
    if group > 0 {
        // SAFETY: kill(2) is async-signal-safe.
        unsafe { libc::kill(if agent { group } else { -group }, sig) };
    }
}

/// Run as init and never return: the exit status is the command's (or 125 for a set-up
/// failure, which is also reported).
///
/// `helper_alive` is the reading end of a pipe whose writing end only the helper holds.
pub(crate) fn run(spec: &Spec, status: &Status, helper_alive: OwnedFd) -> ! {
    let code = match init_main(spec, status, helper_alive) {
        Ok(code) => code,
        Err(msg) => {
            status.send(&Message::Error(msg));
            if mounts::was_refusal() {
                status.send(&Message::Refused);
            }
            EXIT_SETUP
        }
    };
    // SAFETY: leaving without destructors is intended; the kernel cleans up.
    unsafe { libc::_exit(code) }
}

fn init_main(spec: &Spec, status: &Status, helper_alive: OwnedFd) -> Result<i32, String> {
    // SAFETY: plain queries and a prctl with integer arguments.
    unsafe {
        if libc::getpid() != 1 {
            return Err("init did not become the first process of its PID namespace".into());
        }
        // If the helper dies, so does init, and with it the namespace.
        libc::prctl(
            libc::PR_SET_PDEATHSIG,
            libc::SIGKILL as libc::c_ulong,
            0,
            0,
            0,
        );
    }
    // The signal above only covers a helper that dies from now on. One that died before
    // the prctl left no signal and no way to ask for its pid (the parent of init is outside
    // this PID namespace and reads as 0), but its pipe end closed: end-of-file.
    ensure_helper_alive(helper_alive)?;
    if spec.probe {
        mounts::probe()?;
        return Ok(0);
    }
    if !spec.network {
        bring_up_loopback()?;
    }
    mounts::setup(spec, status)?;
    // After the mounts, and before anything of the command exists: the mounts of this
    // namespace are not locked against a process that holds CAP_SYS_ADMIN in it (the
    // Flatpak CVE-2021-41133 lesson), so nothing may keep that.
    sys::drop_privileges()?;
    supervise(spec, status)
}

/// Fail if the helper has already ended: a read on its liveness pipe then reports end-of-file
/// instead of "would block".
fn ensure_helper_alive(pipe: OwnedFd) -> Result<(), String> {
    let mut byte = [0u8; 1];
    match rustix::io::read(&pipe, &mut byte) {
        Ok(0) => Err("the sandbox helper ended while init was starting".into()),
        Ok(_) | Err(rustix::io::Errno::AGAIN) => Ok(()),
        Err(e) => Err(format!("cannot tell whether the helper is alive: {e}")),
    }
}

/// Loopback of a fresh network namespace is down; `curl localhost` and test servers need it.
fn bring_up_loopback() -> Result<(), String> {
    const LOOPBACK: &[u8] = b"lo";
    // SAFETY: a datagram socket and two ioctls on a zeroed ifreq with a valid name; the
    // socket is closed on every path.
    unsafe {
        let sock = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if sock < 0 {
            return Err(format!(
                "cannot open a socket to configure the network: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut ifr: libc::ifreq = std::mem::zeroed();
        for (dst, src) in ifr.ifr_name.iter_mut().zip(LOOPBACK) {
            *dst = *src as libc::c_char;
        }
        let ok = libc::ioctl(sock, libc::SIOCGIFFLAGS, &mut ifr) == 0 && {
            ifr.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
            libc::ioctl(sock, libc::SIOCSIFFLAGS, &ifr) == 0
        };
        let err = std::io::Error::last_os_error();
        libc::close(sock);
        if !ok {
            return Err(format!("cannot bring up the loopback interface: {err}"));
        }
    }
    Ok(())
}

/// Run the command and wait for it, reaping every other child that exits meanwhile.
fn supervise(spec: &Spec, status: &Status) -> Result<i32, String> {
    let cwd = spec.cwd.to_path_buf();
    // Built before the fork, where an error can still be reported properly. A kernel
    // without Landlock simply leaves this layer out: the mounts are the sandbox.
    let landlock = if spec.agent {
        confine::build_scope_only().map_err(|e| format!("cannot build the Landlock scope: {e}"))?
    } else if spec.landlock && confine::available().is_ok() {
        let extra: Vec<PathBuf> = spec.write_paths.iter().map(|p| p.to_path_buf()).collect();
        Some(
            confine::build(&spec.workspace.to_path_buf(), &extra)
                .map_err(|e| format!("cannot build the Landlock rules: {e}"))?,
        )
    } else {
        None
    };
    FOR_AGENT.store(spec.agent, Ordering::Relaxed);
    sys::block_forwarded();
    sys::install_forwarder(forward);
    // SAFETY: init is single-threaded, so the child may allocate.
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => Err(format!(
            "cannot start the command: {}",
            std::io::Error::last_os_error()
        )),
        0 => exec_command(spec, status, &cwd, landlock),
        pid => {
            // Both sides set the group, so it exists whichever runs first. The agent stays
            // in the group it was started in: that is the terminal's foreground group, and
            // a group of its own would not be.
            if !spec.agent {
                // SAFETY: plain syscall on our own child.
                unsafe { libc::setpgid(pid, pid) };
            }
            COMMAND_GROUP.store(pid, Ordering::Relaxed);
            sys::unblock_forwarded();
            loop {
                match sys::wait_any(-1) {
                    Ok((done, st)) if done == pid => return Ok(sys::shell_status(st)),
                    Ok(_) => {} // an orphan adopted by init
                    Err(e) => return Err(format!("lost the command: {e}")),
                }
            }
        }
    }
}

/// In the forked child: the last steps before `exec`. Never returns.
fn exec_command(
    spec: &Spec,
    status: &Status,
    cwd: &std::path::Path,
    landlock: Option<landlock::RulesetCreated>,
) -> ! {
    let fail = |msg: String| -> ! {
        status.send(&Message::Error(msg));
        // SAFETY: leaving without destructors, as init does.
        unsafe { libc::_exit(EXIT_SETUP) }
    };
    if !spec.agent {
        // SAFETY: plain syscall on ourselves.
        unsafe { libc::setpgid(0, 0) };
    }
    // `exec` keeps the signal mask, and init blocked these signals around the fork.
    sys::unblock_forwarded();
    if let Err(e) = std::env::set_current_dir(cwd) {
        fail(format!(
            "cannot enter the working directory {}: {e}",
            cwd.display()
        ));
    }
    let mut slot = landlock;
    if let Err(e) = confine::apply_in_child(&mut slot) {
        fail(format!(
            "the Landlock restriction could not be applied ({e}), although the kernel supports Landlock"
        ));
    }
    if let Err(e) = sys::close_from(FIRST_CLOSED_FD) {
        fail(format!("cannot close inherited descriptors: {e}"));
    }
    status.send(&Message::Exec);
    // The status descriptor stays open until the exec has happened or failed.
    status.close_on_exec();
    let mut command = Command::new(spec.program.as_os_str());
    command.args(spec.args.iter().map(|a| a.as_os_str()));
    if spec.agent {
        command
            .env(crate::CONFINED_ENV, crate::CONFINED_VALUE)
            .env(crate::AGENT_TOKEN_ENV, &spec.agent_token);
    }
    let err = command.exec();
    status.send(&Message::ExecError(
        err.raw_os_error().unwrap_or(0),
        format!(
            "cannot execute {}: {err}",
            spec.program.as_os_str().to_string_lossy()
        ),
    ));
    // SAFETY: as above.
    unsafe { libc::_exit(EXIT_EXEC_FAILED) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::pipe::{PipeFlags, pipe_with};

    #[test]
    fn init_gives_up_when_the_helper_is_already_gone() {
        let (read, write) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).unwrap();
        assert_eq!(ensure_helper_alive(read), Ok(()), "the writer is open");
        drop(write);
        let (read, write) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).unwrap();
        drop(write);
        let err = ensure_helper_alive(read).unwrap_err();
        assert!(err.contains("helper ended"), "{err}");
    }
}
