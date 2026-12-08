//! `bash`: run a shell command. The only built-in tool that spawns a process.

use crate::env::ToolEnv;
use crate::gitwatch::{GitSnapshot, warnings};
use crate::path::resolve_in_workspace;
use crate::sandbox::{Prepared, RESTRICT_FAILED_ERRNO, SandboxConfig, apply_in_child, prepare};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MAX_TIMEOUT_SECS: u64 = 600;
/// Bytes kept from the start and from the end of each stream.
pub const HEAD_BYTES: usize = 16 * 1024;
pub const TAIL_BYTES: usize = 16 * 1024;
/// How long, in total, to wait for the pipes to close once the command has ended and its
/// process group was killed. A descendant that escaped the group (`setsid`) can keep them
/// open indefinitely; whatever was captured by then is reported.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
const PIPES_STILL_OPEN_NOTE: &str =
    "(a background process kept output open; it may still be running)";
const SHELLS: &[&str] = &["bash", "sh"];
/// Variables set for every command so that nothing waits for a person: git and ssh fail
/// at once instead of asking for a credential.
const ENV_DEFAULTS: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GCM_INTERACTIVE", "never"),
    ("SSH_ASKPASS_REQUIRE", "never"),
];
/// Variables removed, because they name a program that would pop up a prompt.
const ENV_REMOVED: &[&str] = &["SSH_ASKPASS", "GIT_ASKPASS"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    command: String,
    timeout: Option<u64>,
    cwd: Option<String>,
}

pub struct Bash {
    env: Arc<ToolEnv>,
    sandbox: SandboxConfig,
}

impl Bash {
    pub fn new(env: Arc<ToolEnv>, sandbox: SandboxConfig) -> Bash {
        Bash { env, sandbox }
    }
}

/// Head and tail of a byte stream, with the number of bytes dropped in between.
#[derive(Default)]
struct Capped {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: u64,
}

impl Capped {
    fn push(&mut self, mut chunk: &[u8]) {
        self.total += chunk.len() as u64;
        if self.head.len() < HEAD_BYTES {
            let n = (HEAD_BYTES - self.head.len()).min(chunk.len());
            self.head.extend_from_slice(&chunk[..n]);
            chunk = &chunk[n..];
        }
        self.tail.extend_from_slice(chunk);
        if self.tail.len() > TAIL_BYTES * 2 {
            let cut = self.tail.len() - TAIL_BYTES;
            self.tail.drain(..cut);
        }
    }

    fn render(&self) -> String {
        let tail = &self.tail[self.tail.len().saturating_sub(TAIL_BYTES)..];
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

/// SIGKILL the whole process group of a child we started with `setsid`.
fn kill_group(pgid: u32) {
    // SAFETY: plain syscall with integer arguments; a stale group id yields ESRCH.
    unsafe {
        libc::kill(-(pgid as i32), libc::SIGKILL);
    }
}

/// Kills the process group when dropped: the agent loop drops tool futures on cancel.
struct GroupGuard(Option<u32>);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.0 {
            kill_group(pgid);
        }
    }
}

/// The error for a shell that could not be started. A failed Landlock restriction (which
/// happens in the child, just before `exec`) is called out, because the way out is a
/// configuration change.
fn spawn_failure(e: &std::io::Error, sandboxed: bool) -> ToolError {
    if sandboxed && e.raw_os_error() == Some(RESTRICT_FAILED_ERRNO) {
        ToolError::Failed(format!(
            "cannot start the shell: Landlock restriction failed ({e}); set sandbox = \"off\" to run unsandboxed"
        ))
    } else {
        ToolError::Failed(format!("cannot start the shell: {e}"))
    }
}

enum Ended {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
}

fn spawn(
    shell: &str,
    command: &str,
    cwd: &std::path::Path,
    sandbox: Prepared,
) -> std::io::Result<(tokio::process::Child, Option<String>)> {
    let mut cmd = Command::new(shell);
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in ENV_DEFAULTS {
        cmd.env(k, v);
    }
    for k in ENV_REMOVED {
        cmd.env_remove(k);
    }
    // SAFETY: the closure only calls `setsid`, which is async-signal-safe. It is added before
    // the sandbox's closure and so runs first.
    unsafe {
        cmd.pre_exec(detach_from_terminal);
    }
    let note = match sandbox {
        Prepared::Off => None,
        Prepared::Unavailable(why) => Some(format!(
            "[sandbox: {why}; this command ran WITHOUT write restrictions]"
        )),
        Prepared::Enforced(ruleset) => {
            let mut slot = Some(*ruleset);
            // SAFETY: the closure only calls `apply_in_child`, which is limited to
            // async-signal-safe syscalls and neither allocates nor frees (see its docs).
            unsafe {
                cmd.pre_exec(move || apply_in_child(&mut slot));
            }
            None
        }
    };
    cmd.spawn().map(|c| (c, note))
}

#[async_trait]
impl Tool for Bash {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        "Run a shell command (bash -c) in the workspace and return its exit code, stdout and stderr. \
         Use it for builds, tests and tools that have no dedicated tool; for searching and editing prefer \
         grep, glob, read_file and edit. stdin is empty, default timeout 120s (max 600s). When the command ends, \
         times out or is cancelled its process group is killed; a process that starts its own session (setsid) \
         escapes that and may keep running. The command has no terminal: /dev/tty cannot be opened, and git and \
         ssh do not prompt for credentials (GIT_TERMINAL_PROMPT=0, no askpass). Long output keeps its start and end. Writes are restricted to the \
         workspace, /tmp and a few other places where the OS supports it, but that includes the workspace's \
         .git directory (changes there are reported in the output). Other file changes made by the shell cannot be undone."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The command line to run."},
                "timeout": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_SECS, "description": "Timeout in seconds (default 120)."},
                "cwd": {"type": "string", "description": "Directory to run in, relative to the workspace root (default: the root)."}
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let Input {
            command,
            timeout,
            cwd,
        } = ToolError::parse_input(input)?;
        if command.trim().is_empty() {
            return Err(ToolError::InvalidInput("command is empty".into()));
        }
        let timeout = Duration::from_secs(
            timeout
                .unwrap_or(DEFAULT_TIMEOUT_SECS)
                .clamp(1, MAX_TIMEOUT_SECS),
        );
        let root = ctx
            .workspace_root
            .canonicalize()
            .map_err(|e| ToolError::Failed(format!("workspace root unavailable: {e}")))?;
        let dir = match &cwd {
            Some(c) => {
                let d = resolve_in_workspace(&root, c)?;
                if !d.is_dir() {
                    return Err(ToolError::Failed(format!("cwd {c} is not a directory")));
                }
                d
            }
            None => root.clone(),
        };
        self.env.recorder().note(&format!("bash: {command}"));
        let git_before = GitSnapshot::take(&root);

        let mut spawned = None;
        let mut last_err = None;
        for shell in SHELLS {
            let prepared = prepare(&self.sandbox, &root);
            let sandboxed = matches!(prepared, Prepared::Enforced(_));
            match spawn(shell, &command, &dir, prepared) {
                Ok(s) => {
                    spawned = Some(s);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => last_err = Some(e),
                Err(e) => return Err(spawn_failure(&e, sandboxed)),
            }
        }
        let Some((mut child, sandbox_note)) = spawned else {
            return Err(ToolError::Failed(format!(
                "no shell found ({})",
                last_err.map_or_else(String::new, |e| e.to_string())
            )));
        };
        let pgid = child.id();
        let mut guard = GroupGuard(pgid);
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        let out = SharedCapture::default();
        let err = SharedCapture::default();
        let mut out_task = tokio::spawn(drain(stdout, out.clone()));
        let mut err_task = tokio::spawn(drain(stderr, err.clone()));

        let ended = tokio::select! {
            st = child.wait() => match st {
                Ok(st) => Ended::Exited(st),
                Err(e) => return Err(ToolError::Failed(format!("waiting for the command failed: {e}"))),
            },
            _ = tokio::time::sleep(timeout) => Ended::TimedOut,
            _ = ctx.cancel.cancelled() => Ended::Cancelled,
        };
        // Leftover background processes die with the command; this also closes the pipes.
        if let Some(pgid) = pgid {
            kill_group(pgid);
        }
        if !matches!(ended, Ended::Exited(_)) {
            let _ = child.wait().await;
        }
        guard.0 = None;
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
        let (out, err) = (out.lock().unwrap(), err.lock().unwrap());

        let mut text = String::new();
        if let Some(n) = sandbox_note {
            text.push_str(&n);
            text.push('\n');
        }
        let status_line = match &ended {
            Ended::Exited(st) => match (st.code(), st.signal()) {
                (Some(c), _) => format!("exit code: {c}"),
                (None, Some(s)) => format!("terminated by signal {s}"),
                _ => "exited abnormally".into(),
            },
            Ended::TimedOut => format!(
                "timed out after {}s; the process group was killed",
                timeout.as_secs()
            ),
            Ended::Cancelled => "cancelled; the process group was killed".into(),
        };
        text.push_str(&status_line);
        text.push('\n');
        if pipes_open {
            text.push_str(PIPES_STILL_OPEN_NOTE);
            text.push('\n');
        }
        let (o, e) = (out.render(), err.render());
        if o.is_empty() && e.is_empty() {
            text.push_str("(no output)\n");
        }
        if !o.is_empty() {
            text.push_str("stdout:\n");
            text.push_str(&o);
            if !o.ends_with('\n') {
                text.push('\n');
            }
        }
        if !e.is_empty() {
            text.push_str("stderr:\n");
            text.push_str(&e);
            if !e.ends_with('\n') {
                text.push('\n');
            }
        }
        // The sandbox cannot keep the shell out of `.git`; say so when it got in.
        let git_changes = git_before.changes();
        for w in warnings(&root, &git_changes) {
            // the human sees it even without --verbose
            self.env.notice(&w);
            text.push_str(&w);
            text.push('\n');
        }
        for c in &git_changes {
            let rec = self.env.recorder();
            let shown = c.path.strip_prefix(&root).unwrap_or(&c.path).display();
            rec.note(&format!("bash modified {shown} ({:?})", c.what));
            if c.restorable {
                rec.git_file_changed(&c.path, c.before.as_ref(), c.after.as_deref());
            }
        }
        match ended {
            Ended::Exited(_) => Ok(ToolOutput::text(text)),
            _ => Err(ToolError::Failed(text)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{SandboxMode, supported};
    use crate::testutil::Fixture;
    use codeforme_core::CancellationToken;
    use std::path::Path;
    use std::time::Instant;

    fn tool(mode: SandboxMode) -> Bash {
        Bash::new(
            ToolEnv::detached(),
            SandboxConfig {
                mode,
                extra_write_paths: Vec::new(),
            },
        )
    }

    fn off() -> Bash {
        tool(SandboxMode::Off)
    }

    fn pid_alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks for existence.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// Wait until the command has written its pid to `rel`.
    async fn wait_pid_file(f: &Fixture, rel: &str) -> i32 {
        for _ in 0..400 {
            if f.exists(rel)
                && let Ok(pid) = f.read(rel).trim().parse()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{rel} was never written");
    }

    async fn wait_gone(pid: i32) -> bool {
        for _ in 0..50 {
            if !pid_alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    #[tokio::test]
    async fn exit_codes_streams_and_cwd() {
        let f = Fixture::new(&[("sub/x.txt", "hi")]);
        // (input, substrings the output must contain)
        let cases: Vec<(Value, Vec<&str>)> = vec![
            (
                json!({"command": "echo hello"}),
                vec!["exit code: 0", "stdout:\nhello\n"],
            ),
            (
                json!({"command": "echo oops >&2; exit 3"}),
                vec!["exit code: 3", "stderr:\noops\n"],
            ),
            (
                json!({"command": "echo out; echo err >&2"}),
                vec!["stdout:\nout\n", "stderr:\nerr\n"],
            ),
            (
                json!({"command": "true"}),
                vec!["exit code: 0", "(no output)"],
            ),
            (json!({"command": "pwd", "cwd": "sub"}), vec!["/sub\n"]),
            (json!({"command": "ls"}), vec!["sub"]),
            (
                json!({"command": "kill -9 $$"}),
                vec!["terminated by signal 9"],
            ),
            (
                json!({"command": "cat; echo done"}),
                vec!["stdout:\ndone\n"],
            ), // stdin is /dev/null
        ];
        for (input, wants) in cases {
            let out = f.run(&off(), input.clone()).await.unwrap();
            for w in wants {
                assert!(out.contains(w), "{input}: missing {w:?} in {out:?}");
            }
        }
        for (input, want) in [
            (json!({"command": "  "}), "empty"),
            (json!({"command": "ls", "cwd": "../.."}), "outside"),
            (
                json!({"command": "ls", "cwd": "sub/x.txt"}),
                "not a directory",
            ),
        ] {
            let e = f.run(&off(), input.clone()).await.unwrap_err().to_string();
            assert!(e.contains(want), "{input}: {e}");
        }
    }

    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        let f = Fixture::new(&[]);
        let started = Instant::now();
        // A background child and a foreground one, both in the group.
        let err = f
            .run(
                &off(),
                json!({"command": "sleep 300 & echo $! > bg.pid; echo partial; sleep 300", "timeout": 1}),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(
            err.contains("timed out after 1s") && err.contains("partial"),
            "{err}"
        );
        let pid: i32 = f.read("bg.pid").trim().parse().unwrap();
        assert!(
            wait_gone(pid).await,
            "background sleep {pid} survived the timeout"
        );
    }

    #[tokio::test]
    async fn cancellation_kills_the_group() {
        let f = Fixture::new(&[]);
        let ctx = f.ctx();
        let token: CancellationToken = ctx.cancel.clone();
        let run = tokio::spawn(async move {
            off()
                .call(
                    json!({"command": "sleep 300 & echo $! > bg.pid; sleep 300"}),
                    &ctx,
                )
                .await
        });
        let pid = wait_pid_file(&f, "bg.pid").await;
        token.cancel();
        let err = run.await.unwrap().unwrap_err().to_string();
        assert!(err.contains("cancelled"), "{err}");
        assert!(wait_gone(pid).await, "sleep {pid} survived cancel");
    }

    #[tokio::test]
    async fn dropping_the_call_kills_the_group() {
        // The agent loop drops tool futures when the run is cancelled.
        let f = Fixture::new(&[]);
        let ctx = f.ctx();
        let t = off();
        let fut = t.call(
            json!({"command": "sleep 300 & echo $! > bg.pid; sleep 300"}),
            &ctx,
        );
        // run the call until the background child has announced itself, then drop it
        let pid = tokio::select! {
            _ = fut => panic!("the command ended by itself"),
            pid = wait_pid_file(&f, "bg.pid") => pid,
        };
        assert!(wait_gone(pid).await, "sleep {pid} survived the drop");
    }

    #[tokio::test]
    async fn background_leftovers_do_not_hang_the_call() {
        let f = Fixture::new(&[]);
        let started = Instant::now();
        let out = f
            .run(&off(), json!({"command": "(sleep 300 &) ; echo done"}))
            .await
            .unwrap();
        assert!(out.contains("done"), "{out}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn output_is_capped_keeping_head_and_tail() {
        let f = Fixture::new(&[]);
        let out = f
            .run(
                &off(),
                json!({"command": "echo HEAD; head -c 300000 /dev/zero | tr '\\0' x; echo; echo TAIL"}),
            )
            .await
            .unwrap();
        assert!(out.len() < HEAD_BYTES + TAIL_BYTES + 400, "{}", out.len());
        assert!(
            out.contains("HEAD") && out.contains("TAIL"),
            "{}",
            &out[..80]
        );
        assert!(out.contains("bytes omitted"), "{}", &out[..200]);
    }

    #[test]
    fn capped_unit() {
        let mut c = Capped::default();
        c.push(b"abc");
        assert_eq!(c.render(), "abc");
        let mut c = Capped::default();
        for _ in 0..100 {
            c.push(&[b'a'; 1000]);
        }
        c.push(b"END");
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

    /// A descendant that left the process group (setsid) keeps the pipes open: the output
    /// of the command itself must still be returned, after one shared deadline.
    #[tokio::test]
    async fn output_survives_a_descendant_that_escapes_the_group() {
        if std::process::Command::new("setsid")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipping: setsid is not installed");
            return;
        }
        let f = Fixture::new(&[]);
        let started = Instant::now();
        let out = f
            .run(
                &off(),
                json!({"command": "setsid -f sh -c 'echo $$ > escaped.pid; exec sleep 4'; until [ -s escaped.pid ]; do sleep 0.02; done; echo done; echo oops >&2"}),
            )
            .await
            .unwrap();
        let took = started.elapsed();
        assert!(
            out.contains("stdout:\ndone\n") && out.contains("stderr:\noops\n"),
            "{out}"
        );
        assert!(out.contains(PIPES_STILL_OPEN_NOTE), "{out}");
        assert!(!out.contains("(no output)"), "{out}");
        // one grace period for both pipes, not one each (the upper bound leaves room
        // for a loaded machine but is well below two periods plus the sleep of 4 s)
        assert!(took >= DRAIN_GRACE, "took {took:?}");
        assert!(
            took < DRAIN_GRACE + Duration::from_millis(1800),
            "took {took:?}"
        );
        let escaped: i32 = f.read("escaped.pid").trim().parse().unwrap();
        // SAFETY: plain signal to a process the test started.
        unsafe { libc::kill(escaped, libc::SIGKILL) };
        // ...and an ordinary command has no such note and returns at once
        let started = Instant::now();
        let out = f.run(&off(), json!({"command": "echo hi"})).await.unwrap();
        assert!(!out.contains("kept output open"), "{out}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// The shell has no controlling terminal: a write to /dev/tty fails instead of reaching
    /// the screen of a full-screen UI, and a read gets an error at once.
    #[tokio::test]
    async fn the_shell_has_no_controlling_terminal() {
        let f = Fixture::new(&[]);
        let out = f
            .run(
                &off(),
                json!({"command": "echo LEAK > /dev/tty; echo write=$?; read x < /dev/tty; echo read=$?; ps -o sid= -p $$ | tr -d ' ' > sid; echo $$ > pid"}),
            )
            .await
            .unwrap();
        assert!(out.contains("write=1") && !out.contains("read=0"), "{out}");
        assert!(!out.contains("LEAK"), "{out}");
        // the shell leads its own session, so the group kill still reaches it
        assert_eq!(f.read("sid").trim(), f.read("pid").trim());
    }

    #[tokio::test]
    async fn credential_prompts_are_switched_off() {
        let f = Fixture::new(&[]);
        let out = f
            .run(
                &off(),
                json!({"command": "echo prompt=$GIT_TERMINAL_PROMPT askpass=[$SSH_ASKPASS$GIT_ASKPASS]"}),
            )
            .await
            .unwrap();
        assert!(out.contains("prompt=0 askpass=[]"), "{out}");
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

    #[test]
    fn a_failed_landlock_restriction_is_named() {
        let e = std::io::Error::from_raw_os_error(RESTRICT_FAILED_ERRNO);
        let msg = spawn_failure(&e, true).to_string();
        assert!(
            msg.contains("Landlock restriction failed") && msg.contains("sandbox = \"off\""),
            "{msg}"
        );
        // without the sandbox the same errno is just a spawn error
        let msg = spawn_failure(&e, false).to_string();
        assert!(!msg.contains("Landlock"), "{msg}");
        let other = std::io::Error::from_raw_os_error(libc::EACCES);
        assert!(!spawn_failure(&other, true).to_string().contains("Landlock"));
        // a ruleset that is already gone is a no-op, not an error
        assert!(apply_in_child(&mut None).is_ok());
    }

    /// Landlock cannot subtract a subdirectory, so the shell can change `.git`; this pins
    /// the behaviour the README and tool description state.
    #[tokio::test]
    async fn sandboxed_shell_can_write_dot_git_and_the_docs_say_so() {
        if !supported() {
            eprintln!("skipping: Landlock is not supported here");
            return;
        }
        let f = Fixture::new(&[(".git/HEAD", "ref: refs/heads/main\n")]);
        let out = f
            .run(
                &tool(SandboxMode::Landlock),
                json!({"command": "mkdir -p .git/hooks && echo hook > .git/hooks/pre-commit"}),
            )
            .await
            .unwrap();
        assert!(out.contains("exit code: 0"), "{out}");
        assert!(f.exists(".git/hooks/pre-commit"));
        assert!(off().description().contains(".git"));
    }

    /// A full-screen UI must not have a stray line written to stderr in the middle of
    /// its screen: the warning goes to the sink the environment was given.
    #[tokio::test]
    async fn git_warnings_go_to_the_notice_sink() {
        let f = Fixture::new(&[(".git/HEAD", "ref: refs/heads/main\n")]);
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = seen.clone();
        let env = ToolEnv::with_notices(
            Arc::new(crate::env::NoRecorder),
            Some(Arc::new(move |t: &str| {
                sink.lock().unwrap().push(t.to_string())
            })),
        );
        let bash = Bash::new(
            env,
            SandboxConfig {
                mode: SandboxMode::Off,
                extra_write_paths: Vec::new(),
            },
        );
        let out = f
            .run(
                &bash,
                json!({"command": "mkdir -p .git/hooks && echo hook > .git/hooks/pre-commit"}),
            )
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(
            seen[0].contains("created .git/hooks/pre-commit"),
            "{seen:?}"
        );
        assert!(out.contains(seen[0].as_str()), "{out}");
    }

    #[tokio::test]
    async fn landlock_blocks_writes_outside_the_workspace() {
        if !supported() {
            eprintln!("skipping: Landlock is not supported here");
            return;
        }
        let f = Fixture::new(&[]);
        // /var/tmp is not writable under the sandbox (the workspace lives in /tmp).
        let Ok(outside) = tempfile::tempdir_in("/var/tmp") else {
            eprintln!("skipping: cannot create a directory in /var/tmp");
            return;
        };
        let target = outside.path().join("escape.txt");
        let cmd = format!("echo pwned > {}; echo $?", target.display());
        let out = f
            .run(&tool(SandboxMode::Landlock), json!({"command": cmd}))
            .await
            .unwrap();
        assert!(
            !target.exists(),
            "write outside the workspace succeeded: {out}"
        );
        assert!(out.contains("Permission denied"), "{out}");
        assert!(!out.contains("WITHOUT"), "{out}");
        // inside the workspace, /tmp and /dev still work, and reads are unrestricted
        let tmpfile = format!("/tmp/cfm-landlock-test-{}", std::process::id());
        let cmd = format!(
            "echo a > ok.txt && echo b > {tmpfile} && echo c > /dev/null && cat /etc/hostname > /dev/null; rm -f {tmpfile}; echo fine"
        );
        let out = f
            .run(&tool(SandboxMode::Landlock), json!({"command": cmd}))
            .await
            .unwrap();
        assert!(out.contains("fine") && !out.contains("denied"), "{out}");
        assert_eq!(f.read("ok.txt"), "a\n");
        // with the sandbox off the same escape works
        let out = f
            .run(
                &off(),
                json!({"command": format!("echo ok > {}", target.display())}),
            )
            .await
            .unwrap();
        assert!(
            out.contains("exit code: 0") && Path::new(&target).exists(),
            "{out}"
        );
    }

    #[tokio::test]
    async fn unsupported_landlock_is_reported_not_fatal() {
        // Exercise the note path directly: an Unavailable sandbox still runs the command.
        let f = Fixture::new(&[]);
        let (mut child, note) = spawn(
            "sh",
            "echo ran",
            &f.root(),
            Prepared::Unavailable("Landlock is not available on this system (test)".into()),
        )
        .unwrap();
        assert!(note.unwrap().contains("WITHOUT write restrictions"));
        let st = child.wait().await.unwrap();
        assert!(st.success());
    }
}
