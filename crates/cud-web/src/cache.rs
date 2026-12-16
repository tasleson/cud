//! A bounded on-disk cache of processed pages, keyed by URL and mode.
//!
//! One JSON file per entry, written to a temporary file and renamed into place so a reader
//! never sees half an entry, even across processes. The directory is pruned now and then
//! (on the first write of a process, then every [`PRUNE_EVERY_PUTS`] writes or after
//! about one entry's worth of new bytes): expired entries go first, then the oldest by write
//! time (first in, first out) until it fits. Reads do not refresh an entry: an entry lives
//! for its TTL from the fetch whether it is read or not, so oldest-written is also the one
//! that expires first, and eviction order needs no bookkeeping on the read path.
//!
//! The calls do blocking file work; an async caller runs them on `spawn_blocking`.

use crate::extract::Method;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ENTRY_EXTENSION: &str = "json";
const TEMP_PREFIX: &str = ".tmp-";
/// One entry may use at most this share of the cache, so a single page cannot evict the rest.
const MAX_ENTRY_SHARE: u64 = 4;
/// The directory is scanned after this many writes at the latest.
pub const PRUNE_EVERY_PUTS: u64 = 16;

/// What is kept of a fetched page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The URL asked for and the mode it was processed in; checked on read, since the file
    /// name is only a hash of them.
    pub url: String,
    pub mode: String,
    pub final_url: String,
    pub title: Option<String>,
    pub content_type: String,
    /// How HTML was converted; `None` for text returned as it came.
    pub method: Option<Method>,
    pub text: String,
    /// The body hit the size limit and the text is only its beginning.
    pub body_truncated: bool,
    /// Seconds since the epoch.
    pub fetched_at: u64,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// FNV-1a, 64 bit: stable across Rust versions, unlike the standard hasher.
fn fnv1a(parts: &[&str]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in parts.iter().flat_map(|p| p.bytes().chain([0])) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// What has been written since the directory was last scanned.
#[derive(Debug)]
struct SincePrune {
    puts: AtomicU64,
    bytes: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct DiskCache {
    dir: PathBuf,
    ttl: Duration,
    max_bytes: u64,
    since_prune: Arc<SincePrune>,
}

impl DiskCache {
    pub fn new(dir: PathBuf, ttl: Duration, max_bytes: u64) -> DiskCache {
        DiskCache {
            dir,
            ttl,
            max_bytes,
            // the first write scans, to clear what an earlier run left behind
            since_prune: Arc::new(SincePrune {
                puts: AtomicU64::new(PRUNE_EVERY_PUTS),
                bytes: AtomicU64::new(0),
            }),
        }
    }

    fn path_for(&self, url: &str, mode: &str) -> PathBuf {
        self.dir
            .join(format!("{:016x}.{ENTRY_EXTENSION}", fnv1a(&[url, mode])))
    }

    /// A fresh entry for `url` in `mode`, with its age. A missing, unreadable, expired or
    /// mismatching entry is simply a miss.
    pub fn get(&self, url: &str, mode: &str) -> Option<(Entry, Duration)> {
        let bytes = fs::read(self.path_for(url, mode)).ok()?;
        let entry: Entry = serde_json::from_slice(&bytes).ok()?;
        let age = Duration::from_secs(now_secs().saturating_sub(entry.fetched_at));
        (entry.url == url && entry.mode == mode && age < self.ttl).then_some((entry, age))
    }

    /// Store `entry`. A failure is returned for the log, never for the user: the cache is
    /// an optimisation.
    pub fn put(&self, entry: &Entry) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(entry).map_err(std::io::Error::other)?;
        if bytes.len() as u64 > self.max_bytes / MAX_ENTRY_SHARE {
            return Ok(());
        }
        fs::create_dir_all(&self.dir)?;
        let mut tmp = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .tempfile_in(&self.dir)?;
        tmp.write_all(&bytes)?;
        let path = self.path_for(&entry.url, &entry.mode);
        tmp.persist(&path).map_err(|e| e.error)?;
        let since = &self.since_prune;
        let puts = since.puts.fetch_add(1, Ordering::Relaxed) + 1;
        let bytes =
            since.bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed) + bytes.len() as u64;
        if puts >= PRUNE_EVERY_PUTS || bytes >= self.max_bytes / MAX_ENTRY_SHARE {
            since.puts.store(0, Ordering::Relaxed);
            since.bytes.store(0, Ordering::Relaxed);
            self.prune(&path)?;
        }
        Ok(())
    }

    /// Delete expired entries and stray temporary files, then the oldest entries until the
    /// rest fit in `max_bytes`. The entry just written (`keep`) is never the one to go.
    fn prune(&self, keep: &Path) -> std::io::Result<()> {
        let now = SystemTime::now();
        let mut kept: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        for item in fs::read_dir(&self.dir)? {
            let item = item?;
            let path = item.path();
            let Ok(meta) = item.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let modified = meta.modified().unwrap_or(now);
            let age = now.duration_since(modified).unwrap_or_default();
            let is_entry = path.extension().is_some_and(|e| e == ENTRY_EXTENSION);
            let stray_temp = !is_entry && is_temp(&path);
            if stray_temp && age > self.ttl.max(Duration::from_secs(60))
                || is_entry && age >= self.ttl
            {
                let _ = fs::remove_file(&path);
            } else if is_entry {
                kept.push((modified, meta.len(), path));
            }
        }
        let mut total: u64 = kept.iter().map(|(_, len, _)| len).sum();
        kept.sort();
        for (_, len, path) in kept {
            if total <= self.max_bytes {
                break;
            }
            if path != keep && fs::remove_file(&path).is_ok() {
                total -= len;
            }
        }
        Ok(())
    }
}

fn is_temp(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(TEMP_PREFIX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(url: &str, text: &str) -> Entry {
        Entry {
            url: url.into(),
            mode: "article".into(),
            final_url: url.into(),
            title: Some("T".into()),
            content_type: "text/html".into(),
            method: None,
            text: text.into(),
            body_truncated: false,
            fetched_at: now_secs(),
        }
    }

    fn cache(dir: &tempfile::TempDir, ttl: u64, max: u64) -> DiskCache {
        DiskCache::new(dir.path().join("web"), Duration::from_secs(ttl), max)
    }

    #[test]
    fn put_then_get_round_trips_and_modes_are_separate() {
        let dir = tempfile::tempdir().unwrap();
        let c = cache(&dir, 3600, 1 << 20);
        c.put(&entry("https://a/", "hello")).unwrap();
        let (got, age) = c.get("https://a/", "article").unwrap();
        assert_eq!(got.text, "hello");
        assert!(age < Duration::from_secs(5));
        assert!(c.get("https://a/", "full").is_none());
        assert!(c.get("https://b/", "article").is_none());
    }

    #[test]
    fn an_old_entry_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let c = cache(&dir, 3600, 1 << 20);
        let mut old = entry("https://a/", "x");
        old.fetched_at = now_secs() - 7200;
        c.put(&old).unwrap();
        assert!(c.get("https://a/", "article").is_none());
        // and a zero TTL never serves anything
        let c = cache(&dir, 0, 1 << 20);
        c.put(&entry("https://a/", "x")).unwrap();
        assert!(c.get("https://a/", "article").is_none());
    }

    #[test]
    fn a_corrupt_or_foreign_file_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let c = cache(&dir, 3600, 1 << 20);
        c.put(&entry("https://a/", "x")).unwrap();
        fs::write(c.path_for("https://a/", "article"), b"{not json").unwrap();
        assert!(c.get("https://a/", "article").is_none());
        // a file whose content belongs to another URL (a hash collision) is not served
        let other = entry("https://other/", "y");
        fs::write(
            c.path_for("https://a/", "article"),
            serde_json::to_vec(&other).unwrap(),
        )
        .unwrap();
        assert!(c.get("https://a/", "article").is_none());
    }

    #[test]
    fn the_cache_stays_under_its_size_and_drops_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let body = "x".repeat(1000);
        let c = cache(&dir, 3600, 5000);
        for i in 0..6 {
            c.put(&entry(&format!("https://a/{i}"), &body)).unwrap();
            // distinct modification times, oldest first
            let p = c.path_for(&format!("https://a/{i}"), "article");
            let t = SystemTime::now() - Duration::from_secs(100 - i);
            fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(t)
                .unwrap();
        }
        c.prune(&c.path_for("https://a/5", "article")).unwrap();
        let size: u64 = fs::read_dir(&c.dir)
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum();
        assert!(size <= 5000, "{size}");
        assert!(c.get("https://a/5", "article").is_some(), "newest kept");
        assert!(c.get("https://a/0", "article").is_none(), "oldest dropped");
    }

    #[test]
    fn the_directory_is_scanned_on_the_first_write_and_then_only_now_and_then() {
        let dir = tempfile::tempdir().unwrap();
        let c = cache(&dir, 3600, 1 << 30);
        let stale = c.dir.join("stale.json");
        let make_stale = || {
            fs::create_dir_all(&c.dir).unwrap();
            fs::write(&stale, b"x").unwrap();
            fs::File::options()
                .write(true)
                .open(&stale)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(7200))
                .unwrap();
        };
        make_stale();
        c.put(&entry("https://a/0", "x")).unwrap();
        assert!(!stale.exists(), "the first write scans");
        make_stale();
        for i in 1..PRUNE_EVERY_PUTS {
            c.put(&entry(&format!("https://a/{i}"), "x")).unwrap();
            assert!(stale.exists(), "write {i} does not scan");
        }
        c.put(&entry("https://a/last", "x")).unwrap();
        assert!(
            !stale.exists(),
            "the scan comes after {PRUNE_EVERY_PUTS} writes"
        );
    }

    #[test]
    fn a_burst_of_big_entries_scans_early() {
        let dir = tempfile::tempdir().unwrap();
        // one entry may be a quarter of the cache; a few of them pass the limit long before
        // the write count would trigger a scan
        let (max, quarter) = (5000, 1250);
        let c = cache(&dir, 3600, max);
        c.put(&entry("https://a/first", "x")).unwrap();
        for i in 0..8 {
            c.put(&entry(&format!("https://a/{i}"), &"y".repeat(900)))
                .unwrap();
        }
        let size: u64 = fs::read_dir(&c.dir)
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum();
        assert!(size <= max + 2 * quarter, "{size}");
    }

    #[test]
    fn an_entry_that_would_fill_the_cache_is_not_stored() {
        let dir = tempfile::tempdir().unwrap();
        let c = cache(&dir, 3600, 1000);
        c.put(&entry("https://a/", &"x".repeat(900))).unwrap();
        assert!(c.get("https://a/", "article").is_none());
    }

    #[test]
    fn the_hash_is_stable() {
        // pinned: a change would orphan every cache on disk
        assert_eq!(fnv1a(&["a"]), 0x089b_e207_b544_f1e4); // FNV-1a of "a" and a NUL
        assert_eq!(fnv1a(&[]), 0xcbf2_9ce4_8422_2325);
    }
}
