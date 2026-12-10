//! The shell sandbox through the real binary: `codeforme run` with a scripted model that
//! calls `bash`, the helper started from the same executable, real namespaces.
//!
//! Tests skip (printing why) where unprivileged user namespaces are unavailable.

use codeforme_sandbox::Spec;
use codeforme_sandbox::launch::{Helper, launch, probe};
use std::collections::HashMap;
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
        !host_has_process_with("sleep\x0098821"),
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
    run_inside_sandbox_with(rig, commands, &[])
}

fn run_inside_sandbox_with(rig: &Rig, commands: &[(&str, Option<u64>)], extra: &[&str]) -> Output {
    let args = rig.args(commands, extra);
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
    // the agent itself is left alone here: its own refusal has a test of its own
    let rig = Rig::new("sandbox = \"namespace\"\nsandbox_agent = false");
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

// ---- the agent process itself ----

impl Rig {
    /// `codeforme agent-probe ARGS` as the agent would run it: the same environment and
    /// directory as `run`.
    fn probe_command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.arg("agent-probe")
            .args(args)
            .current_dir(&self.ws)
            .stdin(Stdio::null());
        self.env(&mut cmd);
        cmd
    }

    fn probe(&self, args: &[&str]) -> Probe {
        let out = self.probe_command(args).output().expect("run codeforme");
        assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
        Probe(
            text(&out.stdout)
                .lines()
                .filter_map(|l| l.split_once(": "))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }
}

/// What the probe said, by label (`uid_map`, `write /path`, ...).
struct Probe(HashMap<String, String>);

impl Probe {
    fn get(&self, key: &str) -> &str {
        self.0
            .get(key)
            .unwrap_or_else(|| panic!("no {key:?} in {:?}", self.0))
    }
}

/// The user namespace map of a process that is not in a namespace of its own.
const INITIAL_UID_MAP: &str = "0 0 4294967295";

fn own_ns(kind: &str) -> String {
    std::fs::read_link(format!("/proc/self/ns/{kind}"))
        .unwrap()
        .display()
        .to_string()
}

#[test]
fn the_agent_runs_in_namespaces_of_its_own_and_is_held_to_the_same_view_as_its_commands() {
    require_namespaces!();
    let rig = Rig::new("");
    let h = rig.home.display().to_string();
    let outside = format!("{h}/outside");
    let inside = rig.ws.join("made").display().to_string();
    let git = rig.ws.join(".git/made").display().to_string();
    let config = rig.home.join("config/codeforme/made").display().to_string();
    let data = rig.home.join("data/codeforme/made").display().to_string();
    let ssh = format!("{h}/.ssh");
    let tmp = "/tmp/cfm-agent-private";
    let p = rig.probe(&[
        "--list",
        &ssh,
        "--write",
        &outside,
        "--write",
        &inside,
        "--write",
        &git,
        "--write",
        &config,
        "--write",
        &data,
        "--write",
        tmp,
        "--read",
        &format!("{h}/.ssh/id_rsa"),
        "--env",
        "GH_TOKEN",
        "--env",
        "SSH_AUTH_SOCK",
    ]);
    assert_eq!(p.get("agent"), "confined (namespace)");
    assert_eq!(p.get("env"), "namespace");
    // its own user, mount and PID namespaces (the PID one has init as 1 and it as 2)
    let ids = std::fs::read_to_string("/proc/self/uid_map").unwrap();
    assert_eq!(
        ids.split_whitespace().collect::<Vec<_>>().join(" "),
        INITIAL_UID_MAP
    );
    assert_ne!(p.get("uid_map"), INITIAL_UID_MAP);
    assert_eq!(p.get("uid_map").split(' ').nth(2), Some("1"));
    for kind in ["user", "mnt", "pid"] {
        assert_ne!(p.get(&format!("ns_{kind}")), own_ns(kind), "{kind}");
    }
    assert_eq!(p.get("nspid"), "2");
    // no privileges, none to gain
    assert_eq!(p.get("capeff"), "0000000000000000");
    assert_eq!(p.get("nonewprivs"), "1");
    // what the file tools could reach if their own checks were bypassed: the secret
    // directory is empty, the host and the settings are read-only, the workspace, the
    // data directory and the private /tmp are not
    assert!(rig.home.join(".ssh/id_rsa").exists());
    assert_eq!(p.get(&format!("list {ssh}")), "0");
    assert!(p.get(&format!("read {h}/.ssh/id_rsa")).starts_with("error"));
    for denied in [&outside, &git, &config] {
        assert!(
            p.get(&format!("write {denied}"))
                .contains("Read-only file system"),
            "{denied}: {:?}",
            p.0
        );
    }
    for allowed in [inside.as_str(), data.as_str(), tmp] {
        assert_eq!(p.get(&format!("write {allowed}")), "ok", "{allowed}");
    }
    assert!(!rig.home.join("outside").exists());
    assert!(!Path::new(tmp).exists(), "/tmp is private to the agent");
    assert!(rig.ws.join("made").exists() && !rig.ws.join(".git/made").exists());
    // the agent keeps its environment: it needs the provider's key and the like
    assert_eq!(p.get("var GH_TOKEN"), "ghp_secret");
    assert_ne!(p.get("var SSH_AUTH_SOCK"), "unset");
}

#[test]
fn the_agent_is_not_confined_when_the_settings_say_so() {
    require_namespaces!();
    for (config, why) in [
        ("sandbox_agent = false", "sandbox_agent = false"),
        ("sandbox = \"landlock\"", "sandbox = \"landlock\""),
        ("sandbox = \"off\"", "sandbox = \"off\""),
        (
            "sandbox = \"namespace\"\nsandbox_agent = false",
            "sandbox_agent = false",
        ),
    ] {
        let rig = Rig::new(config);
        let outside = rig.home.join("outside").display().to_string();
        let p = rig.probe(&["--write", &outside]);
        assert!(
            p.get("agent").starts_with("not confined ("),
            "{config}: {:?}",
            p.0
        );
        assert!(p.get("agent").contains(why), "{config}: {:?}", p.0);
        assert_eq!(p.get("uid_map"), INITIAL_UID_MAP, "{config}");
        assert_eq!(p.get("env"), "", "{config}");
        assert_eq!(p.get(&format!("write {outside}")), "ok", "{config}");
        assert!(rig.home.join("outside").exists(), "{config}");
    }
}

#[test]
fn the_agent_cannot_reach_the_abstract_sockets_of_the_host() {
    require_namespaces!();
    if !codeforme_sandbox::confine::abstract_sockets_scoped() {
        eprintln!("SKIP: this kernel cannot scope abstract unix sockets (Landlock ABI 6)");
        return;
    }
    use std::os::linux::net::SocketAddrExt;
    let name = format!("cfm-agent-test-{}", std::process::id());
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(&name).unwrap();
    let _server = std::os::unix::net::UnixListener::bind_addr(&addr).unwrap();
    for (config, reachable) in [("", false), ("sandbox_agent = false", true)] {
        let rig = Rig::new(config);
        let p = rig.probe(&["--abstract-socket", &name]);
        let got = p.get(&format!("abstract {name}"));
        assert_eq!(got == "connected", reachable, "{config}: {got}");
        if !reachable {
            assert!(got.contains("Operation not permitted"), "{got}");
        }
    }
}

#[test]
fn a_confined_agent_saves_its_session_and_it_can_be_resumed() {
    require_namespaces!();
    let rig = Rig::new("");
    let (out, _) = rig.run(&[("echo first > one.txt", None)], &["--verbose"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("agent: confined (namespace)"), "{stderr}");
    let sessions = rig.home.join("data/codeforme/sessions");
    let id = std::fs::read_dir(&sessions)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert!(id.path().join("conversation.jsonl").exists());
    assert!(rig.ws.join("one.txt").exists());
    // the usage ledger lives in the data directory too
    assert!(
        std::fs::read_dir(rig.home.join("data/codeforme"))
            .unwrap()
            .any(|e| e.unwrap().file_name().to_string_lossy().contains("usage")),
        "no usage ledger"
    );
    let (out, _) = rig.run(&[("echo second > two.txt", None)], &["--continue"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("resuming session"), "{stderr}");
    assert!(rig.ws.join("two.txt").exists());
    assert_eq!(std::fs::read_dir(&sessions).unwrap().count(), 1);
    // the `sessions` command (not confined) reads what the confined agent wrote
    let listed = Command::new(BIN)
        .args(["sessions"])
        .current_dir(&rig.ws)
        .envs([
            ("XDG_DATA_HOME", rig.home.join("data")),
            ("XDG_STATE_HOME", rig.home.join("state")),
            ("XDG_CONFIG_HOME", rig.home.join("config")),
        ])
        .output()
        .unwrap();
    assert!(
        text(&listed.stdout).contains("2 turns"),
        "{}",
        text(&listed.stdout)
    );
}

#[test]
fn commands_inside_the_confined_agent_get_a_nested_sandbox_without_a_terminal_or_secrets() {
    require_namespaces!();
    let rig = Rig::new("");
    let script = "echo gh=${GH_TOKEN-gone} confined=${CODEFORME_CONFINED-gone}; \
                  (: </dev/tty) 2>/dev/null && echo has-tty || echo no-tty; \
                  echo x > /nope 2>/dev/null || echo ro; \
                  echo x >> .git/config 2>/dev/null || echo git-ro; \
                  ls -A ~/.ssh | wc -l";
    let (out, _) = rig.run(&[(script, None)], &["--verbose"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("agent: confined (namespace)"), "{stderr}");
    assert!(stderr.contains("sandbox: namespace ("), "{stderr}");
    let results = rig.tool_results();
    assert!(
        results.contains("stdout:\ngh=gone confined=gone\nno-tty\nro\ngit-ro\n0\n"),
        "{results}"
    );
    assert!(!results.contains("[sandbox:"), "{results}");
}

/// The processes of the host whose command line contains `marker`, with their `NSpid`
/// fields (one pid per PID namespace they are in, outermost first).
fn host_pids_of(marker: &str) -> Vec<Vec<u32>> {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            let cmd = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
            String::from_utf8_lossy(&cmd).contains(marker)
        })
        .filter_map(|e| {
            let status = std::fs::read_to_string(e.path().join("status")).ok()?;
            let nspid = status.lines().find_map(|l| l.strip_prefix("NSpid:"))?;
            Some(
                nspid
                    .split_whitespace()
                    .filter_map(|n| n.parse().ok())
                    .collect(),
            )
        })
        .collect()
}

#[test]
fn a_command_of_the_confined_agent_is_in_a_namespace_nested_in_the_agents() {
    require_namespaces!();
    let rig = Rig::new("");
    let mut cmd = Command::new(BIN);
    cmd.args(rig.args(&[("sleep 98831", Some(30))], &[]))
        .current_dir(&rig.ws)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    rig.env(&mut cmd);
    let mut child = cmd.spawn().unwrap();
    let end = Instant::now() + Duration::from_secs(15);
    let found = loop {
        let found = host_pids_of("sleep\x0098831");
        if !found.is_empty() || Instant::now() > end {
            break found;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let _ = child.wait();
    // host pid, pid in the agent's PID namespace, pid in the command's own
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].len(), 3, "{found:?}");
    let end = Instant::now() + Duration::from_secs(10);
    while host_has_process_with("sleep\x0098831") && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !host_has_process_with("sleep\x0098831"),
        "the command survived"
    );
}

/// Wait for the probe to say it is ready (it prints `ready` when the agent is running).
fn spawn_waiting_probe(rig: &Rig, seconds: &str) -> std::process::Child {
    let mut cmd = rig.probe_command(&["--sleep", seconds]);
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    use std::io::BufRead;
    while !line.starts_with("ready") {
        line.clear();
        assert!(
            out.read_line(&mut line).unwrap() > 0,
            "the probe ended early"
        );
    }
    // keep the pipe open: a closed one would end the probe by SIGPIPE at its next print
    std::mem::forget(out);
    child
}

#[test]
fn the_exit_status_of_the_agent_is_the_status_of_codeforme() {
    require_namespaces!();
    let rig = Rig::new("");
    let out = rig.probe_command(&["--exit", "7"]).output().unwrap();
    assert_eq!(out.status.code(), Some(7), "{}", text(&out.stderr));
    for (signal, status) in [
        (libc::SIGTERM, 143),
        (libc::SIGINT, 130),
        (libc::SIGHUP, 129),
    ] {
        let mut child = spawn_waiting_probe(&rig, "62711");
        let start = Instant::now();
        unsafe { libc::kill(child.id() as i32, signal) };
        let code = child.wait().unwrap().code();
        assert_eq!(code, Some(status), "signal {signal}");
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(
            !host_has_process_with("--sleep\x0062711"),
            "the probe survived"
        );
    }
}

#[test]
fn nothing_of_the_agent_outlives_a_wrapper_that_is_killed() {
    require_namespaces!();
    let rig = Rig::new("");
    let mut child = spawn_waiting_probe(&rig, "62717");
    assert!(host_has_process_with("--sleep\x0062717"));
    unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
    let _ = child.wait();
    let end = Instant::now() + Duration::from_secs(10);
    while host_has_process_with("--sleep\x0062717") && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !host_has_process_with("--sleep\x0062717"),
        "the agent survived its wrapper"
    );
}

#[test]
fn without_namespaces_the_agent_runs_unconfined_with_a_note_when_the_setting_is_auto() {
    require_namespaces!();
    if !codeforme_tools::landlock_supported() {
        eprintln!("SKIP: Landlock is not available here");
        return;
    }
    let rig = Rig::new("");
    let out = run_inside_sandbox_with(&rig, &[("echo hi", None)], &["--verbose"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("warning: agent: not confined (cannot"),
        "{stderr}"
    );
    assert!(stderr.contains("with all your rights"), "{stderr}");
    assert!(stderr.contains("\nagent: not confined ("), "{stderr}");
    assert!(rig.tool_results().contains("stdout:\nhi\n"));
}

#[test]
fn the_namespace_mode_refuses_to_start_an_agent_it_cannot_confine() {
    require_namespaces!();
    if !codeforme_tools::landlock_supported() {
        eprintln!("SKIP: Landlock is not available here");
        return;
    }
    let rig = Rig::new("sandbox = \"namespace\"");
    let out = run_inside_sandbox(&rig, &[("touch ran", None)]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("the agent cannot be confined"), "{stderr}");
    assert!(stderr.contains("sandbox_agent = false"), "{stderr}");
    assert!(stderr.contains("sandbox = \"auto\""), "{stderr}");
    assert!(!rig.ws.join("ran").exists());
    assert!(
        !rig.home.join("data/codeforme/sessions").exists()
            || std::fs::read_dir(rig.home.join("data/codeforme/sessions"))
                .unwrap()
                .next()
                .is_none(),
        "a session was started"
    );
}

#[test]
fn a_hidden_tree_that_holds_the_agents_own_directories_stays_hidden_around_them() {
    require_namespaces!();
    // `~/config` and `~/data` hold the settings and the sessions (`~/config/codeforme`,
    // `~/data/codeforme`): the agent needs those, and nothing else in them
    let rig = Rig::new("sandbox_hide_paths = [\"~/config\", \"~/data\"]");
    for other in ["config/other", "data/other"] {
        std::fs::create_dir_all(rig.home.join(other)).unwrap();
        std::fs::write(rig.home.join(other).join("secret"), "S").unwrap();
    }
    let h = rig.home.display().to_string();
    let config_file = format!("{h}/config/codeforme/made");
    let data_file = format!("{h}/data/codeforme/made");
    let p = rig.probe(&[
        "--list",
        &format!("{h}/config"),
        "--list",
        &format!("{h}/data"),
        "--read",
        &format!("{h}/config/other/secret"),
        "--write",
        &config_file,
        "--write",
        &data_file,
    ]);
    assert_eq!(p.get("agent"), "confined (namespace)");
    // only its own directory is left in each
    assert_eq!(p.get(&format!("list {h}/config")), "1");
    assert_eq!(p.get(&format!("list {h}/data")), "1");
    assert!(
        p.get(&format!("read {h}/config/other/secret"))
            .starts_with("error")
    );
    assert!(
        p.get(&format!("write {config_file}"))
            .contains("Read-only file system")
    );
    assert_eq!(p.get(&format!("write {data_file}")), "ok");
    // a run works (it needs both), and its commands see nothing of either tree
    let (out, _) = rig.run(&[("(ls -A ~/config; ls -A ~/data) | wc -l", None)], &[]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(rig.tool_results().contains("stdout:\n0\n"));
}

#[test]
fn an_entry_that_is_one_of_the_agents_own_directories_is_not_hidden_from_it() {
    require_namespaces!();
    let rig = Rig::new("sandbox_hide_paths = [\"~/data/codeforme\"]");
    let (out, _) = rig.run(&[("ls ~/data/codeforme | wc -l", None)], &[]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("is one of codeforme's own directories"),
        "{stderr}"
    );
    assert!(rig.tool_results().contains("stdout:\n0\n"));
}

#[test]
fn the_git_tools_work_in_the_confined_agent_and_leave_dot_git_alone() {
    require_namespaces!();
    let rig = Rig::new("");
    let git = |args: &[&str]| {
        Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(&rig.ws)
            .output()
    };
    // a real repository, which the fake one the rig made is not
    std::fs::remove_dir_all(rig.ws.join(".git")).unwrap();
    if !matches!(git(&["init", "-q", "-b", "main"]), Ok(o) if o.status.success()) {
        eprintln!("SKIP: no git to make a repository with");
        return;
    }
    std::fs::write(rig.ws.join("a.txt"), "a\n").unwrap();
    git(&["add", "a.txt"]).unwrap();
    assert!(
        git(&["commit", "-q", "-m", "init"])
            .unwrap()
            .status
            .success()
    );
    std::fs::write(rig.ws.join("a.txt"), "a\nb\n").unwrap();
    std::fs::write(rig.ws.join("new.txt"), "c\n").unwrap();
    let index = || std::fs::read(rig.ws.join(".git/index")).unwrap();
    let before = index();
    let turns = serde_json::json!([
        { "tools": [
            ["t0", "git_status", "{}"],
            ["t1", "git_diff", "{}"],
            ["t2", "git_log", "{}"],
            ["t3", "git_blame", "{\"path\":\"a.txt\"}"],
        ] },
        { "text": "finished" },
    ]);
    let script = rig.home.join("git-script.json");
    std::fs::write(&script, turns.to_string()).unwrap();
    let mut cmd = Command::new(BIN);
    cmd.args(["run", "-p", "go", "--yes", "--verbose", "--mock-script"])
        .arg(&script)
        .current_dir(&rig.ws);
    rig.env(&mut cmd);
    let out = cmd.output().unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("agent: confined (namespace)"), "{stderr}");
    let results = rig.tool_results();
    for want in ["M a.txt", "? new.txt", "+b", "init", "a.txt"] {
        assert!(results.contains(want), "{want:?} missing in {results}");
    }
    assert!(!results.contains("\"is_error\":true"), "{results}");
    assert_eq!(index(), before, "a git tool rewrote the index");
}

#[test]
fn a_config_file_in_tmp_is_noticed_because_the_agents_tmp_is_empty() {
    require_namespaces!();
    let rig = Rig::new("");
    let path = PathBuf::from(format!("/tmp/cfm-agent-config-{}.toml", std::process::id()));
    for (config, refused) in [("", false), ("sandbox = \"namespace\"", true)] {
        std::fs::write(&path, config).unwrap();
        let out = rig
            .probe_command(&["--config", path.to_str().unwrap()])
            .output()
            .unwrap();
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        if refused {
            assert_eq!(out.status.code(), Some(1), "{stderr}");
            assert!(stderr.contains("is in /tmp"), "{stderr}");
        } else {
            assert!(
                stdout.contains("agent: not confined (the config file")
                    && stdout.contains("is in /tmp"),
                "{stdout}{stderr}"
            );
        }
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_language_server_inside_the_confined_agent_runs_in_a_nested_namespace() {
    require_namespaces!();
    if !matches!(Command::new("clangd").arg("--version").output(), Ok(o) if o.status.success()) {
        eprintln!("SKIP: no clangd to start as the language server");
        return;
    }
    let rig = Rig::new("");
    std::fs::write(
        rig.ws.join("m.c"),
        "int add(int a,int b){return a+b;}\nint main(){return add(1,2);}\n",
    )
    .unwrap();
    let turns = serde_json::json!([
        { "tools": [["t0", "lsp_definition", "{\"path\":\"m.c\",\"line\":2,\"column\":20}"]] },
        { "text": "finished" },
    ]);
    let script = rig.home.join("lsp-script.json");
    std::fs::write(&script, turns.to_string()).unwrap();
    let mut cmd = Command::new(BIN);
    cmd.args(["run", "-p", "go", "--yes", "--verbose", "--mock-script"])
        .arg(&script)
        .current_dir(&rig.ws);
    rig.env(&mut cmd);
    let out = cmd.output().unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("agent: confined (namespace)"), "{stderr}");
    let results = rig.tool_results();
    assert!(results.contains("m.c:1:5: int add"), "{results}");
    assert!(!results.contains("[sandbox:"), "{results}");
}

#[test]
fn a_leftover_marker_does_not_skip_the_confinement() {
    require_namespaces!();
    let rig = Rig::new("");
    let stale = |cmd: &mut Command| {
        cmd.env("CODEFORME_CONFINED", "namespace")
            .env("CODEFORME_CONFINED_TOKEN", "deadbeef");
    };
    // on the host, with a marker some parent's environment passed on
    let mut cmd = rig.probe_command(&[]);
    stale(&mut cmd);
    let out = cmd.output().unwrap();
    let stdout = text(&out.stdout);
    assert!(stdout.contains("agent: confined (namespace)"), "{stdout}");
    assert!(
        stdout.contains("nspid: 2\n"),
        "it was not confined: {stdout}"
    );
    // and inside a user namespace of its own, as in a rootless container, where the id map
    // is no longer the initial one
    if !matches!(Command::new("unshare").arg("--version").output(), Ok(o) if o.status.success()) {
        eprintln!("SKIP: no unshare to make a user namespace with");
        return;
    }
    let mut cmd = Command::new("unshare");
    cmd.args(["--user", "--map-current-user", BIN, "agent-probe"])
        .current_dir(&rig.ws)
        .stdin(Stdio::null());
    rig.env(&mut cmd);
    stale(&mut cmd);
    let out = cmd.output().unwrap();
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    if !out.status.success() {
        eprintln!("SKIP: cannot nest the sandbox in a user namespace here: {stderr}");
        return;
    }
    assert!(
        stdout.contains("nspid: 2\n"),
        "it was not confined: {stdout}"
    );
}

#[test]
fn a_linked_own_directory_under_a_hidden_tree_is_seen_at_its_configured_name() {
    require_namespaces!();
    let rig = Rig::new("sandbox_hide_paths = [\"~/config\", \"~/data\"]");
    // `~/data/codeforme` and `~/config/codeforme` are links to directories in the same
    // (hidden) trees, as a dotfiles manager or an XDG_*_HOME on another disk would make them
    for (kind, real) in [("config", "real-config"), ("data", "real-data")] {
        let tree = rig.home.join(kind);
        let link = tree.join("codeforme");
        std::fs::create_dir_all(&tree).unwrap();
        if link.exists() {
            std::fs::rename(&link, tree.join(real)).unwrap();
        } else {
            std::fs::create_dir(tree.join(real)).unwrap();
        }
        std::os::unix::fs::symlink(real, &link).unwrap();
        std::fs::create_dir_all(tree.join("other")).unwrap();
        std::fs::write(tree.join("other/secret"), "S").unwrap();
    }
    let h = rig.home.display().to_string();
    let config_file = format!("{h}/config/codeforme/made");
    let data_file = format!("{h}/data/codeforme/made");
    let p = rig.probe(&[
        "--list",
        &format!("{h}/config/codeforme"),
        "--read",
        &format!("{h}/config/codeforme/config.toml"),
        "--read",
        &format!("{h}/config/other/secret"),
        "--write",
        &config_file,
        "--write",
        &data_file,
    ]);
    assert_eq!(p.get("agent"), "confined (namespace)");
    assert_eq!(p.get(&format!("list {h}/config/codeforme")), "1");
    assert!(
        p.get(&format!("read {h}/config/codeforme/config.toml"))
            .starts_with("ok"),
        "{:?}",
        p.0
    );
    assert!(
        p.get(&format!("read {h}/config/other/secret"))
            .starts_with("error")
    );
    assert!(
        p.get(&format!("write {config_file}"))
            .contains("Read-only file system")
    );
    assert_eq!(p.get(&format!("write {data_file}")), "ok");
    // a whole run saves its session through the link
    let (out, _) = rig.run(&[("echo hi", None)], &[]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(
        std::fs::read_dir(rig.home.join("data/real-data/sessions"))
            .unwrap()
            .next()
            .is_some()
    );
}

/// `run` without `--yes` and with no terminal to ask on, so only what is allowed without a
/// question goes through. The scripted model runs a command and writes a file.
fn run_without_yes(rig: &Rig, extra: &[&str]) -> Output {
    let turns = serde_json::json!([
        {"tools": [["t0", "bash", r#"{"command":"echo shell > from-shell.txt; ls | wc -l"}"#]]},
        {"tools": [["t1", "write", r#"{"path":"from-write.txt","content":"hi"}"#]]},
        {"text": "finished"}
    ]);
    let script = rig.home.join("script.json");
    std::fs::write(&script, turns.to_string()).unwrap();
    let mut cmd = Command::new(BIN);
    cmd.args(["run", "-p", "go", "--verbose"])
        .args(extra)
        .arg("--mock-script")
        .arg(&script)
        .current_dir(&rig.ws)
        .stdin(Stdio::null());
    rig.env(&mut cmd);
    cmd.output().expect("run codeforme")
}

#[test]
fn contained_calls_run_without_a_question_and_are_reported_by_verbose() {
    require_namespaces!();
    let rig = Rig::new("sandbox_network = false\n");
    let out = run_without_yes(&rig, &[]);
    let (stderr, results) = (text(&out.stderr), rig.tool_results());
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("agent: confined"), "{stderr}");
    assert!(
        stderr.contains("[sandbox] allowed without asking: bash")
            && stderr.contains("[sandbox] allowed without asking: write from-write.txt"),
        "{stderr}"
    );
    assert!(!results.contains("permission denied"), "{results}");
    assert_eq!(
        std::fs::read_to_string(rig.ws.join("from-write.txt")).unwrap(),
        "hi"
    );
    assert!(rig.ws.join("from-shell.txt").exists());
}

#[test]
fn the_shell_still_asks_with_the_network_on_but_edits_do_not() {
    require_namespaces!();
    let rig = Rig::new("");
    let out = run_without_yes(&rig, &[]);
    let (stderr, results) = (text(&out.stderr), rig.tool_results());
    assert!(
        results.contains("`bash` needs the user's approval"),
        "{results}"
    );
    assert!(!rig.ws.join("from-shell.txt").exists());
    assert!(rig.ws.join("from-write.txt").exists(), "{stderr}");
    assert!(!stderr.contains("allowed without asking: bash"), "{stderr}");
}

#[test]
fn trust_containment_false_asks_for_everything() {
    require_namespaces!();
    let rig = Rig::new("sandbox_network = false\n[permissions]\ntrust_containment = false\n");
    let out = run_without_yes(&rig, &[]);
    let (stderr, results) = (text(&out.stderr), rig.tool_results());
    assert!(results.contains("needs the user's approval"), "{results}");
    assert!(!rig.ws.join("from-shell.txt").exists());
    assert!(!rig.ws.join("from-write.txt").exists());
    assert!(!stderr.contains("allowed without asking"), "{stderr}");
}

/// With no network the resolver's socket directory is not exposed: its varlink socket would
/// still answer DNS queries for the host. The journal and the boot marker stay.
#[test]
fn the_resolver_socket_is_not_exposed_when_the_network_is_off() {
    require_namespaces!();
    if !Path::new("/run/systemd/resolve").exists() {
        eprintln!("SKIP: this host has no systemd-resolved runtime directory");
        return;
    }
    let script = "test -e /run/systemd/resolve && echo resolve-visible || echo resolve-hidden; \
                  ls /run/systemd/resolve 2>/dev/null | wc -l";
    let off = Rig::new("sandbox_network = false\n");
    off.run(&[(script, None)], &[]);
    let results = off.tool_results();
    assert!(
        results.contains("resolve-hidden\n0\n"),
        "no network: {results}"
    );
    let on = Rig::new("");
    on.run(&[(script, None)], &[]);
    let results = on.tool_results();
    assert!(results.contains("resolve-visible\n"), "network: {results}");
}

/// Other host daemons that answer name lookups over a socket are hidden with the network off
/// (and only then: with it on they are what makes lookups work).
#[test]
fn name_service_daemons_are_hidden_when_the_network_is_off() {
    require_namespaces!();
    let present: Vec<&str> = ["/run/nscd", "/run/avahi-daemon", "/var/lib/sss/pipes"]
        .into_iter()
        .filter(|p| {
            std::fs::read_dir(p)
                .map(|mut d| d.next().is_some())
                .unwrap_or(false)
        })
        .collect();
    if present.is_empty() {
        eprintln!("SKIP: this host runs none of nscd, avahi or sssd");
        return;
    }
    let script = present
        .iter()
        .map(|p| format!("echo \"{p} $(ls -A {p} 2>/dev/null | wc -l)\""))
        .collect::<Vec<_>>()
        .join("; ");
    let off = Rig::new("sandbox_network = false\n");
    off.run(&[(&script, None)], &[]);
    let results = off.tool_results();
    for p in &present {
        assert!(
            results.contains(&format!("{p} 0\n")),
            "{p} hidden: {results}"
        );
    }
    let on = Rig::new("");
    on.run(&[(&script, None)], &[]);
    let results = on.tool_results();
    for p in &present {
        assert!(
            !results.contains(&format!("{p} 0\n")),
            "{p} visible: {results}"
        );
    }
}
