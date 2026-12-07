//! Persistent usage ledger: one JSON object per line under the XDG data dir.

use crate::cost::{Cost, TokenUsage};
use crate::tracker::RequestRecord;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use time::OffsetDateTime;
use time::macros::format_description;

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
    /// UTC calendar date, `YYYY-MM-DD`.
    pub date: String,
    pub session: String,
    pub provider: String,
    pub model: String,
    pub usage: TokenUsage,
    /// `None` when the model had no known price.
    pub cost: Option<Cost>,
}

/// Today's UTC date as `YYYY-MM-DD`.
pub fn today() -> String {
    format_date(OffsetDateTime::now_utc())
}

fn format_date(t: OffsetDateTime) -> String {
    t.format(format_description!("[year]-[month]-[day]"))
        .expect("static format is valid")
}

impl LedgerEntry {
    pub fn now(session: &str, record: &RequestRecord) -> LedgerEntry {
        let now = OffsetDateTime::now_utc();
        LedgerEntry {
            ts: now.unix_timestamp(),
            date: format_date(now),
            session: session.into(),
            provider: record.provider.clone(),
            model: record.model.clone(),
            usage: record.usage,
            cost: record.cost,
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
            session: "s".into(),
            provider: "p".into(),
            model: model.into(),
            usage: TokenUsage {
                output: out,
                ..Default::default()
            },
            cost: cost.map(Cost),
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
