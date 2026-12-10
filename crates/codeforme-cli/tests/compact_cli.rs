//! Context compaction in a headless `codeforme run`: the real binary and a scripted provider
//! (`--mock-script`). The scripted model has a 200 token window, so the system prompt alone
//! is past the threshold and a long enough conversation compacts before the next request.

use std::path::PathBuf;
use std::process::{Command, Output};

const WINDOW_CONFIG: &str =
    "compact_threshold_pct = 50\n[models.\"claude-opus-5-5\"]\ncontext_window = 200\n";

struct Rig {
    dir: tempfile::TempDir,
}

impl Rig {
    fn new(config: &str) -> Rig {
        let dir = scratch_dir();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        let cfg = dir.path().join("config/codeforme");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("config.toml"), config).unwrap();
        Rig { dir }
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data/codeforme")
    }

    /// One turn of the conversation: `run -p prompt` (continuing the session, once there is
    /// one), answered by `script`.
    fn run(&self, prompt: &str, script: &[&str], extra: &[&str]) -> Output {
        let path = self.dir.path().join("script.json");
        let turns: Vec<_> = script
            .iter()
            .map(|t| serde_json::json!({ "text": t }))
            .collect();
        std::fs::write(&path, serde_json::to_string(&turns).unwrap()).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_codeforme"));
        cmd.args(["run", "-p", prompt]);
        if self.data().join("sessions").exists() {
            cmd.arg("--continue");
        }
        cmd.args(extra)
            .arg("--mock-script")
            .arg(&path)
            .current_dir(self.dir.path().join("ws"));
        for (var, sub) in [
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CONFIG_HOME", "config"),
        ] {
            cmd.env(var, self.dir.path().join(sub));
        }
        cmd.env("HOME", self.dir.path());
        cmd.output().expect("run codeforme")
    }

    fn conversation(&self) -> String {
        let sessions = self.data().join("sessions");
        let id = std::fs::read_dir(&sessions)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::read_to_string(id.join("conversation.jsonl")).unwrap()
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn ok(out: &Output) -> (String, String) {
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    (text(&out.stdout), text(&out.stderr))
}

fn ledger(rig: &Rig) -> String {
    std::fs::read_to_string(rig.data().join("usage.jsonl")).unwrap()
}

/// A prompt or answer long enough that a summary of it is shorter.
fn long(word: &str) -> String {
    format!("{word} {}", "padding ".repeat(60))
}

/// Two quiet exchanges: too short to compact, so nothing is said and nothing is asked.
fn two_exchanges(rig: &Rig) {
    for (prompt, answer) in [("first", long("a1")), ("second", long("a2"))] {
        let (stdout, stderr) = ok(&rig.run(prompt, &[&answer], &[]));
        assert_eq!(stdout.trim(), answer.trim());
        assert!(!stderr.contains("compact"), "{stderr}");
    }
}

#[test]
fn a_long_conversation_compacts_before_the_next_request_and_is_accounted() {
    let rig = Rig::new(WINDOW_CONFIG);
    two_exchanges(&rig);
    // the third prompt finds the window full: the first scripted turn is the summary
    let (stdout, stderr) = ok(&rig.run("third", &["THE SUMMARY", "a3"], &[]));
    assert_eq!(stdout.trim(), "a3", "the summary is not shown as an answer");
    assert!(stderr.contains("[compacted] ~"), "{stderr}");
    assert!(stderr.contains("2 messages summarized"), "{stderr}");

    // the file keeps the whole history and adds one compaction line
    let conv = rig.conversation();
    assert_eq!(
        conv.lines()
            .filter(|l| l.contains("\"compaction\":{"))
            .count(),
        1
    );
    for kept in ["first", "second", "third", "a1", "a2", "a3", "THE SUMMARY"] {
        assert!(conv.contains(kept), "{kept}");
    }

    // billed as a request of its own, tagged
    let ledger = ledger(&rig);
    assert_eq!(ledger.lines().count(), 4, "{ledger}");
    assert_eq!(
        ledger
            .lines()
            .filter(|l| l.contains("\"kind\":\"compaction\""))
            .count(),
        1
    );
    // and the run's summary line counts all of its requests (two here: summary and answer)
    let usage = Command::new(env!("CARGO_BIN_EXE_codeforme"))
        .args(["usage", "--all"])
        .env("XDG_DATA_HOME", rig.dir.path().join("data"))
        .env("XDG_CONFIG_HOME", rig.dir.path().join("config"))
        .env("HOME", rig.dir.path())
        .output()
        .unwrap();
    let (usage, _) = ok(&usage);
    assert!(usage.contains("of which compaction"), "{usage}");

    // the next run resumes the compacted conversation from the file and goes on (it
    // compacts again, the window being tiny)
    let (stdout, _) = ok(&rig.run("fourth", &["SUMMARY TWO", "a4"], &[]));
    assert_eq!(stdout.trim(), "a4");
}

#[test]
fn turning_it_off_in_the_config_keeps_every_turn() {
    let rig = Rig::new(&format!("auto_compact = false\n{WINDOW_CONFIG}"));
    two_exchanges(&rig);
    let (stdout, stderr) = ok(&rig.run("third", &["a3"], &[]));
    assert_eq!(stdout.trim(), "a3");
    assert!(!stderr.contains("compact"), "{stderr}");
    assert!(!rig.conversation().contains("\"compaction\":{"));
    assert!(!ledger(&rig).contains("compaction"));
}

#[test]
fn a_failed_summary_is_reported_and_the_answer_still_comes() {
    let rig = Rig::new(WINDOW_CONFIG);
    two_exchanges(&rig);
    // an empty summary, then the answer
    let (stdout, stderr) = ok(&rig.run("third", &["  ", "a3"], &[]));
    assert_eq!(stdout.trim(), "a3");
    assert!(
        stderr.contains("could not compact the conversation: the model returned an empty summary"),
        "{stderr}"
    );
    assert!(!rig.conversation().contains("\"compaction\":{"));
    // the request was billed all the same
    assert!(ledger(&rig).contains("\"kind\":\"compaction\""));
}

#[test]
fn bad_compaction_settings_are_refused_with_the_key_name() {
    for (config, key) in [
        ("compact_threshold_pct = 150", "compact_threshold_pct"),
        ("compact_keep_turns = 0", "compact_keep_turns"),
    ] {
        let rig = Rig::new(config);
        let out = rig.run("hi", &["x"], &[]);
        assert_ne!(out.status.code(), Some(0));
        assert!(text(&out.stderr).contains(key), "{}", text(&out.stderr));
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
