//! `bash`: run a shell command. The only built-in tool that spawns a process.

use crate::env::ToolEnv;
use crate::gitwatch::{GitSnapshot, warnings};
use crate::path::resolve_in_workspace;
use crate::process::{
    Ended, Limits, PIPES_STILL_OPEN_NOTE, RunError, Spec, run as run_process, spawn_failure,
};
use crate::sandbox::SandboxConfig;
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use std::ffi::{OsStr, OsString};
use std::os::unix::process::ExitStatusExt;
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const MAX_TIMEOUT_SECS: u64 = 600;
const SHELLS: &[&str] = &["bash", "sh"];
const SHELL_WHAT: &str = "the shell";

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

/// What a failure of a git command that wanted to write to the read-only `.git` looks like.
const READ_ONLY_ERROR: &str = "Read-only file system";
const GIT_READ_ONLY_HINT: &str = "[sandbox: .git is read-only in the sandbox; ask the user to run this git command, or set sandbox_git_writable = true]";

/// The directory the namespace sandbox keeps read-only.
const DOT_GIT: &str = ".git";
/// What may follow `.git` in a path as an error message prints it: more path, or the end of
/// a quotation or of the path itself. `.gitignore`, `.github` and `.gitconfig` continue with
/// a letter and do not match.
const AFTER_DOT_GIT: &[char] = &['/', '\'', '"', '`', ':'];

/// Whether `line` names a `.git` directory (or something in it) as a path.
fn mentions_dot_git(line: &str) -> bool {
    line.match_indices(DOT_GIT).any(|(at, _)| {
        let before = line[..at].chars().next_back();
        let after = line[at + DOT_GIT.len()..].chars().next();
        // `foo.git/` is a bare repository, not a `.git` directory
        before.is_none_or(|c| !(c.is_alphanumeric() || matches!(c, '_' | '-' | '.')))
            && after.is_none_or(|c| AFTER_DOT_GIT.contains(&c))
    })
}

/// Whether a command that failed in the namespace sandbox most likely failed because `.git`
/// is read-only there: a line of the output says the file system is read-only and names a
/// `.git` path. A line that names no path at all (git's "unable to create temporary file:
/// Read-only file system") counts when the command is a git one; one that names another
/// path does not, whatever the command.
fn git_was_read_only(command: &str, code: Option<i32>, output: &str) -> bool {
    if code == Some(0) {
        return false;
    }
    let git_command = || command.split_whitespace().any(|w| w == "git");
    output
        .lines()
        .filter(|l| l.contains(READ_ONLY_ERROR))
        .any(|l| mentions_dot_git(l) || (!l.contains('/') && git_command()))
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
         workspace, /tmp and a few other places where the OS supports it. In the namespace sandbox the workspace's .git is \
         read-only (git commit, checkout, add and the like fail with \"Read-only file system\": tell the user, who can run them); \
         with Landlock alone it is writable and changes there are reported in the output. While a sandbox is active, provider and cloud credentials are \
         removed from the environment. Other file changes made by the shell cannot be undone."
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

        let mut finished = None;
        let mut last_err = None;
        for shell in SHELLS {
            let args = [OsString::from("-c"), OsString::from(&command)];
            let spec = Spec {
                program: OsStr::new(shell),
                args: &args,
                cwd: &dir,
                env: &[],
                env_remove: &[],
                scrub_secrets: true,
                timeout,
                stdout: Limits::default(),
                stderr: Limits::default(),
            };
            match run_process(&spec, &self.sandbox, &root, &ctx.cancel).await {
                Ok(f) => {
                    finished = Some(f);
                    break;
                }
                Err(RunError::Spawn { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    last_err = Some(source);
                }
                Err(RunError::Spawn { source, sandboxed }) => {
                    return Err(spawn_failure(SHELL_WHAT, &source, sandboxed));
                }
                Err(RunError::Setup(msg)) => return Err(ToolError::Failed(msg)),
                Err(RunError::Wait(e)) => {
                    return Err(ToolError::Failed(format!(
                        "waiting for the command failed: {e}"
                    )));
                }
            }
        }
        let Some(finished) = finished else {
            return Err(ToolError::Failed(format!(
                "no shell found ({})",
                last_err.map_or_else(String::new, |e| e.to_string())
            )));
        };
        let crate::process::Finished {
            ended,
            stdout: out,
            stderr: err,
            pipes_open,
            sandbox_note,
            namespace,
        } = finished;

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
        if namespace
            && !self.sandbox.tuning.git_writable
            && let Ended::Exited(st) = &ended
            && git_was_read_only(&command, st.code(), &text)
        {
            text.push_str(GIT_READ_ONLY_HINT);
            text.push('\n');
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
    use crate::process::{DRAIN_GRACE, HEAD_BYTES, TAIL_BYTES};
    use crate::sandbox::{RESTRICT_FAILED_ERRNO, SandboxMode, apply_in_child, supported};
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
                scrub_env: Vec::new(),
                ..SandboxConfig::default()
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
    fn a_failed_landlock_restriction_is_named() {
        let e = std::io::Error::from_raw_os_error(RESTRICT_FAILED_ERRNO);
        let msg = spawn_failure("the shell", &e, true).to_string();
        assert!(
            msg.contains("Landlock restriction failed") && msg.contains("sandbox = \"off\""),
            "{msg}"
        );
        // without the sandbox the same errno is just a spawn error
        let msg = spawn_failure("the shell", &e, false).to_string();
        assert!(!msg.contains("Landlock"), "{msg}");
        let other = std::io::Error::from_raw_os_error(libc::EACCES);
        assert!(
            !spawn_failure("the shell", &other, true)
                .to_string()
                .contains("Landlock")
        );
        // a ruleset that is already gone is a no-op, not an error
        assert!(apply_in_child(&mut None).is_ok());
    }

    /// Landlock cannot subtract a subdirectory, so the shell can change `.git`; this pins
    /// the behaviour the README and tool description state.
    #[tokio::test]
    async fn a_fallback_from_namespaces_is_visible_in_the_tool_output() {
        if !supported() {
            return;
        }
        let f = Fixture::new(&[]);
        let tool = Bash::new(ToolEnv::detached(), SandboxConfig::default());
        let out = f.run(&tool, json!({"command": "echo hi"})).await.unwrap();
        assert!(
            out.starts_with("[sandbox: namespaces are unavailable (")
                && out.contains("using Landlock")
                && out.contains("stdout:\nhi"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn the_namespace_mode_refuses_to_run_without_a_backend() {
        let f = Fixture::new(&[]);
        let tool = Bash::new(
            ToolEnv::detached(),
            SandboxConfig {
                mode: SandboxMode::Namespace,
                ..SandboxConfig::default()
            },
        );
        let err = f
            .run(&tool, json!({"command": "touch ran"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("namespace sandbox is not available")
                && err.contains("sandbox = \"landlock\""),
            "{err}"
        );
        assert!(!f.exists("ran"));
    }

    /// Provider keys are not in the sandboxed shell's environment, the variables the user
    /// keeps are, and a shell that runs unsandboxed keeps everything.
    #[tokio::test]
    async fn secrets_leave_the_sandboxed_shells_environment_but_not_an_unsandboxed_ones() {
        if !supported() {
            eprintln!("skipping: Landlock is not supported here");
            return;
        }
        const SECRET: &str = "CFM_BASH_TEST_PROVIDER_KEY";
        const KEPT: &str = "CFM_BASH_TEST_KEPT_KEY";
        // SAFETY: names unique to this test; no other test reads or writes them.
        unsafe {
            std::env::set_var(SECRET, "s3cret");
            std::env::set_var(KEPT, "kept");
        }
        let with = |mode, keep: &[&str]| {
            Bash::new(
                ToolEnv::detached(),
                SandboxConfig {
                    mode,
                    scrub_env: vec![SECRET.into(), KEPT.into()],
                    tuning: crate::sandbox::SandboxTuning {
                        keep_env: keep.iter().map(|s| s.to_string()).collect(),
                        ..Default::default()
                    },
                    ..SandboxConfig::default()
                },
            )
        };
        let f = Fixture::new(&[]);
        let cmd = json!({"command": format!("echo \"secret=${{{SECRET}-gone}} kept=${{{KEPT}-gone}} path=${{PATH:+set}}\"")});
        let out = f
            .run(&with(SandboxMode::Landlock, &[KEPT]), cmd.clone())
            .await
            .unwrap();
        assert!(out.contains("secret=gone kept=kept path=set"), "{out}");
        let out = f
            .run(&with(SandboxMode::Landlock, &[]), cmd.clone())
            .await
            .unwrap();
        assert!(out.contains("secret=gone kept=gone path=set"), "{out}");
        let out = f.run(&with(SandboxMode::Off, &[]), cmd).await.unwrap();
        assert!(out.contains("secret=s3cret kept=kept"), "{out}");
    }

    #[test]
    fn a_read_only_dot_git_is_recognized_in_a_failed_command() {
        let git_err = "fatal: Unable to create '/w/.git/index.lock': Read-only file system";
        let other_err = "touch: cannot touch '/usr/x': Read-only file system";
        for (command, code, output, want) in [
            ("git commit -m x", Some(128), git_err, true),
            // the output names .git although the command is a script
            ("./release.sh", Some(1), git_err, true),
            ("git commit", None, git_err, true),
            ("git commit -m x", Some(0), git_err, false),
            ("git log", Some(128), "fatal: not a git repository", false),
            // the path is not .git, whatever the command
            ("touch /usr/x", Some(1), other_err, false),
            ("git status && touch /usr/x", Some(1), other_err, false),
            // a read-only message without a path, from a git command
            (
                "git commit",
                Some(128),
                "error: unable to create temporary file: Read-only file system",
                true,
            ),
            (
                "make",
                Some(2),
                "error: unable to create temporary file: Read-only file system",
                false,
            ),
            // each form of the path
            (
                "x",
                Some(1),
                "mkdir: cannot create directory '.git': Read-only file system",
                true,
            ),
            (
                "x",
                Some(1),
                "cannot create \"/w/.git\": Read-only file system",
                true,
            ),
            ("x", Some(1), "touch: /w/.git: Read-only file system", true),
            (
                "x",
                Some(1),
                "can't write /w/.git/HEAD: Read-only file system",
                true,
            ),
            // names that merely start with .git, or end in it
            (
                "x",
                Some(1),
                "touch: cannot touch '/w/.gitignore': Read-only file system",
                false,
            ),
            (
                "x",
                Some(1),
                "touch: cannot touch '/w/.github/ci.yml': Read-only file system",
                false,
            ),
            (
                "x",
                Some(1),
                "cannot create '/w/.gitconfig': Read-only file system",
                false,
            ),
            (
                "x",
                Some(1),
                "cannot create '/w/repo.git/x': Read-only file system",
                false,
            ),
            // .git mentioned on another line than the read-only error
            (
                "x",
                Some(1),
                "see .git/config\ntouch: cannot touch '/usr/x': Read-only file system",
                false,
            ),
        ] {
            assert_eq!(
                git_was_read_only(command, code, output),
                want,
                "{command} {code:?} {output}"
            );
        }
    }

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
                scrub_env: Vec::new(),
                ..SandboxConfig::default()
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
}
