//! `codeforme review` end to end: the real binary, a scripted provider (`--mock-script`,
//! which exists because the package enables `test-support` for its own tests) and a throw-away
//! git repository. No network, no terminal.

use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const EXIT_FINDINGS: i32 = 3;
const EXIT_NO_SUMMARY: i32 = 4;

struct Rig {
    dir: tempfile::TempDir,
}

impl Rig {
    /// A fresh repository (no commits) with `files` in it, untracked.
    fn new(files: &[(&str, &str)]) -> Rig {
        let dir = scratch_dir();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        gix::init(dir.path().join("ws")).unwrap();
        let rig = Rig { dir };
        for (path, text) in files {
            std::fs::write(rig.ws().join(path), text).unwrap();
        }
        rig
    }

    fn ws(&self) -> std::path::PathBuf {
        self.dir.path().join("ws")
    }

    /// Write a script whose turns are the given JSON values.
    fn script(&self, turns: &[serde_json::Value]) -> std::path::PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = self.dir.path().join(format!(
            "script{}.json",
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::write(&path, serde_json::to_string(turns).unwrap()).unwrap();
        path
    }

    fn review(&self, script: Option<&Path>, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_codeforme"));
        cmd.arg("review").args(args).current_dir(self.ws());
        if let Some(s) = script {
            cmd.arg("--mock-script").arg(s);
        }
        for (var, sub) in [
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CONFIG_HOME", "config"),
        ] {
            cmd.env(var, self.dir.path().join(sub));
        }
        cmd.env("HOME", self.dir.path());
        cmd.output().expect("run codeforme review")
    }
}

fn review_text(summary: &str) -> serde_json::Value {
    serde_json::json!({"text": format!("Findings: none worth a fight.\n```review-summary\n{summary}\n```\n")})
}

fn code(out: &Output) -> i32 {
    out.status.code().expect("exited normally")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn an_empty_change_is_not_sent_to_the_model() {
    // no script and no provider configured: asking the model would fail
    let rig = Rig::new(&[]);
    let out = rig.review(None, &[]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("nothing to review: no uncommitted changes"),
        "{}",
        text(&out.stdout)
    );
    assert!(!text(&out.stderr).contains("tokens:"));
}

#[test]
fn the_review_is_printed_with_the_cost_line_and_exits_zero_by_default() {
    let rig = Rig::new(&[("a.txt", "x\n")]);
    let script = rig.script(&[review_text(r#"{"blocker":1,"important":0,"nit":2}"#)]);
    let out = rig.review(Some(&script), &[]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("Findings: none worth a fight."));
    assert!(
        text(&out.stderr).contains("tokens: input"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn fail_on_turns_findings_into_exit_codes() {
    let rig = Rig::new(&[("a.txt", "x\n")]);
    let with = |summary: &str| rig.script(&[review_text(summary)]);
    let none = rig.script(&[serde_json::json!({"text": "Looks fine, no block here."})]);
    let mixed = with(r#"{"blocker":0,"important":1,"nit":3}"#);
    let clean = with(r#"{"blocker":0,"important":0,"nit":0}"#);
    let garbled = with(r#"{"blocker":"many"}"#);
    // (script, extra arguments, exit code, text expected on stderr)
    for (script, args, want, stderr) in [
        (&mixed, vec!["--fail-on", "blocker"], 0, ""),
        (
            &mixed,
            vec!["--fail-on", "important"],
            EXIT_FINDINGS,
            "1 finding at or above `important`",
        ),
        (
            &mixed,
            vec!["--fail-on", "nit"],
            EXIT_FINDINGS,
            "4 findings at or above `nit`",
        ),
        (&clean, vec!["--fail-on", "nit"], 0, ""),
        (&none, vec![], 0, ""),
        (
            &none,
            vec!["--fail-on", "blocker"],
            EXIT_NO_SUMMARY,
            "did not end with a `review-summary` block",
        ),
        (
            &garbled,
            vec!["--fail-on", "nit"],
            EXIT_NO_SUMMARY,
            "review-summary",
        ),
    ] {
        let out = rig.review(Some(script), &args);
        assert_eq!(code(&out), want, "{args:?}: {}", text(&out.stderr));
        assert!(
            text(&out.stderr).contains(stderr),
            "{args:?}: {}",
            text(&out.stderr)
        );
    }
}

#[test]
fn the_review_turn_cannot_edit_even_with_yes() {
    let rig = Rig::new(&[("a.txt", "x\n")]);
    let edit = serde_json::json!({"tools": [
        ["t1", "edit", r#"{"path":"a.txt","old_string":"x","new_string":"y"}"#],
        ["t2", "bash", r#"{"command":"echo pwned > b.txt"}"#]
    ]});
    let script = rig.script(&[edit, review_text(r#"{"blocker":0,"important":0,"nit":0}"#)]);
    let out = rig.review(Some(&script), &["--yes", "--json"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert_eq!(
        stdout.matches("this is a review turn").count(),
        2,
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(rig.ws().join("a.txt")).unwrap(),
        "x\n"
    );
    assert!(!rig.ws().join("b.txt").exists());
}

#[test]
fn language_server_tools_need_the_lint_flag_even_with_yes() {
    let rig = Rig::new(&[("a.rs", "fn a() {}\n")]);
    let call = serde_json::json!({"tools": [
        ["t1", "lsp_hover", r#"{"path":"a.rs","line":1,"symbol":"a"}"#],
        ["t2", "lsp_diagnostics", "{}"]
    ]});
    let script = rig.script(&[call, review_text(r#"{"blocker":0,"important":0,"nit":0}"#)]);
    let out = rig.review(Some(&script), &["--yes", "--json"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    for tool in ["lsp_hover", "lsp_diagnostics"] {
        assert!(
            stdout.contains(&format!("{tool} is not available in this review")),
            "{stdout}"
        );
    }
}

#[test]
fn web_tools_ask_in_a_review_so_without_a_terminal_they_are_refused() {
    let rig = Rig::new(&[("a.txt", "x\n")]);
    let call = serde_json::json!({"tools": [
        ["t1", "web_fetch", r#"{"url":"https://example.com/"}"#]
    ]});
    let script = rig.script(&[call, review_text(r#"{"blocker":0,"important":0,"nit":0}"#)]);
    // no --yes and no terminal: nobody can approve the request
    let out = rig.review(Some(&script), &["--json"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("needs the user's approval but no terminal is available"),
        "{stdout}"
    );
}

#[test]
fn lint_needs_the_lint_flag_even_with_yes() {
    let rig = Rig::new(&[("a.txt", "x\n")]);
    let call = serde_json::json!({"tools": [["t1", "lint", "{}"]]});
    let script = || {
        rig.script(&[
            call.clone(),
            review_text(r#"{"blocker":0,"important":0,"nit":0}"#),
        ])
    };
    let out = rig.review(Some(&script()), &["--yes", "--json"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("lint is not available in this review"),
        "{stdout}"
    );
    assert!(!stdout.contains("no linters detected"), "{stdout}");
    assert!(
        text(&out.stderr).contains("lint was skipped"),
        "{}",
        text(&out.stderr)
    );
    // opted in, `--yes` approves it as usual (nothing here for a linter to look at)
    let out = rig.review(Some(&script()), &["--yes", "--lint", "--json"]);
    assert_eq!(code(&out), 0, "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(stdout.contains("no linters detected"), "{stdout}");
    assert!(!text(&out.stderr).contains("lint was skipped"));
}

#[test]
fn a_bad_range_is_an_error() {
    let rig = Rig::new(&[("a.txt", "x\n")]);
    for (arg, want) in [
        ("nope..HEAD", "cannot review `nope..HEAD`"),
        ("a...b", "three-dot ranges are not supported"),
    ] {
        let out = rig.review(None, &[arg]);
        assert_eq!(code(&out), 1, "{arg}");
        assert!(
            text(&out.stderr).contains(want),
            "{arg}: {}",
            text(&out.stderr)
        );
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
