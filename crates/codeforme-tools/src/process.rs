//! Running a child process the way the `bash` tool does, for every tool that spawns one:
//! the sandbox (namespaces, else Landlock), a session of its own (no controlling terminal),
//! a kill of the whole process group (and of the sandbox's PID namespace) when it ends, times
//! out or is cancelled, and capped capture of its output.

use crate::sandbox::{
    NamespacePlan, Prepared, RESTRICT_FAILED_ERRNO, SandboxConfig, apply_in_child, prepare,
};
use crate::scrub::{runtime_dir_hidden, scrubbed_vars_for_shell};
use codeforme_core::{CancellationToken, ToolError};
use codeforme_lsp::{ForkThread, ReadyCheck};
use codeforme_sandbox::launch::{StatusPipe, launch, launch_streaming};
use codeforme_sandbox::pidfd::PidFd;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// Bytes kept from the start and from the end of each stream by default.
pub(crate) const HEAD_BYTES: usize = 16 * 1024;
pub(crate) const TAIL_BYTES: usize = 16 * 1024;
/// How long, in total, to wait for the pipes to close once the command has ended and its
/// process group was killed. A descendant that escaped the group (`setsid`) can keep them
/// open indefinitely; whatever was captured by then is reported.
pub(crate) const DRAIN_GRACE: Duration = Duration::from_secs(2);
pub(crate) const PIPES_STILL_OPEN_NOTE: &str =
    "(a background process kept output open; it may still be running)";
/// Variables set for every command so that nothing waits for a person: git and ssh fail
/// at once instead of asking for a credential.
const ENV_DEFAULTS: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GCM_INTERACTIVE", "never"),
    ("SSH_ASKPASS_REQUIRE", "never"),
];
/// Variables removed, because they name a program that would pop up a prompt.
const ENV_REMOVED: &[&str] = &["SSH_ASKPASS", "GIT_ASKPASS"];

/// How much of one stream is kept: the first `head` and the last `tail` bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub head: usize,
    pub tail: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            head: HEAD_BYTES,
            tail: TAIL_BYTES,
        }
    }
}

/// Head and tail of a byte stream, with the number of bytes dropped in between.
#[derive(Default)]
pub(crate) struct Capped {
    limits: Limits,
    head: Vec<u8>,
    tail: Vec<u8>,
    total: u64,
}

impl Capped {
    pub(crate) fn new(limits: Limits) -> Capped {
        Capped {
            limits,
            ..Capped::default()
        }
    }

    pub(crate) fn push(&mut self, mut chunk: &[u8]) {
        self.total += chunk.len() as u64;
        if self.head.len() < self.limits.head {
            let n = (self.limits.head - self.head.len()).min(chunk.len());
            self.head.extend_from_slice(&chunk[..n]);
            chunk = &chunk[n..];
        }
        if self.limits.tail == 0 {
            return;
        }
        self.tail.extend_from_slice(chunk);
        if self.tail.len() > self.limits.tail * 2 {
            let cut = self.tail.len() - self.limits.tail;
            self.tail.drain(..cut);
        }
    }

    /// Whether bytes were dropped.
    pub(crate) fn truncated(&self) -> bool {
        let tail = self.tail.len().min(self.limits.tail);
        self.total > (self.head.len() + tail) as u64
    }

    pub(crate) fn render(&self) -> String {
        let tail = &self.tail[self.tail.len().saturating_sub(self.limits.tail)..];
        let kept = (self.head.len() + tail.len()) as u64;
        if self.total <= kept {
            // Nothing was dropped: join the halves before decoding so a character that
            // straddles the boundary stays whole.
            let all = [self.head.as_slice(), tail].concat();
            return String::from_utf8_lossy(&all).into_owned();
        }
        // Cut at character boundaries: drop a character the head ends in the middle of,
        // and the remainder of one the tail starts in the middle of.
        let head = match std::str::from_utf8(&self.head) {
            Err(e) if e.error_len().is_none() => &self.head[..e.valid_up_to()],
            _ => &self.head[..],
        };
        let skip = tail
            .iter()
            .take(3)
            .take_while(|&&b| b & 0xC0 == 0x80)
            .count();
        let tail = &tail[skip..];
        let omitted = self.total - (head.len() + tail.len()) as u64;
        let mut s = String::from_utf8_lossy(head).into_owned();
        s.push_str(&format!("\n[... {omitted} bytes omitted ...]\n"));
        s.push_str(&String::from_utf8_lossy(tail));
        s
    }
}

type SharedCapture = Arc<Mutex<Capped>>;

/// Copy `r` into `cap` until it closes. Shared, so what was read survives the task being
/// abandoned.
async fn drain(mut r: impl AsyncRead + Unpin, cap: SharedCapture) {
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => cap.lock().unwrap().push(&buf[..n]),
        }
    }
}

/// Make the child a session and process group leader, so that it has no controlling
/// terminal: it cannot write to the screen of a full-screen UI or wait for input from it.
/// Opening `/dev/tty` fails with ENXIO. The group id equals the child's pid, so killing the
/// group works as before.
fn detach_from_terminal() -> std::io::Result<()> {
    // SAFETY: setsid is async-signal-safe and takes no arguments.
    if unsafe { libc::setsid() } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Have the kernel SIGKILL the child when the process that started it dies, even by SIGKILL,
/// which no handler or destructor can answer. `parent` is that process's id, taken before the
/// fork: a parent that died in between left the child with another one and the signal would
/// never come, so the child refuses to start.
///
/// Linux delivers the signal when the *thread* that forked ends, not the process, and no
/// tokio thread is a safe parent: a `spawn_blocking` thread goes after a few idle seconds,
/// and so does a worker that `block_in_place` handed its core away from (the runtime keeps
/// the thread as a blocking thread and retires it). A child that must outlive any one
/// request is therefore forked by a [`ForkThread`] that lives as long as the child is wanted:
/// the `Manager`'s for a language server, [`FORKER`] for the helper of a command.
#[cfg(target_os = "linux")]
fn die_with_parent(parent: libc::pid_t) -> std::io::Result<()> {
    // SAFETY: prctl and getppid are async-signal-safe plain syscalls.
    unsafe {
        if libc::prctl(
            libc::PR_SET_PDEATHSIG,
            libc::SIGKILL as libc::c_ulong,
            0,
            0,
            0,
        ) < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        if libc::getppid() != parent {
            return Err(std::io::Error::other(
                "the parent process ended while starting",
            ));
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn die_with_parent(_parent: libc::pid_t) -> std::io::Result<()> {
    Ok(())
}

/// SIGKILL the whole process group of a child we started with `setsid`.
fn kill_group(pgid: u32) {
    // SAFETY: plain syscall with integer arguments; a stale group id yields ESRCH.
    unsafe {
        libc::kill(-(pgid as i32), libc::SIGKILL);
    }
}

/// How often to look for init's pid in the helper's report until a handle on it is open.
const PIDFD_WATCH_INTERVAL: Duration = Duration::from_millis(5);

/// What the caller holds of init, the first process of the sandbox's PID namespace.
enum Init {
    /// The helper has not reported its pid yet.
    Unknown,
    /// A handle on it. Init is killed through the handle (a pidfd), never through the bare
    /// pid, which could name another process by the time it is used.
    Pidfd(PidFd),
    /// No handle could be had (a kernel without pidfds, before Linux 5.3, or no descriptor to
    /// spare): the bare pid, which is only used while the helper, which waits for init, still
    /// exists.
    Pid(u32),
    /// It had ended before a handle could be opened (`ESRCH`): there is nothing to kill, and
    /// nothing more to wait for.
    Gone,
}

impl Init {
    /// What opening a handle on `pid` came to.
    fn opened(pid: u32, handle: std::io::Result<PidFd>) -> Init {
        match handle {
            Ok(fd) => Init::Pidfd(fd),
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Init::Gone,
            // ENOSYS, but also EMFILE, ENFILE or EPERM: they say nothing about init, which
            // is then still there and must still be killed.
            Err(_) => Init::Pid(pid),
        }
    }
}

/// The running namespace sandbox as the caller sees it: the helper's report, and a handle on
/// init once its pid is known.
struct NamespaceHandle {
    status: StatusPipe,
    init: Init,
}

impl NamespaceHandle {
    fn new(status: StatusPipe) -> NamespaceHandle {
        NamespaceHandle {
            status,
            init: Init::Unknown,
        }
    }

    /// Whether init's pid has not been seen yet, which is when to keep looking.
    fn waiting_for_init(&self) -> bool {
        matches!(self.init, Init::Unknown)
    }

    /// Open the handle as soon as the helper has reported init's pid. Done while the helper
    /// is alive and waiting for init, which keeps the pid from being reused.
    fn watch(&mut self) {
        let Some(pid) = self.status.poll().init_pid else {
            return;
        };
        self.init = Init::opened(pid, PidFd::open(pid));
    }

    /// SIGKILL init, the first process of the sandbox's PID namespace: the kernel then
    /// kills every process in the namespace, however it detached itself.
    fn kill_init(&mut self) {
        if self.waiting_for_init() {
            self.watch();
        }
        match &self.init {
            Init::Pidfd(fd) => {
                let _ = fd.kill();
            }
            Init::Pid(pid) => {
                // SAFETY: plain syscall with integer arguments; a stale pid yields ESRCH.
                unsafe {
                    libc::kill(*pid as i32, libc::SIGKILL);
                }
            }
            Init::Unknown | Init::Gone => {}
        }
    }
}

/// Kills the process group (and the namespace behind it) when dropped: the agent loop drops
/// tool futures on cancel.
struct Guard {
    armed: bool,
    pgid: Option<u32>,
    namespace: Option<NamespaceHandle>,
}

impl Guard {
    /// Kill the command. The helper must not have been waited for yet: its pid (the group
    /// id) could be another process's afterwards.
    fn kill(&mut self) {
        if let Some(ns) = &mut self.namespace {
            ns.kill_init();
        }
        if let Some(pgid) = self.pgid {
            kill_group(pgid);
        }
    }

    /// The command ended by itself and was waited for: its pids may be reused.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if self.armed {
            self.kill();
        }
    }
}

/// The error for a program that could not be started. A failed Landlock restriction (which
/// happens in the child, just before `exec`) is called out, because the way out is a
/// configuration change. `what` names the thing that failed to start (`the shell`).
pub(crate) fn spawn_failure(what: &str, e: &std::io::Error, sandboxed: bool) -> ToolError {
    if sandboxed && e.raw_os_error() == Some(RESTRICT_FAILED_ERRNO) {
        ToolError::Failed(format!(
            "cannot start {what}: Landlock restriction failed ({e}); set sandbox = \"off\" to run unsandboxed"
        ))
    } else {
        ToolError::Failed(format!("cannot start {what}: {e}"))
    }
}

pub(crate) enum Ended {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
}

/// What to run.
#[derive(Clone, Copy)]
pub(crate) struct Spec<'a> {
    pub program: &'a OsStr,
    pub args: &'a [OsString],
    pub cwd: &'a Path,
    /// Set in addition to the defaults every process gets.
    pub env: &'a [(&'a str, &'a str)],
    /// Removed in addition to the variables every process loses.
    pub env_remove: &'a [OsString],
    /// Also remove the secret variables (see `scrub`) while a sandbox is active; the shell
    /// does, and keeps its environment when nothing sandboxes it.
    pub scrub_secrets: bool,
    pub timeout: Duration,
    pub stdout: Limits,
    pub stderr: Limits,
}

/// What came of running it.
pub(crate) struct Finished {
    pub ended: Ended,
    pub stdout: Capped,
    pub stderr: Capped,
    /// A descendant that escaped the process group still holds the pipes.
    pub pipes_open: bool,
    /// Set when the sandbox could not be applied.
    pub sandbox_note: Option<String>,
    /// The command ran in the namespace sandbox.
    pub namespace: bool,
}

pub(crate) enum RunError {
    /// The program could not be started (`NotFound`: it does not exist).
    Spawn {
        source: std::io::Error,
        sandboxed: bool,
    },
    Wait(std::io::Error),
    /// The sandbox could not be set up, or was required and is unavailable; the message says
    /// what to do about it.
    Setup(String),
}

pub(crate) fn spawn(
    spec: &Spec<'_>,
    sandbox: Prepared,
) -> std::io::Result<(tokio::process::Child, Option<String>)> {
    spawn_with_stdin(spec, sandbox, Stdio::null(), false)
}

/// Variables, working directory and the rest that every command gets, on top of the program.
fn configure(cmd: &mut Command, spec: &Spec<'_>) {
    cmd.current_dir(spec.cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in ENV_DEFAULTS.iter().chain(spec.env) {
        cmd.env(k, v);
    }
    for k in ENV_REMOVED {
        cmd.env_remove(k);
    }
    for k in spec.env_remove {
        cmd.env_remove(k);
    }
    // SAFETY: the closure only calls `setsid`, which is async-signal-safe. `pre_exec`
    // closures run in the order they were added, and callers add theirs after this one, so
    // `setsid` happens first.
    unsafe {
        cmd.pre_exec(detach_from_terminal);
    }
}

/// [`spawn`] with a choice of standard input (a language server talks over a pipe) and of
/// whether the child must die with this process (see [`die_with_parent`]). Only the Landlock
/// backends: the namespace backend has its own start-up (see [`spawn_namespace_server`] for a
/// long-lived child and `run` for a command).
pub(crate) fn spawn_with_stdin(
    spec: &Spec<'_>,
    sandbox: Prepared,
    stdin: Stdio,
    kill_with_parent: bool,
) -> std::io::Result<(tokio::process::Child, Option<String>)> {
    let mut cmd = Command::new(spec.program);
    cmd.args(spec.args).stdin(stdin);
    configure(&mut cmd, spec);
    if kill_with_parent {
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: the closure only makes async-signal-safe syscalls; it runs after `setsid`.
        unsafe {
            cmd.pre_exec(move || die_with_parent(parent));
        }
    }
    let note = match sandbox {
        Prepared::Off => None,
        Prepared::Unavailable(why) => Some(format!(
            "[sandbox: {why}; this command ran WITHOUT write restrictions]"
        )),
        Prepared::Enforced(ruleset, fallback) => {
            let mut slot = Some(*ruleset);
            // SAFETY: the closure only calls `apply_in_child`, which is limited to
            // async-signal-safe syscalls and neither allocates nor frees (see its docs).
            unsafe {
                cmd.pre_exec(move || apply_in_child(&mut slot));
            }
            fallback.map(|f| format!("[sandbox: {f}]"))
        }
        Prepared::Namespace(_) | Prepared::Refused(_) => {
            return Err(std::io::Error::other(
                "the namespace sandbox is started by `run`, not by `spawn_with_stdin`",
            ));
        }
    };
    cmd.spawn().map(|c| (c, note))
}

/// Starts a prepared command: where the fork happens (see [`die_with_parent`]).
pub(crate) type Fork = fn(Command) -> std::io::Result<tokio::process::Child>;

/// Where the helper of every command is forked: a thread that lives as long as the process,
/// so that no end of a runtime thread can kill a command that is still running (a command
/// may run for ten minutes, and the runtime is free to retire the worker that started it).
static FORKER: ForkThread = ForkThread::new("codeforme-forker");

/// Fork on the process-wide [`FORKER`] and wait for it, which takes as long as the fork.
fn fork_on_forker(mut cmd: Command) -> std::io::Result<tokio::process::Child> {
    FORKER.run_blocking(move || {
        let child = cmd.spawn();
        // the command owns the write end of the status pipe: it closes now, not when the
        // caller gets round to it, for the reader to see the end
        drop(cmd);
        child
    })?
}

/// Fork on this thread, which is the one a server must be started from already: the
/// `Manager`'s launcher thread.
fn fork_here(mut cmd: Command) -> std::io::Result<tokio::process::Child> {
    cmd.spawn()
}

/// The paths to hide, without the ones that contain the workspace: hiding a directory above
/// the project would hide the project.
fn hide_paths_for<'a>(plan: &'a NamespacePlan, workspace: &Path) -> Vec<&'a Path> {
    plan.hide_paths
        .iter()
        .map(PathBuf::as_path)
        .filter(|h| !workspace.starts_with(h))
        .collect()
}

/// Start the program through the namespace helper (a copy of codeforme's own binary): the
/// command, the workspace and the paths travel to it as data, and it reports on a pipe of its
/// own. With `stdin` the child keeps that standard input for as long as it lives and the data
/// travels on a descriptor of its own (see `launch_streaming`); without it, standard input
/// is the pipe the data is written to and then closed.
fn spawn_namespace(
    spec: &Spec<'_>,
    plan: &NamespacePlan,
    workspace: &Path,
    stdin: Option<Stdio>,
    fork: Fork,
) -> std::io::Result<(tokio::process::Child, StatusPipe)> {
    let mut request = codeforme_sandbox::Spec::new(spec.program, spec.args, spec.cwd, workspace);
    request.write_paths = plan
        .write_paths
        .iter()
        .map(|p| p.as_path().into())
        .collect();
    request.hide_paths = hide_paths_for(plan, workspace)
        .into_iter()
        .map(|p| p.into())
        .collect();
    request.expose_paths = plan
        .expose_paths
        .iter()
        .map(|p| p.as_path().into())
        .collect();
    request.network = plan.network;
    request.git_writable = plan.git_writable;
    request.tmp_size = plan.tmp_size.clone();
    let streaming = stdin.is_some();
    let launched = if streaming {
        launch_streaming(&plan.helper, &request)?
    } else {
        launch(&plan.helper, &request)?
    };
    let status = launched.status;
    let mut cmd = Command::from(launched.command);
    configure(&mut cmd, spec);
    if let Some(stdin) = stdin {
        cmd.stdin(stdin);
    }
    // If codeforme dies, the helper does, and init with it (see `PR_SET_PDEATHSIG` there).
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: the closure only makes async-signal-safe syscalls; it runs after `setsid`.
    unsafe {
        cmd.pre_exec(move || die_with_parent(parent));
    }
    // the command owns the writing end of the status pipe; `fork` closes it
    let mut child = fork(cmd)?;
    if !streaming && let Some(mut stdin) = child.stdin.take() {
        let bytes = launched.request;
        tokio::spawn(async move {
            // a helper that failed early has closed its end; its error reaches us otherwise
            let _ = stdin.write_all(&bytes).await;
        });
    }
    Ok((child, status))
}

/// How long a language server's sandbox gets to be set up before it is given up on. Set-up is
/// a few milliseconds of mounts; this only bounds a helper that hangs.
const SERVER_START_TIMEOUT: Duration = Duration::from_secs(10);

/// Ends a language server's PID namespace through init's pidfd when dropped, whichever way
/// the server went away: init's death takes with it every process the server started, also
/// those that left its process group. The handle is shared with the server's
/// [`NamespaceServer::why_it_ended`], which reads the helper's report after the fact.
pub(crate) struct NamespaceGuard(Arc<Mutex<NamespaceHandle>>);

impl Drop for NamespaceGuard {
    fn drop(&mut self) {
        self.0.lock().unwrap().kill_init();
    }
}

/// A language server (or any long-lived child) started in the namespace sandbox.
pub(crate) struct NamespaceServer {
    pub child: tokio::process::Child,
    pub guard: NamespaceGuard,
    /// When the set-up is given up on.
    deadline: std::time::Instant,
}

impl NamespaceServer {
    /// What the helper has to say about a server that ended: that the program could not be
    /// executed, which is reported after the start was. Meant to be asked once the server
    /// has ended, when nothing more is to come.
    pub fn why_it_ended(&self) -> codeforme_lsp::ExplainEnd {
        let handle = self.guard.0.clone();
        Box::new(move || {
            let mut handle = handle.lock().unwrap();
            let (errno, text) = handle.status.poll().exec_error.clone()?;
            Some(exec_failure(errno, &text))
        })
    }
}

/// The report of a program that could not be executed, with what to look at first: inside
/// the sandbox `/tmp` is a new, empty directory and the hidden paths are covered.
fn exec_failure(errno: i32, text: &str) -> String {
    let text = if text.is_empty() {
        std::io::Error::from_raw_os_error(errno).to_string()
    } else {
        text.to_string()
    };
    format!(
        "{text}; the program must exist inside the sandbox (not under /tmp, which the sandbox replaces, nor under a hidden path) and be executable, with a valid interpreter if it is a script"
    )
}

/// Start `spec.program` in the namespace sandbox with a pipe for each of its standard
/// streams and hand over the child with a [`NamespaceGuard`] on init. It returns as soon as
/// the helper is forked: the set-up is under way, not over, and [`NamespaceServer::ready`]
/// is the check that waits for it (a failed set-up is an error that says why).
///
/// Like every server, it dies with this process (see [`die_with_parent`]): call this on the
/// thread that is to be its parent, which must live as long as the server is wanted. It is
/// killed through init's pidfd when the guard is dropped.
///
/// A program that cannot be executed is not always seen by the check: set-up is reported
/// before the exec, and the report of a failed exec comes after it.
/// [`NamespaceServer::why_it_ended`] has it for the caller that sees the server end.
pub(crate) fn spawn_namespace_server(
    spec: &Spec<'_>,
    plan: &NamespacePlan,
    workspace: &Path,
) -> std::io::Result<NamespaceServer> {
    let (child, status) = spawn_namespace(spec, plan, workspace, Some(Stdio::piped()), fork_here)?;
    // from here a failure drops the guard, which ends whatever the helper started
    let guard = NamespaceGuard(Arc::new(Mutex::new(NamespaceHandle::new(status))));
    Ok(NamespaceServer {
        child,
        guard,
        deadline: std::time::Instant::now() + SERVER_START_TIMEOUT,
    })
}

impl NamespaceServer {
    /// Looks at the helper's report until the sandbox is set up and the program is about to
    /// run, and then hands `on_ready` what the sandbox could not do (already worded as
    /// `[sandbox: ...]`). Fails with why when the set-up does, when the helper ends first or
    /// when [`SERVER_START_TIMEOUT`] has passed since the fork.
    pub fn ready(&self, on_ready: impl FnOnce(Vec<String>) + Send + 'static) -> ReadyCheck {
        let handle = self.guard.0.clone();
        let deadline = self.deadline;
        let mut on_ready = Some(on_ready);
        Box::new(move |child| {
            let mut handle = handle.lock().unwrap();
            handle.watch();
            let report = handle.status.poll();
            if let Some(why) = &report.error {
                return Err(std::io::Error::other(setup_failure(why)));
            }
            if let Some((errno, text)) = &report.exec_error {
                return Err(std::io::Error::new(
                    std::io::Error::from_raw_os_error(*errno).kind(),
                    exec_failure(*errno, text),
                ));
            }
            if report.exec && !handle.waiting_for_init() {
                let notes = handle
                    .status
                    .poll()
                    .notes
                    .iter()
                    .map(|n| format!("[sandbox: {n}]"))
                    .collect();
                if let Some(on_ready) = on_ready.take() {
                    on_ready(notes);
                }
                return Ok(true);
            }
            if let Some(exit) = child.try_wait()? {
                return Err(std::io::Error::other(setup_failure(&format!(
                    "the sandbox helper ended ({exit}) without starting the server"
                ))));
            }
            if std::time::Instant::now() >= deadline {
                return Err(std::io::Error::other(setup_failure(
                    "the sandbox helper did not answer in time",
                )));
            }
            Ok(false)
        })
    }
}

/// The error for a sandbox that could not be set up, with the way out.
fn setup_failure(why: &str) -> String {
    format!(
        "cannot start the sandbox: {why}; set sandbox = \"landlock\" or \"off\" to run without namespaces"
    )
}

/// What a finished helper says about whether the command ran.
fn namespace_failure(status: &mut StatusPipe, exit: &ExitStatus) -> Option<RunError> {
    let report = status.poll();
    if report.started() {
        return None;
    }
    if let Some((errno, _)) = report.exec_error {
        return Some(RunError::Spawn {
            source: std::io::Error::from_raw_os_error(errno),
            sandboxed: true,
        });
    }
    let why = match &report.error {
        Some(e) => e.clone(),
        None => format!("the sandbox helper ended ({exit}) without starting the command"),
    };
    Some(RunError::Setup(setup_failure(&why)))
}

/// Start the program under the sandbox and wait until it ends, `spec.timeout` passes or
/// `cancel` fires; in every case the process group (and the sandbox's PID namespace) is
/// killed afterwards.
pub(crate) async fn run(
    spec: &Spec<'_>,
    sandbox: &SandboxConfig,
    workspace: &Path,
    cancel: &CancellationToken,
) -> Result<Finished, RunError> {
    let prepared = prepare(sandbox, workspace);
    let sandboxed = matches!(prepared, Prepared::Enforced(..) | Prepared::Namespace(_));
    let mut env_remove = spec.env_remove.to_vec();
    if sandboxed && spec.scrub_secrets {
        env_remove.extend(scrubbed_vars_for_shell(sandbox));
    }
    if let Prepared::Namespace(plan) = &prepared {
        env_remove.extend(runtime_dir_hidden(sandbox, &plan.hide_paths));
    }
    let spec = &Spec {
        env_remove: &env_remove,
        ..*spec
    };
    let (mut child, mut sandbox_notes, namespace) = match prepared {
        Prepared::Refused(msg) => return Err(RunError::Setup(msg)),
        Prepared::Namespace(plan) => {
            tracing::debug!("running {:?} in the namespace sandbox", spec.program);
            let (child, status) = spawn_namespace(spec, &plan, workspace, None, fork_on_forker)
                .map_err(|source| RunError::Spawn { source, sandboxed })?;
            (child, Vec::new(), Some(status))
        }
        other => {
            let (child, note) =
                spawn(spec, other).map_err(|source| RunError::Spawn { source, sandboxed })?;
            (child, note.into_iter().collect(), None)
        }
    };
    let pgid = child.id();
    let mut guard = Guard {
        armed: true,
        pgid,
        namespace: namespace.map(NamespaceHandle::new),
    };
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let out = SharedCapture::new(Mutex::new(Capped::new(spec.stdout)));
    let err = SharedCapture::new(Mutex::new(Capped::new(spec.stderr)));
    let mut out_task = tokio::spawn(drain(stdout, out.clone()));
    let mut err_task = tokio::spawn(drain(stderr, err.clone()));

    let deadline = tokio::time::sleep(spec.timeout);
    tokio::pin!(deadline);
    let ended = loop {
        let watching = guard
            .namespace
            .as_ref()
            .is_some_and(|n| n.waiting_for_init());
        tokio::select! {
            st = child.wait() => break match st {
                Ok(st) => Ended::Exited(st),
                Err(e) => return Err(RunError::Wait(e)),
            },
            _ = &mut deadline => break Ended::TimedOut,
            _ = cancel.cancelled() => break Ended::Cancelled,
            _ = tokio::time::sleep(PIDFD_WATCH_INTERVAL), if watching => {
                if let Some(ns) = &mut guard.namespace {
                    ns.watch();
                }
            }
        }
    };
    // Leftover background processes die with the command; this also closes the pipes. The
    // namespace is killed through its init, and the helper's group goes with it.
    if !matches!(ended, Ended::Exited(_)) {
        guard.kill();
        let _ = child.wait().await;
    } else if guard.namespace.is_none()
        && let Some(pgid) = pgid
    {
        // Not with the namespace backend: init's death took everything with it, and the
        // helper's pid is free to be reused now that it has been waited for.
        kill_group(pgid);
    }
    guard.disarm();
    if let (Ended::Exited(st), Some(ns)) = (&ended, &mut guard.namespace)
        && let Some(failure) = namespace_failure(&mut ns.status, st)
    {
        return Err(failure);
    }
    if let Some(ns) = &mut guard.namespace {
        sandbox_notes.extend(
            ns.status
                .poll()
                .notes
                .iter()
                .map(|n| format!("[sandbox: {n}]")),
        );
    }
    // One deadline for both pipes, not one each.
    let pipes_open = tokio::time::timeout(DRAIN_GRACE, async {
        let _ = tokio::join!(&mut out_task, &mut err_task);
    })
    .await
    .is_err();
    if pipes_open {
        out_task.abort();
        err_task.abort();
    }
    let take = |cap: &SharedCapture, limits| {
        std::mem::replace(&mut *cap.lock().unwrap(), Capped::new(limits))
    };
    Ok(Finished {
        ended,
        stdout: take(&out, spec.stdout),
        stderr: take(&err, spec.stderr),
        pipes_open,
        sandbox_note: (!sandbox_notes.is_empty()).then(|| sandbox_notes.join("\n")),
        namespace: guard.namespace.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_hidden_path_above_the_workspace_is_not_hidden() {
        let plan = NamespacePlan {
            helper: codeforme_sandbox::launch::Helper::open(Path::new("/bin/false")).unwrap(),
            write_paths: vec![],
            hide_paths: vec![
                "/home/u/.ssh".into(),
                "/home/u/.config".into(),
                "/home/u".into(),
            ],
            network: true,
            expose_paths: vec![],
            tmp_size: "1G".into(),
            git_writable: false,
        };
        let ws = Path::new("/home/u/.config/proj");
        assert_eq!(hide_paths_for(&plan, ws), [Path::new("/home/u/.ssh")]);
        // a sibling whose name merely starts the same way is not an ancestor
        let ws = Path::new("/home/u/.ssh-keys/proj");
        assert_eq!(hide_paths_for(&plan, ws).len(), 2);
    }

    #[test]
    fn a_gone_init_is_not_waited_for_again() {
        let gone = std::io::Error::from_raw_os_error(libc::ESRCH);
        let init = Init::opened(1, Err(gone));
        assert!(matches!(init, Init::Gone));
        // anything but ESRCH leaves init alive and to be killed, by its pid if need be
        for errno in [libc::ENOSYS, libc::EMFILE, libc::ENFILE, libc::EPERM] {
            let err = std::io::Error::from_raw_os_error(errno);
            assert!(matches!(Init::opened(7, Err(err)), Init::Pid(7)), "{errno}");
        }
        let own = PidFd::open(std::process::id()).unwrap();
        assert!(matches!(Init::opened(1, Ok(own)), Init::Pidfd(_)));
    }

    #[test]
    fn capped_unit() {
        let mut c = Capped::default();
        c.push(b"abc");
        assert_eq!(c.render(), "abc");
        assert!(!c.truncated());
        let mut c = Capped::default();
        for _ in 0..100 {
            c.push(&[b'a'; 1000]);
        }
        c.push(b"END");
        assert!(c.truncated());
        let r = c.render();
        assert!(
            r.starts_with("aaa") && r.ends_with("aaaEND"),
            "len {}",
            r.len()
        );
        assert!(r.contains(&format!(
            "[... {} bytes omitted ...]",
            100_003 - HEAD_BYTES - TAIL_BYTES
        )));
    }

    #[test]
    fn capped_with_no_tail_keeps_only_the_head() {
        let mut c = Capped::new(Limits { head: 4, tail: 0 });
        c.push(b"ab");
        c.push(b"cdefgh");
        assert_eq!(c.render(), "abcd\n[... 4 bytes omitted ...]\n");
    }

    #[test]
    fn capped_render_cuts_at_character_boundaries() {
        // 'x', then two-byte characters, then 'z': both cuts land inside a character
        let text = format!("x{}z", "\u{e9}".repeat(40_000));
        let mut c = Capped::default();
        for chunk in text.as_bytes().chunks(1001) {
            c.push(chunk);
        }
        let r = c.render();
        assert!(!r.contains('\u{fffd}'), "replacement character in output");
        let (head, rest) = r.split_once("\n[... ").unwrap();
        let (n, tail) = rest.split_once(" bytes omitted ...]\n").unwrap();
        assert!(head.starts_with("x\u{e9}") && tail.ends_with("\u{e9}z"));
        assert_eq!(
            n.parse::<usize>().unwrap() + head.len() + tail.len(),
            text.len()
        );
        // text that was not cut is returned whole, even across the head/tail seam
        let mut c = Capped::default();
        let whole = format!("x{}", "\u{e9}".repeat(HEAD_BYTES / 2));
        c.push(whole.as_bytes());
        assert_eq!(c.render(), whole);
    }

    /// Start `sleep` from a thread that then ends, and say whether the child outlived it.
    #[cfg(target_os = "linux")]
    fn outlives_its_spawning_thread(kill_with_parent: bool, wait: Duration) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let args = [OsString::from("60")];
                let spec = Spec {
                    program: OsStr::new("sleep"),
                    args: &args,
                    cwd: Path::new("/"),
                    env: &[],
                    env_remove: &[],
                    scrub_secrets: false,
                    timeout: Duration::from_secs(5),
                    stdout: Limits::default(),
                    stderr: Limits::default(),
                };
                let (child, _) =
                    spawn_with_stdin(&spec, Prepared::Off, Stdio::null(), kill_with_parent)
                        .unwrap();
                tx.send(child.id().unwrap()).unwrap();
                // dropping the handle would kill it too, which is not what is tested
                std::mem::forget(child);
            });
        });
        let pid = rx.recv().unwrap() as libc::pid_t;
        let gone = |pid| {
            // a killed child lingers as a zombie until whoever inherited it reaps it
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .map(|s| s.rsplit(") ").next().unwrap_or("").starts_with('Z'))
                .unwrap_or(true)
        };
        let deadline = Instant::now() + wait;
        while !gone(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let alive = !gone(pid);
        // SAFETY: plain syscall on a process this test started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        alive
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_server_dies_with_the_thread_that_started_it_only_when_asked() {
        assert!(outlives_its_spawning_thread(
            false,
            Duration::from_millis(500)
        ));
        assert!(!outlives_its_spawning_thread(true, Duration::from_secs(5)));
    }

    #[tokio::test]
    async fn unsupported_landlock_is_reported_not_fatal() {
        // Exercise the note path directly: an Unavailable sandbox still runs the command.
        let args = [OsString::from("-c"), OsString::from("echo ran")];
        let spec = Spec {
            program: OsStr::new("sh"),
            args: &args,
            cwd: Path::new("/"),
            env: &[],
            env_remove: &[],
            scrub_secrets: false,
            timeout: Duration::from_secs(5),
            stdout: Limits::default(),
            stderr: Limits::default(),
        };
        let (mut child, note) = spawn(
            &spec,
            Prepared::Unavailable("Landlock is not available on this system (test)".into()),
        )
        .unwrap();
        assert!(note.unwrap().contains("WITHOUT write restrictions"));
        let st = child.wait().await.unwrap();
        assert!(st.success());
    }
}
