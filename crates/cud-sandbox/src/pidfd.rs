//! A handle on init that cannot end up naming another process.
//!
//! A raw pid can be reused once the process is gone and reaped, and a late `kill(pid)`
//! would then hit a stranger. A pidfd names one process for good: signalling it after that
//! process ended fails instead.

use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use std::io;
use std::os::fd::OwnedFd;

/// An open handle on one process.
pub struct PidFd(OwnedFd);

impl PidFd {
    /// Open a handle on `pid`. Do it while something still keeps the pid from being reused,
    /// which for init is the helper that has not yet waited for it. Fails with `ENOSYS` on
    /// a kernel older than Linux 5.3, and with `ESRCH` if the process is already gone.
    pub fn open(pid: u32) -> io::Result<PidFd> {
        let pid = i32::try_from(pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        Ok(PidFd(pidfd_open(pid, PidfdFlags::empty())?))
    }

    /// SIGKILL the process; `ESRCH` if it has ended.
    pub fn kill(&self) -> io::Result<()> {
        Ok(pidfd_send_signal(&self.0, Signal::KILL)?)
    }
}
