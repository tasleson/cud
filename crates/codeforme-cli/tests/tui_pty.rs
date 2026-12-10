//! End-to-end tests of the TUI: the real binary on a pseudo terminal.
//!
//! Ignored by default because they need a PTY and take a few seconds:
//!
//! ```text
//! cargo test -p codeforme-cli --test tui_pty -- --ignored --nocapture
//! ```
//!
//! The scripted provider (`--mock-script`) stands in for a model. That flag exists only
//! with the `test-support` feature of `codeforme-cli`, which the package's own
//! dev-dependency turns on for its tests; a release build does not have it. A second test
//! drives a real server and only runs when `CODEFORME_PTY_LIVE_CONFIG` names a config file
//! (and `CODEFORME_PTY_LIVE_ARGS` the `chat` arguments, e.g. `--provider lm --model m`);
//! without them it fails on purpose, so skip it (`--skip live_one_prompt`) for the offline
//! suite.

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ROWS: u16 = 24;
const COLS: u16 = 80;
const CTRL_D: u8 = 0x04;
/// Escape sequences a TUI must send on the way out.
const LEAVE_ALT_SCREEN: &str = "\x1b[?1049l";
const SHOW_CURSOR: &str = "\x1b[?25h";
const MOUSE_OFF: &str = "\x1b[?1000l";
const PASTE_OFF: &str = "\x1b[?2004l";

struct Tui {
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    screen: Arc<Mutex<vt100::Parser>>,
    raw: Arc<Mutex<Vec<u8>>>,
    master: Box<dyn MasterPty + Send>,
}

impl Tui {
    /// Start `codeforme <args>` followed by `stty -a` (which reports the terminal mode
    /// once the TUI has exited) in a fresh data/config/state directory.
    fn start(args: &[&str], config: Option<&Path>, workspace: &Path, home: &Path) -> Tui {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a pty");
        let exe = env!("CARGO_BIN_EXE_codeforme");
        let mut cmd = CommandBuilder::new("sh");
        let config_arg = config.map_or(String::new(), |c| format!("--config '{}'", c.display()));
        cmd.args([
            "-c",
            &format!(
                "'{exe}' {config_arg} {}; echo EXIT=$?; stty -a",
                args.join(" ")
            ),
        ]);
        cmd.cwd(workspace);
        cmd.env("TERM", "xterm-256color");
        cmd.env("XDG_DATA_HOME", home.join("data"));
        cmd.env("XDG_STATE_HOME", home.join("state"));
        cmd.env("XDG_CONFIG_HOME", home.join("config"));
        cmd.env("XDG_CACHE_HOME", home.join("cache"));
        let child = pty.slave.spawn_command(cmd).expect("spawn codeforme");
        let mut reader = pty.master.try_clone_reader().expect("pty reader");
        let writer = pty.master.take_writer().expect("pty writer");
        let screen = Arc::new(Mutex::new(vt100::Parser::new(
            std::num::NonZero::new(ROWS).unwrap(),
            std::num::NonZero::new(COLS).unwrap(),
            0,
        )));
        let raw = Arc::new(Mutex::new(Vec::new()));
        let (s, r) = (screen.clone(), raw.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                s.lock().unwrap().process(&buf[..n]);
                r.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Tui {
            child,
            writer,
            screen,
            raw,
            // kept for as long as the test runs, and for resizing
            master: pty.master,
        }
    }

    /// Change the size of the terminal, as a user dragging a window corner does: the kernel
    /// sends SIGWINCH to the foreground process group of the terminal.
    fn resize(&self, rows: u16, cols: u16) {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("resize the pty");
        self.screen.lock().unwrap().screen_mut().set_size(
            std::num::NonZero::new(rows).unwrap(),
            std::num::NonZero::new(cols).unwrap(),
        );
    }

    fn contents(&self) -> String {
        self.screen.lock().unwrap().screen().contents()
    }

    /// Wait out the permission prompt's key guard so the next key is taken as an answer.
    fn after_key_guard(&self) {
        std::thread::sleep(Duration::from_millis(400));
    }

    fn send(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).unwrap();
        self.writer.flush().unwrap();
    }

    /// Wait until no turn is running: the status bar says `ready` instead of a spinner. A
    /// reply that is on the screen does not mean that: the turn ends a moment later, and a
    /// prompt typed before that is refused ("a turn is still running").
    fn wait_idle(&self) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let c = self.contents();
            if c.lines().any(|l| l.trim_start().starts_with("ready")) {
                return;
            }
            assert!(
                Instant::now() < end,
                "timed out waiting for the turn to end; screen:\n{c}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for(&self, what: &str, timeout: Duration) -> String {
        let end = Instant::now() + timeout;
        loop {
            let c = self.contents();
            if c.contains(what) {
                return c;
            }
            assert!(
                Instant::now() < end,
                "timed out waiting for {what:?}; screen:\n{c}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// After the TUI exited: the terminal was handed back in a sane state.
fn assert_restored(tui: &Tui, exit: &str) {
    let screen = tui.wait_for("EXIT=", Duration::from_secs(10));
    assert!(screen.contains(exit), "unexpected exit status:\n{screen}");
    let screen = tui.wait_for("icanon", Duration::from_secs(10));
    let modes: Vec<&str> = screen.split_whitespace().collect();
    for flag in ["icanon", "echo", "isig"] {
        assert!(
            modes.contains(&flag),
            "{flag} was not restored (stty -a):\n{screen}"
        );
    }
    let raw = String::from_utf8_lossy(&tui.raw.lock().unwrap()).to_string();
    for seq in [LEAVE_ALT_SCREEN, SHOW_CURSOR, MOUSE_OFF, PASTE_OFF] {
        assert!(raw.contains(seq), "missing {seq:?} on exit");
    }
}

#[test]
#[ignore = "needs a pty"]
fn types_a_prompt_gets_a_scripted_answer_and_restores_the_terminal() {
    let dir = scratch_dir();
    let workspace = dir.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let script = dir.path().join("script.json");
    std::fs::write(&script, r#"[{"text": "Hello from the **mock** model"}]"#).unwrap();
    let mut tui = Tui::start(
        &["chat", "--mock-script", script.to_str().unwrap()],
        None,
        &workspace,
        dir.path(),
    );
    let screen = tui.wait_for("ready", Duration::from_secs(20));
    assert!(screen.contains("Enter sends"), "{screen}");
    tui.send(b"say hi");
    tui.wait_for("say hi", Duration::from_secs(5));
    tui.send(b"\r");
    let screen = tui.wait_for("Hello from the mock model", Duration::from_secs(10));
    assert!(screen.contains("say hi"), "{screen}");
    // the status bar counts the request (120 input, 30 output tokens in the script)
    let screen = tui.wait_for("in 120", Duration::from_secs(5));
    assert!(screen.contains("out 30"), "{screen}");
    tui.send(&[CTRL_D]);
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();
}

#[test]
#[ignore = "needs a pty"]
fn ctrl_c_on_an_empty_prompt_quits() {
    let dir = scratch_dir();
    let workspace = dir.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let script = dir.path().join("script.json");
    std::fs::write(&script, "[]").unwrap();
    let mut tui = Tui::start(
        &["chat", "--mock-script", script.to_str().unwrap()],
        None,
        &workspace,
        dir.path(),
    );
    tui.wait_for("ready", Duration::from_secs(20));
    tui.send(&[0x03]);
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();
}

/// The pid of the codeforme process (the child of the `sh -c` that `Tui::start` runs).
fn codeforme_pid(tui: &Tui) -> String {
    let sh = tui.child.process_id().expect("shell pid");
    let out = std::process::Command::new("pgrep")
        .args(["-P", &sh.to_string()])
        .output()
        .expect("run pgrep");
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_else(|| panic!("no child of the shell {sh}"))
        .to_string()
}

/// A signal from outside (`kill`) ends the session like any other way out: the terminal
/// is restored.
#[test]
#[ignore = "needs a pty"]
fn external_signals_restore_the_terminal() {
    // (signal, exit status: 128 plus the signal number)
    for (signal, exit) in [
        ("TERM", "EXIT=143"),
        ("HUP", "EXIT=129"),
        ("INT", "EXIT=130"),
        ("QUIT", "EXIT=131"),
    ] {
        let dir = scratch_dir();
        let (mut tui, _ws) = start_with_script(dir.path(), "[]");
        tui.wait_for("ready", Duration::from_secs(20));
        let pid = codeforme_pid(&tui);
        let status = std::process::Command::new("kill")
            .args([&format!("-{signal}"), &pid])
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -{signal} {pid}");
        assert_restored(&tui, exit);
        let _ = tui.child.wait();
    }
}

/// Signals sent back to back must still end the process with the signal's status and the
/// terminal restored, whether the orderly shutdown or the forced exit of the second one
/// gets there first. (A loop that is really stuck cannot be arranged from outside; the
/// repeat decision itself is unit tested.)
#[test]
#[ignore = "needs a pty"]
fn two_signals_in_a_row_still_restore_the_terminal() {
    let dir = scratch_dir();
    let (mut tui, _ws) = start_with_script(dir.path(), "[]");
    tui.wait_for("ready", Duration::from_secs(20));
    let pid = codeforme_pid(&tui);
    // the second may find the process gone already, which is fine
    let _ = std::process::Command::new("sh")
        .args(["-c", &format!("kill -TERM {pid}; kill -TERM {pid}")])
        .status()
        .expect("run kill");
    assert_restored(&tui, "EXIT=143");
    let _ = tui.child.wait();
}

/// A turn whose task panics must not take the terminal down (the panic is not on the UI
/// thread), and the next prompt continues the same session.
#[test]
#[ignore = "needs a pty"]
fn a_panicking_turn_keeps_the_screen_and_the_session() {
    let dir = scratch_dir();
    let (mut tui, _ws) = start_with_script(
        dir.path(),
        r#"[{"panic": true}, {"text": "second answer"}]"#,
    );
    tui.wait_for("ready", Duration::from_secs(20));
    tui.send(b"first\r");
    // (long notices wrap, so look for short pieces)
    let screen = tui.wait_for("still open", Duration::from_secs(10));
    assert!(screen.contains("the turn crashed"), "{screen}");
    {
        let raw = String::from_utf8_lossy(&tui.raw.lock().unwrap()).to_string();
        assert!(!raw.contains(LEAVE_ALT_SCREEN), "the terminal was restored");
    }
    tui.wait_idle();
    tui.send(b"second\r");
    tui.wait_for("second answer", Duration::from_secs(10));
    tui.send(&[CTRL_D]);
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();
    let sessions: Vec<_> = std::fs::read_dir(dir.path().join("data/codeforme/sessions"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(sessions.len(), 1, "a new session was started: {sessions:?}");
    let screen = tui.contents();
    assert!(screen.contains(&sessions[0]), "{screen}");
}

const WRITE_SCRIPT: &str = r#"[
  {"tools": [["w1", "write", "{\"path\": \"made.txt\", \"content\": \"hi\\n\"}"]]},
  {"text": "all done"}
]"#;

/// A config that asks for every write as it did before containment let in-workspace edits
/// through, so the tests of the modal see it whether or not namespaces work on the host.
const ALWAYS_ASK_CONFIG: &str = "[permissions]\ntrust_containment = false\n";

fn start_with_script(dir: &Path, script: &str) -> (Tui, std::path::PathBuf) {
    start_with_config(dir, script, ALWAYS_ASK_CONFIG)
}

fn start_with_config(dir: &Path, script: &str, config: &str) -> (Tui, std::path::PathBuf) {
    let workspace = dir.join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let file = dir.join("script.json");
    std::fs::write(&file, script).unwrap();
    let config_file = dir.join("config.toml");
    std::fs::write(&config_file, config).unwrap();
    let tui = Tui::start(
        &["chat", "--mock-script", file.to_str().unwrap()],
        Some(&config_file),
        &workspace,
        dir,
    );
    (tui, workspace)
}

/// In the confined agent the in-workspace write is allowed without a modal, because the
/// namespace sandbox contains it and the checkpoints can undo it.
#[test]
#[ignore = "needs a pty"]
fn a_contained_workspace_write_needs_no_modal() {
    let helper =
        codeforme_sandbox::launch::Helper::open(Path::new(env!("CARGO_BIN_EXE_codeforme")))
            .unwrap();
    if let Err(why) = codeforme_sandbox::launch::probe(&helper) {
        eprintln!("SKIP: the namespace sandbox is unavailable here: {why}");
        return;
    }
    let dir = scratch_dir();
    // the sandbox settings are spelled out so a default cannot change what is tested
    let (mut tui, ws) = start_with_config(
        dir.path(),
        WRITE_SCRIPT,
        "sandbox = \"namespace\"\nsandbox_agent = true\n",
    );
    tui.wait_for("ready", Duration::from_secs(20));
    tui.send(b"make a file\r");
    let screen = tui.wait_for("all done", Duration::from_secs(10));
    assert!(!screen.contains("Allow write?"), "{screen}");
    assert_eq!(
        std::fs::read_to_string(ws.join("made.txt")).unwrap(),
        "hi\n"
    );
    tui.send(&[CTRL_D]);
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();
}

/// Auto mode: the classifier (the scripted model, too) blocks a write, the transcript says so
/// and the status bar shows the mode; after three blocks in a row the next call is the
/// person's, so the modal comes back.
#[test]
#[ignore = "needs a pty"]
fn auto_mode_blocks_show_in_the_transcript_and_the_fourth_call_asks() {
    let write = |id: &str, name: &str| {
        format!(
            r#"{{"tools": [["{id}", "write", "{{\"path\": \"{name}\", \"content\": \"x\"}}"]]}}"#
        )
    };
    let block =
        r#"{"text": "yes"}, {"text": "REASON: it overwrites the build output\nVERDICT: block"}"#;
    let script = format!(
        "[{}, {block}, {}, {block}, {}, {block}, {}, {{\"text\": \"all done\"}}]",
        write("w1", "a.txt"),
        write("w2", "b.txt"),
        write("w3", "c.txt"),
        write("w4", "d.txt"),
    );
    let dir = scratch_dir();
    let (mut tui, ws) = start_with_config(
        dir.path(),
        &script,
        "[permissions]\nmode = \"auto\"\ntrust_containment = false\n",
    );
    let screen = tui.wait_for("ready", Duration::from_secs(20));
    assert!(screen.contains("auto"), "{screen}");
    tui.send(b"write files\r");
    let screen = tui.wait_for("Allow write?", Duration::from_secs(10));
    assert!(
        screen.contains("d.txt"),
        "the fourth call is the one asked about: {screen}"
    );
    // the three blocks stay in the scrollback of the transcript behind the modal
    assert!(
        !ws.join("a.txt").exists() && !ws.join("d.txt").exists(),
        "nothing is written before the answer"
    );
    tui.after_key_guard();
    tui.send(b"n");
    let screen = tui.wait_for("all done", Duration::from_secs(10));
    assert!(screen.contains("auto mode blocked"), "{screen}");
    tui.send(&[CTRL_D]);
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();
}

#[test]
#[ignore = "needs a pty"]
fn permission_modal_is_answered_with_a_key() {
    let dir = scratch_dir();
    let (mut tui, ws) = start_with_script(dir.path(), WRITE_SCRIPT);
    tui.wait_for("ready", Duration::from_secs(20));
    tui.send(b"make a file\r");
    let screen = tui.wait_for("Allow write?", Duration::from_secs(10));
    assert!(
        screen.contains("made.txt") && screen.contains("[a]lways"),
        "{screen}"
    );
    assert!(
        !ws.join("made.txt").exists(),
        "nothing is written before the answer"
    );
    tui.after_key_guard();
    tui.send(b"y");
    tui.wait_for("all done", Duration::from_secs(10));
    assert_eq!(
        std::fs::read_to_string(ws.join("made.txt")).unwrap(),
        "hi\n"
    );
    tui.send(&[CTRL_D]);
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();
}

#[test]
#[ignore = "needs a pty"]
fn esc_denies_and_ctrl_c_closes_the_modal() {
    let dir = scratch_dir();
    let (mut tui, ws) = start_with_script(dir.path(), WRITE_SCRIPT);
    tui.wait_for("ready", Duration::from_secs(20));
    tui.send(b"make a file\r");
    tui.wait_for("Allow write?", Duration::from_secs(10));
    // Esc alone is also the start of escape sequences; give the terminal a moment to tell
    tui.after_key_guard();
    tui.send(b"\x1b");
    tui.wait_for("all done", Duration::from_secs(10));
    assert!(!ws.join("made.txt").exists(), "denied");
    tui.send(&[CTRL_D]);
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();

    // Ctrl-C while the question is open cancels the turn and closes the modal
    let dir = scratch_dir();
    let (mut tui, ws) = start_with_script(dir.path(), WRITE_SCRIPT);
    tui.wait_for("ready", Duration::from_secs(20));
    tui.send(b"make a file\r");
    tui.wait_for("Allow write?", Duration::from_secs(10));
    tui.send(&[0x03]);
    let screen = tui.wait_for("interrupted", Duration::from_secs(10));
    assert!(!screen.contains("Allow write?"), "{screen}");
    assert!(!ws.join("made.txt").exists());
    tui.send(&[CTRL_D]);
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();
}

#[test]
#[ignore = "needs a pty"]
fn slash_commands_help_effort_undo_and_clear() {
    let dir = scratch_dir();
    let (mut tui, ws) = start_with_script(dir.path(), WRITE_SCRIPT);
    tui.wait_for("ready", Duration::from_secs(20));

    tui.send(b"/help\r");
    tui.wait_for("leave (also Ctrl-D)", Duration::from_secs(5));
    tui.send(b"/effort low\r");
    tui.wait_for(
        "now using mock/claude-opus-5-5 | low",
        Duration::from_secs(5),
    );
    tui.send(b"/bogus\r");
    tui.wait_for("unknown command /bogus", Duration::from_secs(5));

    // a turn that writes a file, approved with y
    tui.send(b"make a file\r");
    tui.wait_for("Allow write?", Duration::from_secs(10));
    tui.after_key_guard();
    tui.send(b"y");
    tui.wait_for("all done", Duration::from_secs(10));
    assert!(ws.join("made.txt").exists());

    // the status bar keeps the turn's figures
    tui.wait_idle();
    tui.wait_for("(2 req, 1 tool)", Duration::from_secs(5));

    // /context shows what the model sees in a modal, and q closes it
    tui.send(b"/context\r");
    let screen = tui.wait_for("Context (what the model sees)", Duration::from_secs(5));
    assert!(screen.contains("== system prompt"), "{screen}");
    tui.send(b"q");
    tui.wait_idle();

    // /undo shows the plan in a modal, and y carries it out
    tui.send(b"/undo\r");
    let screen = tui.wait_for("Undo the last 1 turn?", Duration::from_secs(5));
    assert!(screen.contains("made.txt"), "{screen}");
    assert!(
        ws.join("made.txt").exists(),
        "nothing happens before confirming"
    );
    tui.send(b"y");
    tui.wait_for(
        "undone: 0 files restored, 1 deleted",
        Duration::from_secs(5),
    );
    assert!(!ws.join("made.txt").exists());

    tui.send(b"/clear\r");
    let end = Instant::now() + Duration::from_secs(5);
    while tui.contents().contains("all done") {
        assert!(Instant::now() < end, "screen was not cleared");
        std::thread::sleep(Duration::from_millis(50));
    }
    tui.send(b"/quit\r");
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();
}

/// The agent runs inside the sandbox (its log line says so), keeps its terminal, and follows
/// a resize: the kernel's SIGWINCH reaches it because it stays in the terminal's foreground
/// group, and the screen is drawn again at the new size.
#[test]
#[ignore = "needs a pty"]
fn the_confined_tui_follows_a_resize() {
    let helper =
        codeforme_sandbox::launch::Helper::open(Path::new(env!("CARGO_BIN_EXE_codeforme")))
            .unwrap();
    if let Err(why) = codeforme_sandbox::launch::probe(&helper) {
        eprintln!("SKIP: the namespace sandbox is unavailable here: {why}");
        return;
    }
    let dir = scratch_dir();
    let workspace = dir.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let file = dir.path().join("script.json");
    std::fs::write(&file, r#"[{"text": "all done"}]"#).unwrap();
    let mut tui = Tui::start(
        &["-v", "chat", "--mock-script", file.to_str().unwrap()],
        None,
        &workspace,
        dir.path(),
    );
    tui.wait_for("ready", Duration::from_secs(20));
    // the number of the last row that shows anything
    let bottom = |tui: &Tui| {
        let parser = tui.screen.lock().unwrap();
        let cols = parser.screen().size().1.get();
        let rows: Vec<String> = parser.screen().rows(0, cols).collect();
        rows.iter()
            .rposition(|l| !l.trim().is_empty())
            .map_or(0, |r| r as u16 + 1)
    };
    assert_eq!(bottom(&tui), ROWS, "{}", tui.contents());
    tui.resize(ROWS + 10, COLS + 20);
    let end = Instant::now() + Duration::from_secs(5);
    while bottom(&tui) != ROWS + 10 {
        assert!(
            Instant::now() < end,
            "the screen was not drawn again at the new size:\n{}",
            tui.contents()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    tui.send(b"hello\r");
    tui.wait_for("all done", Duration::from_secs(10));
    tui.send(&[CTRL_D]);
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();
    let log = std::fs::read_to_string(dir.path().join("state/codeforme/tui.log")).unwrap();
    assert!(
        log.contains("agent confinement: confined (namespace)"),
        "{log}"
    );
}

/// Ctrl-C on the terminal of `run` reaches the confined agent (the terminal sends it to the
/// foreground group it is in, and the wrappers around it leave it alone, not passing it on a
/// second time) and ends the run with the status of SIGINT.
#[test]
#[ignore = "needs a pty"]
fn ctrl_c_ends_a_confined_run() {
    let dir = scratch_dir();
    let workspace = dir.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let file = dir.path().join("script.json");
    let script = format!(
        r#"[{{"tools": [["b1", "bash", {}]]}}, {{"text": "all done"}}]"#,
        serde_json::to_string(
            &serde_json::json!({ "command": "echo started; sleep 60" }).to_string()
        )
        .unwrap()
    );
    std::fs::write(&file, script).unwrap();
    let mut tui = Tui::start(
        &[
            "run",
            "-p",
            "go",
            "-y",
            "--mock-script",
            file.to_str().unwrap(),
        ],
        None,
        &workspace,
        dir.path(),
    );
    tui.wait_for("[tool] bash", Duration::from_secs(20));
    std::thread::sleep(Duration::from_millis(500));
    tui.send(&[0x03]);
    let screen = tui.wait_for("EXIT=", Duration::from_secs(15));
    assert!(screen.contains("EXIT=130"), "{screen}");
    let _ = tui.child.wait();
}

/// A command that writes to /dev/tty must not draw on the screen of the UI.
#[test]
#[ignore = "needs a pty"]
fn shell_output_to_dev_tty_does_not_reach_the_screen() {
    let dir = scratch_dir();
    let workspace = dir.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let file = dir.path().join("script.json");
    let cmd = "printf 'TTY%s' LEAK > /dev/tty; echo wrote=$?";
    let script = format!(
        r#"[{{"tools": [["b1", "bash", {}]]}}, {{"text": "all done"}}]"#,
        serde_json::to_string(&serde_json::json!({ "command": cmd }).to_string()).unwrap()
    );
    std::fs::write(&file, script).unwrap();
    let mut tui = Tui::start(
        &["chat", "-y", "--mock-script", file.to_str().unwrap()],
        None,
        &workspace,
        dir.path(),
    );
    tui.wait_for("ready", Duration::from_secs(20));
    tui.send(b"run it\r");
    let screen = tui.wait_for("all done", Duration::from_secs(10));
    assert!(!screen.contains("TTYLEAK"), "{screen}");
    let raw = String::from_utf8_lossy(&tui.raw.lock().unwrap()).to_string();
    assert!(!raw.contains("TTYLEAK"), "leaked to the terminal");
    tui.send(&[CTRL_D]);
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();
}

/// `/review` runs a turn that cannot edit, even under `-y`; the next ordinary prompt can.
/// With nothing changed it says so and does not call the model.
#[test]
#[ignore = "needs a pty"]
fn review_cannot_edit_but_the_next_prompt_can() {
    let dir = scratch_dir();
    let workspace = dir.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    gix::init(&workspace).unwrap();
    let file = dir.path().join("script.json");
    let edit = r#"{"path":"a.txt","old_string":"x","new_string":"y"}"#;
    let script = serde_json::json!([
        {"tools": [["e1", "edit", edit]]},
        {"text": "review finished"},
        // an edit needs the file to have been read first
        {"tools": [["r2", "read_file", r#"{"path":"a.txt"}"#]]},
        {"tools": [["e2", "edit", edit]]},
        {"text": "edit finished"}
    ]);
    std::fs::write(&file, script.to_string()).unwrap();
    let mut tui = Tui::start(
        &["chat", "-y", "--mock-script", file.to_str().unwrap()],
        None,
        &workspace,
        dir.path(),
    );
    tui.wait_for("ready", Duration::from_secs(20));
    // nothing changed yet: no turn, no model call
    tui.send(b"/review\r");
    tui.wait_for("nothing to review", Duration::from_secs(10));
    std::fs::write(workspace.join("a.txt"), "x\n").unwrap();
    tui.send(b"/review\r");
    let screen = tui.wait_for("review finished", Duration::from_secs(10));
    // the refused edit is shown as failed
    assert!(screen.contains("edit a.txt \u{2717}"), "{screen}");
    assert_eq!(
        std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
        "x\n"
    );
    tui.wait_idle();
    tui.send(b"now fix it\r");
    tui.wait_for("edit finished", Duration::from_secs(10));
    assert_eq!(
        std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
        "y\n"
    );
    tui.send(&[CTRL_D]);
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();
}

/// One short prompt against a real OpenAI-compatible server.
#[test]
#[ignore = "needs a pty and a live server"]
fn live_one_prompt() {
    let (Some(config), Some(args)) = (
        std::env::var_os("CODEFORME_PTY_LIVE_CONFIG"),
        std::env::var("CODEFORME_PTY_LIVE_ARGS").ok(),
    ) else {
        // An ignored test that returns early counts as passed, so fail loudly instead.
        panic!(
            "live_one_prompt needs a live server: set CODEFORME_PTY_LIVE_CONFIG and \
             CODEFORME_PTY_LIVE_ARGS (the offline suite runs with `--skip live_one_prompt`)"
        );
    };
    let dir = scratch_dir();
    let workspace = dir.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    // ARGS is a whitespace separated list of flags, e.g. `--provider lm --model m`
    let mut chat_args = vec!["chat", "-y"];
    chat_args.extend(args.split_whitespace());
    let mut tui = Tui::start(&chat_args, Some(Path::new(&config)), &workspace, dir.path());
    tui.wait_for("ready", Duration::from_secs(20));
    tui.send(b"Reply with exactly the word: pong");
    tui.send(b"\r");
    let screen = tui.wait_for("ctx ", Duration::from_secs(240));
    println!("{screen}");
    tui.send(&[CTRL_D]);
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();
}

#[test]
#[ignore = "needs a pty"]
fn compact_replaces_older_turns_with_a_marker_and_the_conversation_goes_on() {
    let dir = scratch_dir();
    // long answers, so that a summary of the first turn is shorter than the turn
    let pad = "padding ".repeat(60);
    let script = format!(
        r#"[
  {{"text": "answer-one {pad}"}}, {{"text": "answer-two {pad}"}}, {{"text": "answer-three {pad}"}},
  {{"text": "THE SUMMARY"}}, {{"text": "answer-four"}}
]"#
    );
    let (mut tui, _ws) = start_with_script(dir.path(), &script);
    tui.wait_for("ready", Duration::from_secs(20));

    // nothing to summarize yet, and no model request for finding that out
    tui.send(b"/compact\r");
    tui.wait_for("nothing to compact yet", Duration::from_secs(5));
    for (prompt, answer) in [
        ("p1", "answer-one"),
        ("p2", "answer-two"),
        ("p3", "answer-three"),
    ] {
        tui.send(format!("{prompt}\r").as_bytes());
        tui.wait_for(answer, Duration::from_secs(10));
        tui.wait_idle();
    }
    // the status bar counts the three requests made so far (3 x 120 input tokens)
    tui.wait_for("in 360", Duration::from_secs(5));
    tui.send(b"/compact the parser\r");
    let screen = tui.wait_for("conversation compacted:", Duration::from_secs(10));
    assert!(screen.contains("2 messages summarized"), "{screen}");
    // the summary request is billed like any other (4 x 120), but is not shown as an answer
    let screen = tui.wait_for("in 480", Duration::from_secs(5));
    assert!(!screen.contains("THE SUMMARY"), "{screen}");
    // the conversation goes on
    tui.wait_idle();
    tui.send(b"p4\r");
    tui.wait_for("answer-four", Duration::from_secs(10));
    tui.send(b"/quit\r");
    assert_restored(&tui, "EXIT=0");
    let _ = tui.child.wait();

    // what was saved: the whole history plus one compaction line
    let sessions = dir.path().join("data/codeforme/sessions");
    let id = std::fs::read_dir(sessions)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let saved = std::fs::read_to_string(id.path().join("conversation.jsonl")).unwrap();
    assert_eq!(
        saved
            .lines()
            .filter(|l| l.contains("\"compaction\":{"))
            .count(),
        1
    );
    for kept in ["p1", "answer-one", "p4", "THE SUMMARY"] {
        assert!(saved.contains(kept), "{kept}");
    }
}

/// A throwaway directory below the target directory and not `/tmp`: the agent's sandbox
/// replaces `/tmp` by an empty one, so a script or a config file there would not be found.
fn scratch_dir() -> tempfile::TempDir {
    let base = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("cfm-")
        .tempdir_in(base)
        .unwrap()
}
