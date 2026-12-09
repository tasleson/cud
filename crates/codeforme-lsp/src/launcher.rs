//! Starting a server process. The library does not decide how: the caller supplies a
//! [`Launcher`], so the tools can run servers in their sandbox with a scrubbed
//! environment, and tests can serve from memory.

use crate::client::{BoxRead, BoxWrite};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// How often a launcher's [`ReadyCheck`] is asked while a server is starting.
const READY_POLL: Duration = Duration::from_millis(1);

/// What to start. Owned, because it travels to the thread that starts the server.
pub struct LaunchRequest {
    pub server: String,
    /// The program as configured (a name or a path).
    pub program: PathBuf,
    pub args: Vec<String>,
    /// The project root the server serves.
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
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
    /// Asked until it says the server is ready to run, when starting it is not over with
    /// the fork (a sandbox is set up first). `None` if it is.
    pub ready: Option<ReadyCheck>,
    /// Asked when the server ended during the handshake: why it could not even start, if the
    /// launcher knows more than the exit itself (a sandbox that could not execute it).
    pub why_it_ended: Option<ExplainEnd>,
}

/// See [`Transport::why_it_ended`].
pub type ExplainEnd = Box<dyn Fn() -> Option<String> + Send + Sync>;

/// See [`Transport::ready`]: given the process, `Ok(true)` once the server is ready, `Ok(false)`
/// for not yet, and an error when it never will be (it gives up on its own deadline).
pub type ReadyCheck = Box<dyn FnMut(&mut tokio::process::Child) -> std::io::Result<bool> + Send>;

impl Transport {
    /// Wait until the server is ready to run (see [`Transport::ready`]). The wait is on the
    /// async runtime, not on a thread of its own, and it stops with an `Interrupted` error
    /// when `cancel` fires. Dropping the transport after an error ends the server.
    pub async fn wait_ready(&mut self, cancel: &CancellationToken) -> std::io::Result<()> {
        let (Some(mut check), Some(child)) = (self.ready.take(), self.child.as_mut()) else {
            return Ok(());
        };
        let result = loop {
            match check(child) {
                Ok(true) => break Ok(()),
                Ok(false) => {}
                Err(e) => break Err(e),
            }
            tokio::select! {
                () = cancel.cancelled() => break Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "cancelled while the server was starting",
                )),
                () = tokio::time::sleep(READY_POLL) => {}
            }
        };
        if result.is_err() {
            // before the process goes: what the guard ends is more than the process
            self.guard = None;
        }
        result
    }
}

pub trait Launcher: Send + Sync {
    /// The file `program` names: a path (relative ones to `cwd`), or a name found in a
    /// directory of `PATH`. `None` when it does not exist.
    fn locate(&self, program: &str, cwd: &Path) -> Option<PathBuf> {
        locate_program(program, cwd)
    }

    /// Start the server and return at once, with a [`Transport::ready`] check if it is not
    /// ready to run yet.
    ///
    /// The `Manager` calls it on a thread of its own (see `ForkThread`), with its runtime
    /// entered. A server started with `PR_SET_PDEATHSIG` dies when the thread that forked it
    /// ends, so this must be where the fork happens, and it must not wait for anything: that
    /// is what `ready` is for.
    fn launch(&self, req: &LaunchRequest) -> std::io::Result<Transport>;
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
    fn launch(&self, req: &LaunchRequest) -> std::io::Result<Transport> {
        use std::process::Stdio;
        let mut cmd = tokio::process::Command::new(&req.program);
        cmd.args(&req.args)
            .current_dir(&req.cwd)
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
            ready: None,
            why_it_ended: None,
        })
    }
}
