//! Init: PID 1 of the new PID namespace.
//!
//! It builds the mounts while it still holds the capabilities of the user namespace, gives
//! up every one of them, runs the command in a process group of its own, passes signals on
//! to that group and reaps orphans until the command exits. When init exits the kernel kills
//! every other process of the namespace, which is the point: nothing outlives the command.

use crate::confine;
use crate::helper::EXIT_SETUP;
use crate::mounts;
use crate::spec::Spec;
use crate::status::{Message, Status};
use crate::sys;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};

/// Status of init when the program could not be executed, as a shell reports it.
const EXIT_EXEC_FAILED: i32 = 127;
/// First descriptor the command must not inherit: 0, 1, 2 are its streams and 3 is the
/// status pipe (close-on-exec), which it must not keep either.
const FIRST_CLOSED_FD: libc::c_uint = 4;

/// Process group of the command, for the signal handler.
static COMMAND_GROUP: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward(sig: libc::c_int) {
    let group = COMMAND_GROUP.load(Ordering::Relaxed);
    if group > 0 {
        // SAFETY: kill(2) is async-signal-safe.
        unsafe { libc::kill(-group, sig) };
    }
}

/// Run as init and never return: the exit status is the command's (or 125 for a set-up
/// failure, which is also reported).
pub(crate) fn run(spec: &Spec, status: &Status) -> ! {
    let code = match init_main(spec, status) {
        Ok(code) => code,
        Err(msg) => {
            status.send(&Message::Error(msg));
            EXIT_SETUP
        }
    };
    // SAFETY: leaving without destructors is intended; the kernel cleans up.
    unsafe { libc::_exit(code) }
}

fn init_main(spec: &Spec, status: &Status) -> Result<i32, String> {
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
    let landlock = if spec.landlock && confine::available().is_ok() {
        let extra: Vec<PathBuf> = spec.write_paths.iter().map(|p| p.to_path_buf()).collect();
        Some(
            confine::build(&spec.workspace.to_path_buf(), &extra)
                .map_err(|e| format!("cannot build the Landlock rules: {e}"))?,
        )
    } else {
        None
    };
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
            // Both sides set the group, so it exists whichever runs first.
            // SAFETY: plain syscall on our own child.
            unsafe { libc::setpgid(pid, pid) };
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
    // SAFETY: plain syscall on ourselves.
    unsafe { libc::setpgid(0, 0) };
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
    let err = Command::new(spec.program.as_os_str())
        .args(spec.args.iter().map(|a| a.as_os_str()))
        .exec();
    status.send(&Message::ExecError(
        err.raw_os_error().unwrap_or(0),
        err.to_string(),
    ));
    // SAFETY: as above.
    unsafe { libc::_exit(EXIT_EXEC_FAILED) }
}
