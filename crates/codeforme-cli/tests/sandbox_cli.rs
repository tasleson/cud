//! The shell sandbox through the real binary: `codeforme run` with a scripted model that
//! calls `bash`, the helper started from the same executable, real namespaces.
//!
//! Tests skip (printing why) where unprivileged user namespaces are unavailable.

use codeforme_sandbox::Spec;
use codeforme_sandbox::launch::{Helper, launch, probe};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_codeforme");

fn namespaces_available() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| match probe(&Helper::open(Path::new(BIN)).unwrap()) {
        Ok(()) => true,
        Err(why) => {
            eprintln!("SKIP: the namespace sandbox is unavailable here: {why}");
            false
        }
    })
}

macro_rules! require_namespaces {
    () => {
        if !namespaces_available() {
            return;
        }
    };
}

/// A throwaway home (below the target directory, not `/tmp`, which the sandbox replaces)
/// with a workspace in it.
struct Rig {
    /// Removes the directory when dropped.
    _dir: tempfile::TempDir,
    home: PathBuf,
    ws: PathBuf,
}

impl Rig {
    fn new(config: &str) -> Rig {
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("cfm-cli-")
            .tempdir_in(base)
            .unwrap();
        let home = dir.path().canonicalize().unwrap();
        let ws = home.join("ws");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::write(ws.join(".git/config"), "[core]\n").unwrap();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".ssh/id_rsa"), "SECRET").unwrap();
        let cfg = home.join("config/codeforme");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("config.toml"), config).unwrap();
        // they must exist to be made writable for a run inside a sandbox
        std::fs::create_dir_all(home.join("data")).unwrap();
        std::fs::create_dir_all(home.join("state")).unwrap();
        std::fs::create_dir_all(home.join("run")).unwrap();
        Rig {
            _dir: dir,
            home,
            ws,
        }
    }

    fn script(&self, commands: &[(&str, Option<u64>)]) -> PathBuf {
        let mut turns = Vec::new();
        for (i, (command, timeout)) in commands.iter().enumerate() {
            let mut input = serde_json::json!({ "command": command });
            if let Some(t) = timeout {
                input["timeout"] = (*t).into();
            }
            turns.push(serde_json::json!({
                "tools": [[format!("t{i}"), "bash", input.to_string()]]
            }));
        }
        turns.push(serde_json::json!({ "text": "finished" }));
        let path = self.home.join("script.json");
        std::fs::write(&path, serde_json::to_string(&turns).unwrap()).unwrap();
        path
    }

    fn args(&self, commands: &[(&str, Option<u64>)], extra: &[&str]) -> Vec<OsString> {
        let mut args: Vec<OsString> = ["run", "-p", "go", "--yes"].map(OsString::from).to_vec();
        args.extend(extra.iter().map(OsString::from));
        args.push("--mock-script".into());
        args.push(self.script(commands).into());
        args
    }

    fn env(&self, cmd: &mut Command) {
        for (var, sub) in [
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CONFIG_HOME", "config"),
        ] {
            cmd.env(var, self.home.join(sub));
        }
        cmd.env("HOME", &self.home);
        // the session bus, agents and the like live here on a real system
        cmd.env("XDG_RUNTIME_DIR", self.home.join("run"));
        // credentials of the user's session, which the shell must not see
        cmd.env("SSH_AUTH_SOCK", self.home.join("run/agent"))
            .env("GH_TOKEN", "ghp_secret")
            .env("AWS_ACCESS_KEY_ID", "AKIASECRET")
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1/bus")
            .env("CFM_E2E_KEEP", "kept");
    }

    fn run(&self, commands: &[(&str, Option<u64>)], extra: &[&str]) -> (Output, Duration) {
        let start = Instant::now();
        let mut cmd = Command::new(BIN);
        cmd.args(self.args(commands, extra)).current_dir(&self.ws);
        self.env(&mut cmd);
        let out = cmd.output().expect("run codeforme");
        (out, start.elapsed())
    }

    /// The tool results of the session, with the JSON escapes of newlines undone.
    fn tool_results(&self) -> String {
        let sessions = self.home.join("data/codeforme/sessions");
        let id = std::fs::read_dir(sessions)
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        std::fs::read_to_string(id.path().join("conversation.jsonl"))
            .unwrap()
            .replace("\\n", "\n")
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn host_has_process_with(marker: &str) -> bool {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| {
            let cmd = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
            let stat = std::fs::read_to_string(e.path().join("stat")).unwrap_or_default();
            let zombie = stat.rsplit(") ").next().is_some_and(|s| s.starts_with('Z'));
            !zombie && String::from_utf8_lossy(&cmd).contains(marker)
        })
}

#[test]
fn a_command_runs_in_the_namespace_sandbox_and_is_confined() {
    require_namespaces!();
    let rig = Rig::new("");
    let home = rig.home.display();
    let script = format!(
        "echo made > new.txt && echo ws-ok; \
         echo x > {home}/outside 2>/dev/null || echo home-ro; \
         echo x >> .git/config 2>/dev/null || echo git-ro; \
         mkdir target && echo target-ok; \
         ls -A {home}/.ssh | wc -l; \
         echo t > /tmp/cfm-cli-private && echo tmp-ok"
    );
    let (out, _) = rig.run(&[(&script, None)], &["--verbose"]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("sandbox: namespace ("), "{stderr}");
    let results = rig.tool_results();
    assert!(
        results.contains("exit code: 0\nstdout:\nws-ok\nhome-ro\ngit-ro\ntarget-ok\n0\ntmp-ok\n"),
        "{results}\n{stderr}"
    );
    assert!(
        !results.contains("[sandbox:"),
        "no notes expected: {results}"
    );
    assert!(stdout.contains("finished"));
    assert!(rig.ws.join("new.txt").exists());
    assert!(!rig.home.join("outside").exists());
    assert!(!Path::new("/tmp/cfm-cli-private").exists());
}

#[test]
fn a_timeout_kills_everything_including_session_escapers() {
    require_namespaces!();
    let rig = Rig::new("");
    let (out, took) = rig.run(
        &[(
            "setsid sleep 98811 & sleep 98812 & (setsid sleep 98813 &); sleep 100",
            Some(2),
        )],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let results = rig.tool_results();
    assert!(results.contains("timed out after 2s"), "{results}");
    assert!(!results.contains("kept output open"), "{results}");
    assert!(took < Duration::from_secs(20), "took {took:?}");
    for n in ["98811", "98812", "98813"] {
        assert!(
            !host_has_process_with(&format!("sleep\0{n}")),
            "sleep {n} survived"
        );
    }
}

#[test]
fn a_session_escaper_is_dead_when_the_command_returns_and_nothing_lingers() {
    require_namespaces!();
    let rig = Rig::new("");
    let (out, took) = rig.run(&[("setsid sleep 98821 & echo started", Some(30))], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let results = rig.tool_results();
    assert!(
        results.contains("exit code: 0\nstdout:\nstarted\n"),
        "{results}"
    );
    // the fallback for a lingering pipe (2 s plus its note) must not be needed any more
    assert!(!results.contains("kept output open"), "{results}");
    assert!(took < Duration::from_secs(15), "took {took:?}");
    assert!(
        !host_has_process_with("sleep\098821"),
        "the escaper survived"
    );
}

fn listener() -> (std::net::TcpListener, u16) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

#[test]
fn sandbox_network_false_cuts_the_host_loopback_and_true_keeps_it() {
    require_namespaces!();
    let (_l, port) = listener();
    let probe = format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo connected || echo unreachable");
    for (config, want) in [
        ("", "connected"),
        ("sandbox_network = true", "connected"),
        ("sandbox_network = false", "unreachable"),
    ] {
        let rig = Rig::new(config);
        let (out, _) = rig.run(&[(&probe, None)], &[]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        let results = rig.tool_results();
        assert!(
            results.contains(&format!("stdout:\n{want}\n")),
            "{config}: {results}"
        );
    }
}

#[test]
fn configured_hidden_paths_are_hidden_too() {
    require_namespaces!();
    let rig = Rig::new("sandbox_hide_paths = [\"~/my-secrets\"]");
    std::fs::create_dir_all(rig.home.join("my-secrets")).unwrap();
    std::fs::write(rig.home.join("my-secrets/token"), "T").unwrap();
    let h = rig.home.display();
    let (out, _) = rig.run(
        &[(
            &format!(
                "ls -A {h}/my-secrets | wc -l; cat {h}/.ssh/id_rsa 2>/dev/null || echo no-key"
            ),
            None,
        )],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let results = rig.tool_results();
    assert!(results.contains("stdout:\n0\nno-key\n"), "{results}");
}

#[test]
fn a_write_to_dot_git_fails_with_a_hint_unless_the_config_makes_it_writable() {
    require_namespaces!();
    const HINT: &str = "[sandbox: .git is read-only in the sandbox; ask the user to run this git command, or set sandbox_git_writable = true]";
    for (config, writable) in [("", false), ("sandbox_git_writable = true", true)] {
        let rig = Rig::new(config);
        let (out, _) = rig.run(&[("echo x > .git/new", None)], &[]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        let results = rig.tool_results();
        assert_eq!(results.contains(HINT), !writable, "{config}: {results}");
        assert_eq!(
            results.contains("Read-only file system"),
            !writable,
            "{config}: {results}"
        );
        assert_eq!(rig.ws.join(".git/new").exists(), writable, "{config}");
    }
}

#[test]
fn session_credentials_leave_the_environment_unless_kept() {
    require_namespaces!();
    let probe = "echo \"gh=${GH_TOKEN-gone} aws=${AWS_ACCESS_KEY_ID-gone} ssh=${SSH_AUTH_SOCK-gone} \
                 dbus=${DBUS_SESSION_BUS_ADDRESS-gone} xdg=${XDG_RUNTIME_DIR-gone} \
                 other=${CFM_E2E_KEEP-gone} home=${HOME:+set}\"";
    for (config, want) in [
        (
            "",
            "gh=gone aws=gone ssh=gone dbus=gone xdg=gone other=kept home=set",
        ),
        (
            "sandbox_keep_env = [\"GH_TOKEN\", \"XDG_RUNTIME_DIR\"]",
            "gh=ghp_secret aws=gone ssh=gone dbus=gone xdg=SET other=kept home=set",
        ),
        // the sandbox is off: nothing is touched
        (
            "sandbox = \"off\"",
            "gh=ghp_secret aws=AKIASECRET ssh=SET dbus=unix:path=/run/user/1/bus xdg=SET other=kept home=set",
        ),
    ] {
        let rig = Rig::new(config);
        let (out, _) = rig.run(&[(probe, None)], &[]);
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        let want = want
            .replace(
                "xdg=SET",
                &format!("xdg={}", rig.home.join("run").display()),
            )
            .replace(
                "ssh=SET",
                &format!("ssh={}", rig.home.join("run/agent").display()),
            );
        let results = rig.tool_results();
        assert!(
            results.contains(&format!("stdout:\n{want}\n")),
            "{config}: {results}"
        );
    }
}

#[test]
fn the_runtime_directory_is_hidden_and_an_exposed_socket_inside_it_is_not() {
    require_namespaces!();
    if !std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("python3").exists()))
    {
        eprintln!("SKIP: python3 is not installed");
        return;
    }
    let rig = Rig::new("");
    let run = rig.home.join("run");
    std::fs::write(
        rig.home.join("config/codeforme/config.toml"),
        format!(
            "sandbox_expose_paths = [\"{}\"]",
            run.join("agent.sock").display()
        ),
    )
    .unwrap();
    let _bus = std::os::unix::net::UnixListener::bind(run.join("bus")).unwrap();
    let _agent = std::os::unix::net::UnixListener::bind(run.join("agent.sock")).unwrap();
    let connect = |name: &str| {
        format!(
            "python3 -c 'import socket,sys; socket.socket(socket.AF_UNIX).connect(sys.argv[1])' {} 2>/dev/null && echo {name}-connected || echo {name}-refused",
            run.join(name).display()
        )
    };
    let script = format!(
        "{}; {}; ls -A {}",
        connect("bus"),
        connect("agent.sock"),
        run.display()
    );
    let (out, _) = rig.run(&[(&script, None)], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let results = rig.tool_results();
    assert!(
        results.contains("stdout:\nbus-refused\nagent.sock-connected\nagent.sock\n"),
        "{results}"
    );
}

#[test]
fn systemd_runtime_is_hidden_but_the_resolver_the_journal_and_the_boot_marker_stay() {
    require_namespaces!();
    let kept: Vec<&str> = ["journal", "resolve", "system"]
        .into_iter()
        .filter(|n| Path::new("/run/systemd").join(n).exists())
        .collect();
    let resolver_works = std::fs::read_to_string("/etc/resolv.conf")
        .is_ok_and(|t| t.lines().any(|l| l.starts_with("nameserver")));
    if kept.is_empty() || !Path::new("/run/systemd/private").exists() || !resolver_works {
        eprintln!("SKIP: this host has no systemd runtime directory with a resolver");
        return;
    }
    let rig = Rig::new("");
    let script = "echo \"listing: $(ls -A /run/systemd | tr '\\n' ' ')\"; \
                  grep -q '^nameserver' /etc/resolv.conf && echo resolver-readable; \
                  test -e /run/systemd/private && echo private-visible || echo private-hidden";
    let (out, _) = rig.run(&[(script, None)], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let results = rig.tool_results();
    let want = format!(
        "listing: {} \nresolver-readable\nprivate-hidden\n",
        kept.join(" ")
    );
    assert!(results.contains(&want), "want {want:?} in {results}");
}

/// Run `codeforme` itself inside the sandbox with Landlock on: there a nested user namespace
/// cannot get its id maps written, so the namespace backend is unavailable to the inner
/// process, which is exactly a machine without the feature.
fn run_inside_sandbox(rig: &Rig, commands: &[(&str, Option<u64>)]) -> Output {
    let args = rig.args(commands, &[]);
    let mut spec = Spec::new(OsStr::new(BIN), &args, &rig.ws, &rig.ws);
    spec.write_paths = vec![
        rig.home.join("data").as_path().into(),
        rig.home.join("state").as_path().into(),
    ];
    let l = launch(&Helper::open(Path::new(BIN)).unwrap(), &spec).unwrap();
    let (mut command, request) = (l.command, l.request);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    rig.env(&mut command);
    let mut child = command.spawn().unwrap();
    drop(command);
    child.stdin.take().unwrap().write_all(&request).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn without_namespaces_auto_falls_back_to_landlock_with_a_visible_note() {
    require_namespaces!();
    if !codeforme_tools::landlock_supported() {
        eprintln!("SKIP: Landlock is not available here");
        return;
    }
    let rig = Rig::new("");
    let out = run_inside_sandbox(&rig, &[("echo hi", None)]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("warning: sandbox: namespaces are unavailable"),
        "{stderr}"
    );
    assert!(stderr.contains("using Landlock"), "{stderr}");
    let results = rig.tool_results();
    assert!(
        results.contains("[sandbox: namespaces are unavailable ("),
        "{results}"
    );
    assert!(results.contains("stdout:\nhi\n"), "{results}\n{stdout}");
}

#[test]
fn the_namespace_mode_refuses_to_run_commands_where_it_cannot_work() {
    require_namespaces!();
    if !codeforme_tools::landlock_supported() {
        eprintln!("SKIP: Landlock is not available here");
        return;
    }
    let rig = Rig::new("sandbox = \"namespace\"");
    let out = run_inside_sandbox(&rig, &[("touch ran", None)]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let results = rig.tool_results();
    assert!(
        results.contains("the namespace sandbox is not available")
            && results.contains("sandbox = \\\"landlock\\\""),
        "{results}"
    );
    assert!(!rig.ws.join("ran").exists(), "the command ran anyway");
}

#[test]
fn the_landlock_and_off_modes_still_work() {
    for mode in ["landlock", "off"] {
        let rig = Rig::new(&format!("sandbox = \"{mode}\""));
        let (out, _) = rig.run(&[("echo hi > f && cat f", None)], &["--verbose"]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        let shown = if mode == "off" {
            "sandbox: off"
        } else {
            "sandbox: landlock"
        };
        assert!(stderr.contains(shown), "{stderr}");
        // neither mode is a fallback, so no note is added to the output
        assert!(!rig.tool_results().contains("[sandbox:"), "{mode}");
    }
}
