//! Starting a server process. The library does not decide how: the caller supplies a
//! [`Launcher`], so the tools can run servers in their sandbox with a scrubbed
//! environment, and tests can serve from memory.

use crate::client::{BoxRead, BoxWrite};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

/// What to start.
pub struct LaunchRequest<'a> {
    pub server: &'a str,
    /// The program as configured (a name or a path).
    pub program: &'a Path,
    pub args: &'a [String],
    /// The project root the server serves.
    pub cwd: &'a Path,
    pub env: &'a [(String, String)],
    /// Fires when the caller no longer wants the server: a launcher that waits for it to be
    /// ready gives up then.
    pub cancel: &'a CancellationToken,
}

/// The ends of a started server.
pub struct Transport {
    pub reader: BoxRead,
    pub writer: BoxWrite,
    /// The server's standard error, which goes to the log.
    pub stderr: Option<BoxRead>,
    /// The process. It must lead its own process group (`setsid`): when the server ends
    /// or is dropped the whole group is killed, so that what it started goes with it. A
    /// server served from memory has none.
    pub child: Option<tokio::process::Child>,
    /// Something that ends what `child` started when it is dropped, which happens just
    /// before the process group is killed: a server in a PID namespace is ended through its
    /// init, which also ends processes that left the group. `None` if the group is enough.
    pub guard: Option<Box<dyn Send>>,
    /// Asked when the server ended during the handshake: why it could not even start, if the
    /// launcher knows more than the exit itself (a sandbox that could not execute it).
    pub why_it_ended: Option<ExplainEnd>,
}

/// See [`Transport::why_it_ended`].
pub type ExplainEnd = Box<dyn Fn() -> Option<String> + Send + Sync>;

pub trait Launcher: Send + Sync {
    /// The file `program` names: a path (relative ones to `cwd`), or a name found in a
    /// directory of `PATH`. `None` when it does not exist.
    fn locate(&self, program: &str, cwd: &Path) -> Option<PathBuf> {
        locate_program(program, cwd)
    }

    /// Start the server. It may block until the server is ready to run (a sandbox is set up
    /// first), so a caller on an async runtime must not do it on a thread that cannot spare
    /// the time; the server also dies with the thread that started it, so it must be one
    /// that lives as long as the session (see `Manager`).
    fn launch(&self, req: &LaunchRequest<'_>) -> std::io::Result<Transport>;
}

pub fn locate_program(program: &str, cwd: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let usable = |p: &Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        let p = cwd.join(program);
        return usable(&p).then_some(p);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(program))
        .find(|p| usable(p))
}

/// Starts the program as it is, without a sandbox or environment changes: for the tests
/// of this crate.
#[cfg(feature = "testing")]
pub struct ProcessLauncher;

#[cfg(feature = "testing")]
impl Launcher for ProcessLauncher {
    fn launch(&self, req: &LaunchRequest<'_>) -> std::io::Result<Transport> {
        use std::process::Stdio;
        let mut cmd = tokio::process::Command::new(req.program);
        cmd.args(req.args)
            .current_dir(req.cwd)
            .envs(req.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // SAFETY: the closure only calls `setsid`, which is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn()?;
        Ok(Transport {
            writer: Box::new(child.stdin.take().expect("piped")),
            reader: Box::new(child.stdout.take().expect("piped")),
            stderr: child.stderr.take().map(|s| Box::new(s) as BoxRead),
            child: Some(child),
            guard: None,
            why_it_ended: None,
        })
    }
}
