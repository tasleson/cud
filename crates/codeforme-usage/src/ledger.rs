//! Persistent usage ledger: one JSON object per line under the XDG data dir.

use crate::cost::{Cost, TokenUsage};
use crate::tracker::{RequestKind, RequestRecord};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

const LEDGER_FILE: &str = "usage.jsonl";
const APP_NAME: &str = "codeforme";

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("ledger I/O error at {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("could not serialize ledger entry: {0}")]
    Serialize(#[from] serde_json::Error),
}

/// Default data directory (`$XDG_DATA_HOME/codeforme`).
pub fn default_data_dir() -> Option<PathBuf> {
    ProjectDirs::from("", "", APP_NAME).map(|d| d.data_dir().to_path_buf())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerEntry {
    /// Seconds since the Unix epoch.
    pub ts: i64,
    /// Local calendar date, `YYYY-MM-DD`. Older records stored the UTC date; they keep it.
    pub date: String,
    /// Full RFC 3339 timestamp with UTC offset. Absent in older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    pub session: String,
    pub provider: String,
    pub model: String,
    pub usage: TokenUsage,
    /// `None` when the model had no known price.
    pub cost: Option<Cost>,
    /// What the request was for. Absent (a chat request) in older records, and readers
    /// that predate it ignore the field.
    #[serde(default, skip_serializing_if = "RequestKind::is_chat")]
    pub kind: RequestKind,
}

/// RFC 3339 with the local UTC offset, e.g. `2026-12-07T18:04:30-06:00`.
const RFC3339_LOCAL: &str = "%Y-%m-%dT%H:%M:%S%:z";

/// Today's date in the machine's local time zone, as `YYYY-MM-DD`.
///
/// Days are bucketed by local date because that is what "today" means to the user.
/// Each entry also stores its full RFC 3339 timestamp (with offset), so the data stays
/// unambiguous if the time zone changes.
pub fn today() -> String {
    local_date(&jiff::ZonedDateTime::now())
}

fn local_date(t: &jiff::ZonedDateTime) -> String {
    t.date().to_string()
}

impl LedgerEntry {
    pub fn now(session: &str, record: &RequestRecord) -> LedgerEntry {
        let now = jiff::ZonedDateTime::now();
        LedgerEntry {
            ts: now.timestamp().as_second(),
            date: local_date(&now),
            time: Some(now.strftime(RFC3339_LOCAL).to_string()),
            session: session.into(),
            provider: record.provider.clone(),
            model: record.model.clone(),
            usage: record.usage,
            cost: record.cost,
            kind: record.kind,
        }
    }
}

/// Totals over a set of ledger entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Totals {
    pub requests: u64,
    pub usage: TokenUsage,
    pub cost: Cost,
    pub unpriced_requests: u64,
}

impl Totals {
    fn add(&mut self, e: &LedgerEntry) {
        self.requests += 1;
        self.usage += e.usage;
        match e.cost {
            Some(c) => self.cost += c,
            None => self.unpriced_requests += 1,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Ledger {
    path: PathBuf,
}

impl Ledger {
    pub fn at(path: impl Into<PathBuf>) -> Ledger {
        Ledger { path: path.into() }
    }

    /// Ledger in the default XDG data dir, if one can be determined.
    pub fn default_location() -> Option<Ledger> {
        default_data_dir().map(|d| Ledger::at(d.join(LEDGER_FILE)))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn io_err(&self, source: io::Error) -> LedgerError {
        LedgerError::Io {
            path: self.path.clone(),
            source,
        }
    }

    pub fn append(&self, entry: &LedgerEntry) -> Result<(), LedgerError> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir).map_err(|e| self.io_err(e))?;
        }
        let mut line = serde_json::to_string(entry)?;
        line.push('\n');
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| self.io_err(e))?;
        // Assumption: each entry is a single small `write` on an O_APPEND file, which is
        // atomic on local filesystems, so concurrent codeforme processes do not interleave
        // lines. There is no file locking; network filesystems may not give that guarantee.
        f.write_all(line.as_bytes()).map_err(|e| self.io_err(e))
    }

    /// All entries; a missing file is empty, corrupt lines are skipped with a warning.
    pub fn read_all(&self) -> Result<Vec<LedgerEntry>, LedgerError> {
        let f = match fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(self.io_err(e)),
        };
        let mut out = Vec::new();
        for (n, line) in BufReader::new(f).lines().enumerate() {
            let line = line.map_err(|e| self.io_err(e))?;
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str(&line) {
                Ok(e) => out.push(e),
                Err(e) => tracing::warn!(
                    "{}:{}: skipping bad ledger line: {e}",
                    self.path.display(),
                    n + 1
                ),
            }
        }
        Ok(out)
    }

    /// Totals per `(date)` in ascending date order.
    pub fn daily_totals(&self) -> Result<BTreeMap<String, Totals>, LedgerError> {
        let mut days: BTreeMap<String, Totals> = BTreeMap::new();
        for e in self.read_all()? {
            days.entry(e.date.clone()).or_default().add(&e);
        }
        Ok(days)
    }

    /// Totals per `(date, model)`.
    pub fn totals_by_model(&self) -> Result<BTreeMap<(String, String), Totals>, LedgerError> {
        let mut out: BTreeMap<(String, String), Totals> = BTreeMap::new();
        for e in self.read_all()? {
            out.entry((e.date.clone(), e.model.clone()))
                .or_default()
                .add(&e);
        }
        Ok(out)
    }

    /// Totals of the compaction requests per date (see [`RequestKind::Compaction`]); they
    /// are also part of the totals above.
    pub fn compaction_totals(&self) -> Result<BTreeMap<String, Totals>, LedgerError> {
        self.kind_totals(RequestKind::Compaction)
    }

    /// Totals of the auto-mode classifier requests per date (see
    /// [`RequestKind::Classifier`]); they are also part of the totals above.
    pub fn classifier_totals(&self) -> Result<BTreeMap<String, Totals>, LedgerError> {
        self.kind_totals(RequestKind::Classifier)
    }

    /// Totals of the injection probe requests per date (see
    /// [`RequestKind::InjectionProbe`]); they are also part of the totals above.
    pub fn injection_probe_totals(&self) -> Result<BTreeMap<String, Totals>, LedgerError> {
        self.kind_totals(RequestKind::InjectionProbe)
    }

    /// Totals of the requests made by evaluation runs per date (see [`RequestKind::Eval`]);
    /// they are also part of the totals above.
    pub fn eval_totals(&self) -> Result<BTreeMap<String, Totals>, LedgerError> {
        self.kind_totals(RequestKind::Eval)
    }

    fn kind_totals(&self, kind: RequestKind) -> Result<BTreeMap<String, Totals>, LedgerError> {
        let mut days: BTreeMap<String, Totals> = BTreeMap::new();
        for e in self.read_all()?.into_iter().filter(|e| e.kind == kind) {
            days.entry(e.date.clone()).or_default().add(&e);
        }
        Ok(days)
    }

    pub fn today_total(&self) -> Result<Totals, LedgerError> {
        Ok(self.daily_totals()?.remove(&today()).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(date: &str, model: &str, out: u64, cost: Option<u64>) -> LedgerEntry {
        LedgerEntry {
            ts: 0,
            date: date.into(),
            time: None,
            session: "s".into(),
            provider: "p".into(),
            model: model.into(),
            usage: TokenUsage {
                output: out,
                ..Default::default()
            },
            cost: cost.map(Cost),
            kind: RequestKind::Chat,
        }
    }

    #[test]
    fn roundtrip_and_daily_totals() {
        let dir = tempfile::tempdir().unwrap();
        let l = Ledger::at(dir.path().join("sub/usage.jsonl"));
        assert!(l.read_all().unwrap().is_empty());
        l.append(&entry("2026-01-01", "a", 10, Some(100))).unwrap();
        l.append(&entry("2026-01-01", "b", 5, None)).unwrap();
        l.append(&entry("2026-01-02", "a", 1, Some(7))).unwrap();
        let days = l.daily_totals().unwrap();
        let d1 = &days["2026-01-01"];
        assert_eq!(
            (d1.requests, d1.usage.output, d1.cost, d1.unpriced_requests),
            (2, 15, Cost(100), 1)
        );
        assert_eq!(days["2026-01-02"].cost, Cost(7));
        assert_eq!(l.totals_by_model().unwrap().len(), 3);
    }

    #[test]
    fn old_records_without_new_fields_still_parse() {
        // Written before `time` and `usage.estimated` existed.
        let old = r#"{"ts":1,"date":"2026-01-01","session":"s","provider":"p","model":"m","usage":{"input":1,"cache_write_5m":0,"cache_write_1h":0,"cache_read":0,"output":2},"cost":5}"#;
        let e: LedgerEntry = serde_json::from_str(old).unwrap();
        assert_eq!(
            (e.date.as_str(), e.time, e.usage.estimated),
            ("2026-01-01", None, false)
        );
    }

    #[test]
    fn compaction_requests_are_tagged_and_counted_apart() {
        let dir = tempfile::tempdir().unwrap();
        let l = Ledger::at(dir.path().join("u.jsonl"));
        l.append(&entry("2026-01-01", "a", 10, Some(100))).unwrap();
        l.append(&LedgerEntry {
            kind: RequestKind::Compaction,
            ..entry("2026-01-01", "a", 4, Some(40))
        })
        .unwrap();
        // a chat entry has no `kind` on disk, a compaction one says so
        let text = fs::read_to_string(l.path()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(!lines[0].contains("kind"), "{}", lines[0]);
        assert!(lines[1].contains(r#""kind":"compaction""#), "{}", lines[1]);
        // everything is in the ordinary totals, and the compaction part is also known
        let all = &l.daily_totals().unwrap()["2026-01-01"];
        assert_eq!(
            (all.requests, all.usage.output, all.cost),
            (2, 14, Cost(140))
        );
        let c = &l.compaction_totals().unwrap()["2026-01-01"];
        assert_eq!((c.requests, c.usage.output, c.cost), (1, 4, Cost(40)));
        let back = l.read_all().unwrap();
        assert_eq!(back[1].kind, RequestKind::Compaction);
        assert_eq!(back[0].kind, RequestKind::Chat);
    }

    #[test]
    fn classifier_requests_are_tagged_and_counted_apart() {
        let dir = tempfile::tempdir().unwrap();
        let l = Ledger::at(dir.path().join("u.jsonl"));
        l.append(&entry("2026-01-01", "a", 10, Some(100))).unwrap();
        l.append(&LedgerEntry {
            kind: RequestKind::Classifier,
            ..entry("2026-01-01", "a", 3, Some(30))
        })
        .unwrap();
        let text = fs::read_to_string(l.path()).unwrap();
        assert!(
            text.lines()
                .nth(1)
                .unwrap()
                .contains(r#""kind":"classifier""#)
        );
        let c = &l.classifier_totals().unwrap()["2026-01-01"];
        assert_eq!((c.requests, c.usage.output, c.cost), (1, 3, Cost(30)));
        assert!(l.compaction_totals().unwrap().is_empty());
        assert_eq!(l.daily_totals().unwrap()["2026-01-01"].requests, 2);
    }

    #[test]
    fn eval_requests_are_tagged_and_counted_apart() {
        let dir = tempfile::tempdir().unwrap();
        let l = Ledger::at(dir.path().join("u.jsonl"));
        l.append(&LedgerEntry {
            kind: RequestKind::Eval,
            ..entry("2026-01-01", "a", 4, Some(40))
        })
        .unwrap();
        let text = fs::read_to_string(l.path()).unwrap();
        assert!(text.contains(r#""kind":"eval""#), "{text}");
        let e = &l.eval_totals().unwrap()["2026-01-01"];
        assert_eq!((e.requests, e.usage.output, e.cost), (1, 4, Cost(40)));
        assert!(l.classifier_totals().unwrap().is_empty());
    }

    #[test]
    fn injection_probe_requests_are_tagged_and_counted_apart() {
        let dir = tempfile::tempdir().unwrap();
        let l = Ledger::at(dir.path().join("u.jsonl"));
        l.append(&entry("2026-01-01", "a", 10, Some(100))).unwrap();
        l.append(&LedgerEntry {
            kind: RequestKind::InjectionProbe,
            ..entry("2026-01-01", "a", 2, Some(20))
        })
        .unwrap();
        let text = fs::read_to_string(l.path()).unwrap();
        assert!(
            text.lines()
                .nth(1)
                .unwrap()
                .contains(r#""kind":"injection_probe""#)
        );
        let p = &l.injection_probe_totals().unwrap()["2026-01-01"];
        assert_eq!((p.requests, p.usage.output, p.cost), (1, 2, Cost(20)));
        assert!(l.classifier_totals().unwrap().is_empty());
        assert_eq!(l.daily_totals().unwrap()["2026-01-01"].requests, 2);
    }

    #[test]
    fn new_entries_carry_local_date_and_offset_timestamp() {
        let record = RequestRecord {
            provider: "p".into(),
            model: "m".into(),
            usage: TokenUsage::default(),
            cost: None,
            kind: RequestKind::Chat,
        };
        let e = LedgerEntry::now("s", &record);
        let time = e.time.unwrap();
        // 2026-12-07T18:04:30-06:00 / +00:00: date part must equal the stored local date.
        assert!(time.starts_with(&e.date), "{time} vs {}", e.date);
        let tz = &time[time.len() - 6..];
        assert!(
            matches!(tz.as_bytes()[0], b'+' | b'-') && tz.as_bytes()[3] == b':',
            "{time}"
        );
        assert_eq!(e.date, today());
    }

    #[test]
    fn corrupt_lines_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let l = Ledger::at(dir.path().join("u.jsonl"));
        l.append(&entry("2026-01-01", "a", 1, Some(1))).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(l.path())
            .unwrap()
            .write_all(b"not json\n")
            .unwrap();
        l.append(&entry("2026-01-01", "a", 1, Some(1))).unwrap();
        assert_eq!(l.read_all().unwrap().len(), 2);
    }

    #[test]
    fn today_total_counts_only_today() {
        let dir = tempfile::tempdir().unwrap();
        let l = Ledger::at(dir.path().join("u.jsonl"));
        l.append(&entry("1999-01-01", "a", 1, Some(1))).unwrap();
        l.append(&entry(&today(), "a", 2, Some(5))).unwrap();
        assert_eq!(l.today_total().unwrap().cost, Cost(5));
    }
}
