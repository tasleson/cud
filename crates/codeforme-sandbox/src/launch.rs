//! The caller's side: starting the helper and reading what it reports.

use crate::spec::Spec;
use crate::status::Report;
use crate::{HELPER_ARG, STATUS_FD};
use rustix::fs::{OFlags, fcntl_setfl};
use rustix::pipe::{PipeFlags, pipe_with};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long [`probe`] waits for the helper.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// A helper command ready to be started.
pub struct Launch {
    /// Set its environment, working directory and output, make it spawn, and then drop it
    /// (it owns the writing end of the status pipe, which must close).
    pub command: Command,
    /// What to write to the helper's standard input, then close it.
    pub request: Vec<u8>,
    pub status: StatusPipe,
}

/// The reading end of the status pipe.
pub struct StatusPipe {
    file: std::fs::File,
    report: Report,
}

impl StatusPipe {
    /// Read what the helper has sent so far, without waiting.
    pub fn poll(&mut self) -> &Report {
        let mut buf = [0u8; 4096];
        loop {
            match self.file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => self.report.feed(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        &self.report
    }
}

/// Prepare `helper` (the codeforme binary) to run `spec`. Standard input is a pipe for the
/// request; output and the rest are the caller's to set.
pub fn launch(helper: &Path, spec: &Spec) -> io::Result<Launch> {
    let (read, write) = pipe_with(PipeFlags::CLOEXEC)?;
    fcntl_setfl(&read, OFlags::NONBLOCK)?;
    let mut command = Command::new(helper);
    command.arg(HELPER_ARG).stdin(Stdio::piped());
    let write: OwnedFd = write;
    // SAFETY: the closure only calls dup2 and fcntl, both async-signal-safe. It moves the
    // writing end to the descriptor number the helper expects; `write` stays open in the
    // parent until the command is dropped.
    unsafe {
        command.pre_exec(move || {
            let fd = write.as_raw_fd();
            if fd == STATUS_FD {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
            } else if libc::dup2(fd, STATUS_FD) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(Launch {
        command,
        request: spec.to_bytes(),
        status: StatusPipe {
            file: std::fs::File::from(read),
            report: Report::default(),
        },
    })
}

/// Find out whether the namespace sandbox works here by running the helper on a request
/// that only sets the namespaces and mounts up. The error says why not.
pub fn probe(helper: &Path) -> Result<(), String> {
    let Launch {
        mut command,
        request,
        mut status,
    } = launch(helper, &Spec::probe()).map_err(|e| format!("cannot prepare the helper: {e}"))?;
    command.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", helper.display()))?;
    drop(command);
    {
        use std::io::Write;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&request);
        }
    }
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let exit = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("the helper did not answer".into());
            }
            Err(e) => return Err(format!("cannot wait for the helper: {e}")),
        }
    };
    let report = status.poll();
    if exit.success() {
        return Ok(());
    }
    if let Some(e) = &report.error {
        return Err(e.clone());
    }
    let mut stderr = String::new();
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_string(&mut stderr);
    }
    let stderr = stderr.trim();
    Err(if stderr.is_empty() {
        format!(
            "the helper failed ({exit}); is {} a codeforme binary?",
            helper.display()
        )
    } else {
        format!("the helper failed ({exit}): {stderr}")
    })
}
