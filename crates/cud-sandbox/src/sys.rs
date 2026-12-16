//! The few system calls the standard library and `rustix` do not wrap, and small helpers
//! for the ones they do.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

/// `mount_setattr(2)` and `close_range(2)` have the same number on every architecture.
const SYS_MOUNT_SETATTR: libc::c_long = 442;
const SYS_CLOSE_RANGE: libc::c_long = 436;
const AT_EMPTY_PATH: libc::c_uint = 0x1000;
const AT_RECURSIVE: libc::c_uint = 0x8000;
const MOUNT_ATTR_RDONLY: u64 = 0x1;
const CAPABILITY_VERSION_3: u32 = 0x2008_0522;
/// Capabilities are numbered below this on every kernel so far; asking about more fails
/// with EINVAL, which ends the loop that drops them.
const MAX_CAP_PROBE: libc::c_ulong = 64;

#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

/// Make the mount behind `fd` (a detached one from `open_tree`, or an attached one's root)
/// read-only, and with `recursive` every mount in its tree. `ENOSYS` means a kernel older
/// than Linux 5.12.
pub fn set_readonly(fd: BorrowedFd<'_>, recursive: bool) -> io::Result<()> {
    let attr = MountAttr {
        attr_set: MOUNT_ATTR_RDONLY,
        attr_clr: 0,
        propagation: 0,
        userns_fd: 0,
    };
    // SAFETY: the arguments match mount_setattr(2): an fd, an empty path, flags, a pointer
    // to a struct of the stated size that outlives the call.
    let r = unsafe {
        libc::syscall(
            SYS_MOUNT_SETATTR,
            fd.as_raw_fd(),
            c"".as_ptr(),
            AT_EMPTY_PATH | if recursive { AT_RECURSIVE } else { 0 },
            &attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        )
    };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Close every descriptor from `first` up.
pub fn close_from(first: libc::c_uint) -> io::Result<()> {
    // SAFETY: close_range(2) with plain integers.
    let r = unsafe { libc::syscall(SYS_CLOSE_RANGE, first, libc::c_uint::MAX, 0) };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() != Some(libc::ENOSYS) {
        return Err(e);
    }
    // Linux before 5.9: close what /proc lists.
    let fds: Vec<i32> = std::fs::read_dir("/proc/self/fd")?
        .filter_map(|d| d.ok()?.file_name().to_str()?.parse().ok())
        .filter(|&fd| fd >= first as i32)
        .collect();
    for fd in fds {
        // SAFETY: closing a number; one that is the directory handle already is harmless.
        unsafe { libc::close(fd) };
    }
    Ok(())
}

/// Refuse `ptrace` and `/proc/<pid>/mem` access to this process from others of the same user.
pub fn set_not_dumpable() -> Result<(), String> {
    // SAFETY: prctl with integer arguments.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } < 0 {
        return Err(format!(
            "cannot make the process non-dumpable: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// Give up every privilege this process has, for good.
///
/// Bounding set, ambient set, then permitted/effective/inheritable, then `no_new_privs`
/// (nothing it executes can gain any back) and not dumpable (a process of the same user
/// cannot attach to it with ptrace while it is still alive).
pub fn drop_privileges() -> Result<(), String> {
    let err = |what: &str| format!("{what}: {}", io::Error::last_os_error());
    for cap in 0..MAX_CAP_PROBE {
        // SAFETY: prctl with integer arguments.
        let r = unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0) };
        if r < 0 {
            let e = io::Error::last_os_error().raw_os_error();
            if e == Some(libc::EINVAL) {
                break; // past the last capability
            }
            return Err(err("cannot clear the capability bounding set"));
        }
    }
    // SAFETY: prctl with integer arguments. Kernels without ambient capabilities answer
    // EINVAL, and then there is nothing to clear.
    let r = unsafe {
        libc::prctl(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_CLEAR_ALL as libc::c_ulong,
            0,
            0,
            0,
        )
    };
    if r < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EINVAL) {
        return Err(err("cannot clear the ambient capabilities"));
    }
    let header = [CAPABILITY_VERSION_3, 0];
    let data = [0u32; 6];
    // SAFETY: capset(2): a header (version, pid 0 = self) and two zeroed data structs.
    if unsafe { libc::syscall(libc::SYS_capset, header.as_ptr(), data.as_ptr()) } < 0 {
        return Err(err("cannot drop the capabilities"));
    }
    // SAFETY: prctl with integer arguments.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } < 0 {
        return Err(err("cannot set no_new_privs"));
    }
    set_not_dumpable()
}

/// Exit status in the shell's convention: the code, or 128 plus the signal.
pub fn shell_status(wait_status: libc::c_int) -> i32 {
    if libc::WIFEXITED(wait_status) {
        libc::WEXITSTATUS(wait_status)
    } else if libc::WIFSIGNALED(wait_status) {
        128 + libc::WTERMSIG(wait_status)
    } else {
        1
    }
}

/// Signals that are passed on to the next process of the chain.
pub const FORWARDED: [libc::c_int; 4] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT];

fn forwarded_set() -> libc::sigset_t {
    // SAFETY: sigemptyset/sigaddset initialize and fill a plain C struct.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in FORWARDED {
            libc::sigaddset(&mut set, s);
        }
        set
    }
}

/// Block the forwarded signals. Done before a fork so that a signal arriving before the
/// target is known waits instead of being lost; [`unblock_forwarded`] ends it.
pub fn block_forwarded() {
    let set = forwarded_set();
    // SAFETY: sigprocmask with a valid pointer.
    unsafe { libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
}

pub fn unblock_forwarded() {
    let set = forwarded_set();
    // SAFETY: sigprocmask with a valid pointer.
    unsafe { libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) };
}

/// A handler for the forwarded signals, with the details of the signal.
pub type Forwarder = extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void);

/// Install `handler` for the forwarded signals.
pub fn install_forwarder(handler: Forwarder) {
    for s in FORWARDED {
        // SAFETY: sigaction with a zeroed struct plus an async-signal-safe handler.
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = handler as usize;
            act.sa_flags = libc::SA_RESTART | libc::SA_SIGINFO;
            libc::sigemptyset(&mut act.sa_mask);
            libc::sigaction(s, &act, std::ptr::null_mut());
        }
    }
}

/// Put the default action back for the forwarded signals.
pub fn remove_forwarder() {
    for s in FORWARDED {
        // SAFETY: restoring the default disposition.
        unsafe { libc::signal(s, libc::SIG_DFL) };
    }
}

/// Whether the kernel sent the signal itself, which is what a terminal does for Ctrl-C and
/// for a hang-up: to every process of its foreground group, so one that is in that group
/// has it already and must not be sent it a second time.
///
/// # Safety
/// `info` is the pointer a signal handler installed with `SA_SIGINFO` was given.
pub unsafe fn from_the_kernel(info: *mut libc::siginfo_t) -> bool {
    // SAFETY: by the contract, `info` points to a valid siginfo (or is null).
    !info.is_null() && unsafe { (*info).si_code } == libc::SI_KERNEL
}

/// Wait for one child; `Err(ECHILD)` when there is none.
pub fn wait_any(pid: libc::pid_t) -> io::Result<(libc::pid_t, libc::c_int)> {
    loop {
        let mut status = 0;
        // SAFETY: waitpid with a valid out pointer.
        let r = unsafe { libc::waitpid(pid, &mut status, 0) };
        if r >= 0 {
            return Ok((r, status));
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}
