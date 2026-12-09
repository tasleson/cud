//! The caller's side: starting the helper and reading what it reports.

use crate::spec::Spec;
use crate::status::Report;
use crate::{HELPER_ARG, STATUS_FD};
use rustix::fs::{OFlags, fcntl_setfl};
use rustix::io::fcntl_dupfd_cloexec;
use rustix::pipe::{PipeFlags, pipe_with};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The running executable, whichever path it was started by (and even if that was replaced).
const CURRENT_EXE: &str = "/proc/self/exe";
/// Lowest descriptor number the open helper may have.
const MIN_HELPER_FD: RawFd = STATUS_FD + 1;
const PROC_SELF_FD: &str = "/proc/self/fd";
/// How long [`probe`] waits for the helper.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The program that acts as the helper, held open from the start.
///
/// The helper is started through its open descriptor (`/proc/self/fd/N`), not through the
/// path it was found at: when that path is in the workspace, or somewhere else the
/// sandboxed command can write, a later command could replace the file, and the next
/// helper would be the replacement, running outside the sandbox with the user's rights.
/// Clones share the descriptor.
#[derive(Debug, Clone)]
pub struct Helper {
    exe: Arc<File>,
    /// What it was opened as, for messages.
    name: PathBuf,
}

impl Helper {
    /// This process's own executable, which is what the shell sandbox starts.
    pub fn current_exe() -> io::Result<Helper> {
        let mut helper = Helper::open(Path::new(CURRENT_EXE))?;
        if let Ok(real) = std::fs::read_link(CURRENT_EXE) {
            helper.name = real;
        }
        Ok(helper)
    }

    /// Open `path` (close-on-exec, so it never reaches a command).
    pub fn open(path: &Path) -> io::Result<Helper> {
        // Never below the status descriptor's number: the child makes that one the status
        // pipe before the exec, which would change what `exec_path` names.
        let exe = File::from(fcntl_dupfd_cloexec(File::open(path)?, MIN_HELPER_FD)?);
        Ok(Helper {
            exe: Arc::new(exe),
            name: path.to_path_buf(),
        })
    }

    /// Which file this is: device and inode. Equal for the same program however it is reached.
    pub fn identity(&self) -> io::Result<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        let m = self.exe.metadata()?;
        Ok((m.dev(), m.ino()))
    }

    /// The path to execute: it names the open file in whichever process (a forked child)
    /// inherits the descriptor.
    pub fn exec_path(&self) -> PathBuf {
        PathBuf::from(format!("{PROC_SELF_FD}/{}", self.exe.as_raw_fd()))
    }

    fn name(&self) -> std::path::Display<'_> {
        self.name.display()
    }
}

/// A helper command ready to be started.
pub struct Launch {
    /// Set its environment, working directory and output, make it spawn, and then drop it
    /// (it owns the writing end of the status pipe, which must close).
    pub command: Command,
    /// What to write to the helper's standard input, then close it.
    pub request: Vec<u8>,
    pub status: StatusPipe,
    /// The command executes the helper's descriptor: keep it open until it has.
    _helper: Helper,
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
pub fn launch(helper: &Helper, spec: &Spec) -> io::Result<Launch> {
    let (read, write) = pipe_with(PipeFlags::CLOEXEC)?;
    fcntl_setfl(&read, OFlags::NONBLOCK)?;
    let mut command = Command::new(helper.exec_path());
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
        _helper: helper.clone(),
    })
}

/// Find out whether the namespace sandbox works here by running the helper on a request
/// that only sets the namespaces and mounts up. The error says why not.
pub fn probe(helper: &Helper) -> Result<(), String> {
    // `_helper` stays bound: the command executes its descriptor.
    let Launch {
        mut command,
        request,
        mut status,
        _helper,
    } = launch(helper, &Spec::probe()).map_err(|e| format!("cannot prepare the helper: {e}"))?;
    command.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", helper.name()))?;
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
            helper.name()
        )
    } else {
        format!("the helper failed ({exit}): {stderr}")
    })
}
