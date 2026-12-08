//! `bash`: run a shell command. The only built-in tool that spawns a process.

use crate::env::ToolEnv;
use crate::path::resolve_in_workspace;
use crate::sandbox::{Prepared, SandboxConfig, apply_in_child, prepare};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MAX_TIMEOUT_SECS: u64 = 600;
/// Bytes kept from the start and from the end of each stream.
pub const HEAD_BYTES: usize = 16 * 1024;
pub const TAIL_BYTES: usize = 16 * 1024;
/// How long to wait for the pipes to close after the process group has been killed.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
const SHELLS: &[&str] = &["bash", "sh"];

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
        let kept_tail = &self.tail[self.tail.len().saturating_sub(TAIL_BYTES)..];
        let omitted = self.total - (self.head.len() + kept_tail.len()) as u64;
        let mut s = String::from_utf8_lossy(&self.head).into_owned();
        if omitted > 0 {
            s.push_str(&format!("\n[... {omitted} bytes omitted ...]\n"));
        }
        s.push_str(&String::from_utf8_lossy(kept_tail));
        s
    }
}

async fn drain(mut r: impl AsyncRead + Unpin) -> Capped {
    let mut cap = Capped::default();
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => return cap,
            Ok(n) => cap.push(&buf[..n]),
        }
    }
}

/// SIGKILL the whole process group of a child we started with `process_group(0)`.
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
        .process_group(0)
        .kill_on_drop(true);
    let note = match sandbox {
        Prepared::Off => None,
        Prepared::Unavailable(why) => Some(format!(
            "[sandbox: {why}; this command ran WITHOUT write restrictions]"
        )),
        Prepared::Enforced(ruleset) => {
            let mut slot = Some(ruleset);
            // SAFETY: the closure only calls `apply_in_child`, which is limited to
            // async-signal-safe syscalls and never allocates (see its docs).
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
         grep, glob, read_file and edit. stdin is empty, default timeout 120s (max 600s); on timeout the whole \
         process tree is killed. Long output keeps its start and end. Writes are restricted to the workspace and \
         /tmp where the OS supports it. File changes made by the shell cannot be undone."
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

        let mut spawned = None;
        let mut last_err = None;
        for shell in SHELLS {
            match spawn(shell, &command, &dir, prepare(&self.sandbox, &root)) {
                Ok(s) => {
                    spawned = Some(s);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => last_err = Some(e),
                Err(e) => {
                    return Err(ToolError::Failed(format!("cannot start the shell: {e}")));
                }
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
        let out_task = tokio::spawn(drain(stdout));
        let err_task = tokio::spawn(drain(stderr));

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
        let out = tokio::time::timeout(DRAIN_GRACE, out_task)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        let err = tokio::time::timeout(DRAIN_GRACE, err_task)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();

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
        // wait until the child has started
        for _ in 0..100 {
            if f.exists("bg.pid") && !f.read("bg.pid").trim().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let pid: i32 = f.read("bg.pid").trim().parse().unwrap();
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
        let _ = tokio::time::timeout(Duration::from_millis(700), fut).await;
        let pid: i32 = f.read("bg.pid").trim().parse().unwrap();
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
