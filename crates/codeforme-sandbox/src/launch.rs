//! The caller's side: starting the helper and reading what it reports.

use crate::spec::Spec;
use crate::status::Report;
use crate::{HELPER_ARG, HELPER_FD_ARG, SPEC_FD, STATUS_FD};
use rustix::fs::{MemfdFlags, OFlags, SeekFrom, fcntl_setfl, memfd_create, seek};
use rustix::io::fcntl_dupfd_cloexec;
use rustix::pipe::{PipeFlags, pipe_with};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The running executable, whichever path it was started by (and even if that was replaced).
const CURRENT_EXE: &str = "/proc/self/exe";
/// Lowest descriptor number the open helper, and the parent's ends of the status pipe and of
/// the request, may have: the child makes the last two descriptors [`STATUS_FD`] and
/// [`SPEC_FD`] before the exec, which would change what `exec_path` names.
const MIN_HELPER_FD: RawFd = SPEC_FD + 1;
/// Name of the memory file that carries the request (it shows in `/proc/PID/fd`).
const SPEC_MEMFD_NAME: &str = "codeforme-sandbox-request";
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
        // Never below the descriptors the child sets up for the helper (see `MIN_HELPER_FD`).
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
    /// What to write to the helper's standard input, then close it. Empty for
    /// [`launch_streaming`], whose request is already on its way and whose standard input
    /// is the caller's to set.
    pub request: Vec<u8>,
    pub status: StatusPipe,
    /// The command executes the helper's descriptor: keep it open until it has.
    pub(crate) _helper: Helper,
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

/// How the request reaches the helper.
enum Delivery {
    /// On its standard input, written by the caller after the spawn.
    Stdin,
    /// In a memory file the child sees as [`SPEC_FD`].
    Fd(OwnedFd),
}

/// Move `fd` to a number the child will not overwrite while it sets its descriptors up.
fn above_child_fds(fd: impl std::os::fd::AsFd) -> io::Result<OwnedFd> {
    Ok(fcntl_dupfd_cloexec(fd, MIN_HELPER_FD)?)
}

/// A memory file holding `bytes`, positioned at its start.
fn request_file(bytes: &[u8]) -> io::Result<OwnedFd> {
    let fd = memfd_create(SPEC_MEMFD_NAME, MemfdFlags::CLOEXEC)?;
    let mut file = File::from(fd);
    file.write_all(bytes)?;
    // The child shares this open file, and so its position.
    seek(&file, SeekFrom::Start(0))?;
    above_child_fds(file)
}

/// Prepare `helper` (the codeforme binary) to run `spec`. Standard input is a pipe for the
/// request; output and the rest are the caller's to set.
pub fn launch(helper: &Helper, spec: &Spec) -> io::Result<Launch> {
    launch_with(helper, spec, Delivery::Stdin)
}

/// Like [`launch`], for a command that keeps its standard input: the request travels in a
/// memory file on [`SPEC_FD`] instead, so the caller sets the standard streams, all of
/// them, and nothing is written to the child after the spawn. For a language server, which
/// is spoken to over its standard input for as long as it lives.
pub fn launch_streaming(helper: &Helper, spec: &Spec) -> io::Result<Launch> {
    launch_with(helper, spec, Delivery::Fd(request_file(&spec.to_bytes())?))
}

fn launch_with(helper: &Helper, spec: &Spec, delivery: Delivery) -> io::Result<Launch> {
    let (read, write) = pipe_with(PipeFlags::CLOEXEC)?;
    fcntl_setfl(&read, OFlags::NONBLOCK)?;
    let write = above_child_fds(write)?;
    let mut command = Command::new(helper.exec_path());
    let mut moves = vec![(write, STATUS_FD)];
    let request = match delivery {
        Delivery::Stdin => {
            command.arg(HELPER_ARG).stdin(Stdio::piped());
            spec.to_bytes()
        }
        Delivery::Fd(fd) => {
            command.arg(HELPER_FD_ARG);
            moves.push((fd, SPEC_FD));
            Vec::new()
        }
    };
    // SAFETY: the closure only calls dup2, which is async-signal-safe. It moves each
    // descriptor to the number the helper expects (dup2 clears close-on-exec on the copy);
    // the originals are numbered above both targets, so no move overwrites a later source,
    // and stay open in the parent until the command is dropped.
    unsafe {
        command.pre_exec(move || {
            for (fd, target) in &moves {
                if libc::dup2(fd.as_raw_fd(), *target) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok(Launch {
        command,
        request,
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
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&request);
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
