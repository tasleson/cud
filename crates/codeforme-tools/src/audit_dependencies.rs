//! `audit_dependencies`: check `Cargo.lock` against the RustSec advisory database.
//!
//! The matching is done by the `rustsec` crate with its `git` feature off: that feature
//! would bring a second `gix` and an HTTP stack of its own. The database is instead the
//! GitHub archive of `rustsec/advisory-db`, downloaded with `reqwest`, unpacked into the
//! user's cache directory and reused for [`CACHE_TTL`].

use crate::limits::cap_output;
use crate::path::resolve_in_workspace;
use crate::walk::{Target, shown};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput, plural};
use directories::ProjectDirs;
use rustsec::advisory::{Informational, Severity};
use rustsec::database::Database;
use rustsec::report::{Report, Settings};
use rustsec::{Lockfile, Vulnerability, Warning, WarningKind};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Where the advisory database comes from: the main branch as a tarball.
pub const ADVISORY_DB_URL: &str =
    "https://github.com/rustsec/advisory-db/archive/refs/heads/main.tar.gz";
/// A downloaded database is used without asking the network for this long.
pub const CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Largest download accepted (the archive is a few MiB).
const MAX_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Largest unpacked size accepted, a guard against decompression bombs.
const MAX_UNPACKED_BYTES: u64 = 256 * 1024 * 1024;
/// Largest advisory file accepted.
const MAX_ADVISORY_BYTES: u64 = 1024 * 1024;
/// Whole request time limit, redirects included.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// `Cargo.lock` files larger than this are not parsed.
const MAX_LOCKFILE_BYTES: u64 = 16 * 1024 * 1024;
const LOCKFILE: &str = "Cargo.lock";
const APP_NAME: &str = "codeforme";
/// The unpacked database, inside the cache directory.
const DB_DIR: &str = "advisory-db";
/// Written last into the unpacked database: seconds since the epoch of the download.
const FETCHED_MARKER: &str = ".fetched-at";
/// Prefixes of the temporary directories an install makes next to the database.
const STAGING_PREFIX: &str = ".staging-";
const OLD_PREFIX: &str = ".old-";
/// Leftovers of a crashed install older than this are swept away.
const LEFTOVER_AGE: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: Option<String>,
    #[serde(default)]
    refresh: bool,
}

/// Source of the advisory database archive; a trait so tests need no network.
#[async_trait]
pub(crate) trait AdvisoryFetcher: Send + Sync {
    /// The database as a gzipped tarball of at most [`MAX_DOWNLOAD_BYTES`].
    async fn fetch(&self) -> Result<Vec<u8>, String>;
}

struct HttpFetcher;

#[async_trait]
impl AdvisoryFetcher for HttpFetcher {
    async fn fetch(&self) -> Result<Vec<u8>, String> {
        let client = reqwest::Client::builder()
            .timeout(DOWNLOAD_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(APP_NAME)
            .build()
            .map_err(|e| format!("cannot set up the HTTP client: {e}"))?;
        let mut response = client
            .get(ADVISORY_DB_URL)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("download of {ADVISORY_DB_URL} failed: {e}"))?;
        if response
            .content_length()
            .is_some_and(|n| n > MAX_DOWNLOAD_BYTES as u64)
        {
            return Err(too_big_message());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("download of {ADVISORY_DB_URL} failed: {e}"))?
        {
            if body.len() + chunk.len() > MAX_DOWNLOAD_BYTES {
                return Err(too_big_message());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

fn too_big_message() -> String {
    format!(
        "the advisory database download is larger than {} MiB; refusing it",
        MAX_DOWNLOAD_BYTES >> 20
    )
}

pub struct AuditDependencies {
    /// The directory holding the unpacked database; `None` uses the user's cache directory.
    cache_dir: Option<PathBuf>,
    fetcher: Arc<dyn AdvisoryFetcher>,
    ttl: Duration,
    /// Concurrent calls in one turn share one download.
    fetching: tokio::sync::Mutex<()>,
}

impl Default for AuditDependencies {
    fn default() -> Self {
        AuditDependencies {
            cache_dir: None,
            fetcher: Arc::new(HttpFetcher),
            ttl: CACHE_TTL,
            fetching: tokio::sync::Mutex::new(()),
        }
    }
}

impl AuditDependencies {
    #[cfg(test)]
    fn with_parts(cache_dir: PathBuf, fetcher: Arc<dyn AdvisoryFetcher>, ttl: Duration) -> Self {
        AuditDependencies {
            cache_dir: Some(cache_dir),
            fetcher,
            ttl,
            fetching: tokio::sync::Mutex::new(()),
        }
    }

    fn cache_root(&self) -> Result<PathBuf, ToolError> {
        match &self.cache_dir {
            Some(dir) => Ok(dir.clone()),
            None => ProjectDirs::from("", "", APP_NAME)
                .map(|d| d.cache_dir().to_path_buf())
                .ok_or_else(|| ToolError::Failed("no cache directory is available".into())),
        }
    }
}

#[async_trait]
impl Tool for AuditDependencies {
    fn name(&self) -> &str {
        "audit_dependencies"
    }

    fn description(&self) -> &str {
        "Check the Rust dependencies in Cargo.lock for known vulnerabilities against the RustSec advisory \
         database. Reports each vulnerable crate and version with the advisory id, title, CVSS severity \
         and the patched versions, then, separately and compactly, unmaintained, unsound and notice \
         advisories. Yanked crates are not reported. The database (rustsec/advisory-db on GitHub) is \
         downloaded to a local cache and reused for 24 hours, so this needs network access, which the \
         user is asked to approve. If the download fails the cached copy is used and its age is stated."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "A Cargo.lock file, or the directory containing it, relative to the workspace root (default: the root)."},
                "refresh": {"type": "boolean", "description": "Download the advisory database even if the cached copy is recent."}
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        let target = Target::resolve(ctx, input.path.as_deref())?;
        let lock_path = locate_lockfile(&target)?;
        let lockfile = tokio::task::spawn_blocking(move || load_lockfile(&lock_path))
            .await
            .map_err(|e| ToolError::Failed(format!("lockfile task failed: {e}")))??;
        let cache = self.cache_root()?;
        let (db_dir, source) = {
            let _one_download = self.fetching.lock().await;
            ensure_database(
                &cache,
                self.fetcher.as_ref(),
                input.refresh,
                SystemTime::now(),
                self.ttl,
            )
            .await?
        };
        tokio::task::spawn_blocking(move || {
            let db = Database::open(&db_dir).map_err(|e| {
                ToolError::Failed(format!(
                    "the cached advisory database at {} is unreadable ({e}); call again with refresh=true",
                    db_dir.display()
                ))
            })?;
            Ok(render(&audit(&db, &lockfile), &source, db.iter().count()))
        })
        .await
        .map_err(|e| ToolError::Failed(format!("audit task failed: {e}")))?
        .map(|text| ToolOutput::text(cap_output(text, "narrow the audit with path") + &target.vis.note()))
    }
}

/// The `Cargo.lock` to read: the file itself, or the one in the directory. Checked
/// against the workspace and the deny rules as the file, not just as the directory.
fn locate_lockfile(target: &Target) -> Result<PathBuf, ToolError> {
    let candidate = if target.base.is_dir() {
        target.base.join(LOCKFILE)
    } else {
        target.base.clone()
    };
    let rel = shown(&target.root, &candidate);
    let lock = resolve_in_workspace(&target.root, &rel)?;
    target.vis.check_request(&rel, &lock)?;
    if !lock.is_file() {
        return Err(ToolError::InvalidInput(format!("{rel} is not a file")));
    }
    Ok(lock)
}

fn load_lockfile(path: &Path) -> Result<Lockfile, ToolError> {
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if size > MAX_LOCKFILE_BYTES {
        return Err(ToolError::InvalidInput(format!(
            "{} is {} MiB; refusing to parse a lockfile over {} MiB",
            path.display(),
            size >> 20,
            MAX_LOCKFILE_BYTES >> 20
        )));
    }
    Lockfile::load(path)
        .map_err(|e| ToolError::InvalidInput(format!("cannot parse {}: {e}", path.display())))
}

// ---- the cached database ----

/// Where the advisory database in use came from.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// A cached copy that is within the TTL.
    Cached(Duration),
    Downloaded,
    /// The download failed and a copy past its TTL (or a forced refresh) was used instead.
    StaleCache {
        age: Duration,
        error: String,
    },
}

/// The age of the cached database, or `None` when there is none.
pub(crate) fn cache_age(cache_root: &Path, now: SystemTime) -> Option<Duration> {
    let marker = std::fs::read_to_string(cache_root.join(DB_DIR).join(FETCHED_MARKER)).ok()?;
    let fetched = UNIX_EPOCH + Duration::from_secs(marker.trim().parse().ok()?);
    // a clock set back makes the copy look new, not infinitely old
    Some(now.duration_since(fetched).unwrap_or_default())
}

/// The directory of a usable database and where it came from: the cache when it is fresh
/// (and `refresh` is off), else a download, else a stale cache with the reason.
pub(crate) async fn ensure_database(
    cache_root: &Path,
    fetcher: &dyn AdvisoryFetcher,
    refresh: bool,
    now: SystemTime,
    ttl: Duration,
) -> Result<(PathBuf, Source), ToolError> {
    let live = cache_root.join(DB_DIR);
    let age = cache_age(cache_root, now);
    if let Some(age) = age
        && !refresh
        && age < ttl
    {
        return Ok((live, Source::Cached(age)));
    }
    let downloaded = match fetcher.fetch().await {
        Ok(archive) => {
            let root = cache_root.to_path_buf();
            tokio::task::spawn_blocking(move || install(&archive, &root, now))
                .await
                .map_err(|e| format!("install task failed: {e}"))
                .and_then(|r| r)
        }
        Err(e) => Err(e),
    };
    match (downloaded, age) {
        (Ok(()), _) => Ok((live, Source::Downloaded)),
        (Err(error), Some(age)) => Ok((live, Source::StaleCache { age, error })),
        (Err(error), None) => Err(ToolError::Failed(format!(
            "cannot get the RustSec advisory database and there is no cached copy: {error}. \
             Check the network connection and try again"
        ))),
    }
}

/// Unpack the advisory archive into a staging directory and swap it in for the live
/// database, so an interrupted install never leaves a partial one. Only
/// `<top>/crates/<name>/<file>.md` entries are read, whatever else the archive holds, and
/// every path is rebuilt from validated components.
pub(crate) fn install(archive: &[u8], cache_root: &Path, now: SystemTime) -> Result<(), String> {
    let io = |what: &str| {
        let what = what.to_string();
        move |e: std::io::Error| format!("{what}: {e}")
    };
    std::fs::create_dir_all(cache_root).map_err(io("cannot create the cache directory"))?;
    sweep_leftovers(cache_root, now);
    let staging = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempdir_in(cache_root)
        .map_err(io("cannot create a staging directory"))?;

    let unpacked = flate2::read::GzDecoder::new(archive).take(MAX_UNPACKED_BYTES);
    let mut tar = tar::Archive::new(unpacked);
    let corrupt = |e: std::io::Error| {
        format!(
            "the advisory archive is corrupt or over {} MiB unpacked: {e}",
            MAX_UNPACKED_BYTES >> 20
        )
    };
    let mut advisories = 0usize;
    for entry in tar.entries().map_err(corrupt)? {
        let mut entry = entry.map_err(corrupt)?;
        if !entry.header().entry_type().is_file() || entry.size() > MAX_ADVISORY_BYTES {
            continue;
        }
        let path = entry.path().map_err(corrupt)?.into_owned();
        let Some((name, file)) = advisory_entry(&path) else {
            continue;
        };
        let dir = staging.path().join("crates").join(name);
        std::fs::create_dir_all(&dir).map_err(io("cannot write an advisory"))?;
        let mut out =
            std::fs::File::create(dir.join(file)).map_err(io("cannot write an advisory"))?;
        std::io::copy(&mut entry, &mut out).map_err(corrupt)?;
        advisories += 1;
    }
    if advisories == 0 {
        return Err("the downloaded archive contains no advisories".into());
    }
    let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    std::fs::write(staging.path().join(FETCHED_MARKER), secs.to_string())
        .map_err(io("cannot write the cache marker"))?;

    let live = cache_root.join(DB_DIR);
    let old = cache_root.join(format!("{OLD_PREFIX}{}", std::process::id()));
    let staged = staging.keep();
    // a crash between the two renames leaves no database, which the next run downloads again
    let had_old = std::fs::rename(&live, &old).is_ok();
    let swapped = std::fs::rename(&staged, &live);
    if had_old {
        let _ = std::fs::remove_dir_all(&old);
    }
    match swapped {
        Ok(()) => Ok(()),
        // another process installed at the same moment; its copy is as good
        Err(_) if live.join(FETCHED_MARKER).is_file() => {
            let _ = std::fs::remove_dir_all(&staged);
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&staged);
            Err(format!("cannot move the advisory database into place: {e}"))
        }
    }
}

/// `(crate name, file name)` of an archive path `<top>/crates/<name>/<file>.md`.
fn advisory_entry(path: &Path) -> Option<(&str, &str)> {
    let mut parts = path.components().map(|c| match c {
        Component::Normal(s) => s.to_str(),
        _ => None,
    });
    let _top = parts.next()??;
    if parts.next()?? != "crates" {
        return None;
    }
    let name = parts.next()??;
    let file = parts.next()??;
    let plain = |s: &str| !s.is_empty() && !s.starts_with('.');
    (parts.next().is_none() && plain(name) && plain(file) && file.ends_with(".md"))
        .then_some((name, file))
}

/// Remove staging and backup directories a crashed install left behind.
fn sweep_leftovers(cache_root: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(cache_root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with(STAGING_PREFIX) || name.starts_with(OLD_PREFIX)) {
            continue;
        }
        let old_enough = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > LEFTOVER_AGE);
        if old_enough {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

// ---- matching and output ----

/// Informational advisories worth a warning.
const WARNED: [Informational; 3] = [
    Informational::Notice,
    Informational::Unmaintained,
    Informational::Unsound,
];

struct Audit {
    packages: usize,
    vulnerabilities: Vec<Vulnerability>,
    warnings: Vec<Warning>,
}

fn audit(db: &Database, lockfile: &Lockfile) -> Audit {
    let settings = Settings {
        informational_warnings: WARNED.to_vec(),
        ..Settings::default()
    };
    let report = Report::generate(db, lockfile, &settings);
    let mut vulnerabilities = report.vulnerabilities.list;
    vulnerabilities.sort_by(|a, b| {
        let sev = |v: &Vulnerability| v.advisory.cvss.as_ref().map(|c| c.severity());
        sev(b)
            .cmp(&sev(a))
            .then_with(|| a.package.name.cmp(&b.package.name))
            .then_with(|| a.advisory.id.cmp(&b.advisory.id))
    });
    let mut warnings: Vec<Warning> = report.warnings.into_values().flatten().collect();
    warnings.sort_by(|a, b| {
        (a.kind, &a.package.name, &a.package.version).cmp(&(
            b.kind,
            &b.package.name,
            &b.package.version,
        ))
    });
    Audit {
        packages: lockfile.packages.len(),
        vulnerabilities,
        warnings,
    }
}

/// `3 hours`, `2 days`: coarse, for how old the cache is.
pub(crate) fn format_age(age: Duration) -> String {
    let (n, unit) = match age.as_secs() {
        s if s < 60 => return "under a minute".into(),
        s if s < 3600 => (s / 60, "minute"),
        s if s < 86_400 => (s / 3600, "hour"),
        s => (s / 86_400, "day"),
    };
    format!("{n} {unit}{}", plural(n as usize))
}

fn patched(v: &Vulnerability) -> String {
    let reqs: Vec<String> = v.versions.patched().iter().map(|r| r.to_string()).collect();
    if reqs.is_empty() {
        "none".into()
    } else {
        reqs.join(" or ")
    }
}

fn severity_label(v: &Vulnerability) -> String {
    match &v.advisory.cvss {
        Some(c) if c.severity() != Severity::None => {
            format!("{} {:.1}", c.severity().as_str().to_lowercase(), c.score())
        }
        Some(c) => format!("none {:.1}", c.score()),
        None => "severity unknown".into(),
    }
}

fn kind_label(kind: WarningKind) -> &'static str {
    match kind {
        WarningKind::Notice => "notice",
        WarningKind::Unmaintained => "unmaintained",
        WarningKind::Unsound => "unsound",
        WarningKind::Yanked => "yanked",
        _ => "other",
    }
}

fn render(audit: &Audit, source: &Source, advisories: usize) -> String {
    let mut out = match source {
        Source::Cached(age) => format!(
            "RustSec advisory database: cached copy, {} old, {advisories} advisories\n",
            format_age(*age)
        ),
        Source::Downloaded => {
            format!("RustSec advisory database: downloaded just now, {advisories} advisories\n")
        }
        Source::StaleCache { age, error } => format!(
            "WARNING: could not refresh the RustSec advisory database ({error}); \
             using the cached copy, which is {} old\n",
            format_age(*age)
        ),
    };
    let n = audit.vulnerabilities.len();
    out.push_str(&format!(
        "checked {} package{} in {LOCKFILE}: {n} vulnerabilit{}\n",
        audit.packages,
        plural(audit.packages),
        if n == 1 { "y" } else { "ies" },
    ));
    for v in &audit.vulnerabilities {
        out.push_str(&format!(
            "\n{} {} {}  [{}]  {}\n  patched: {}\n",
            v.advisory.id,
            v.package.name,
            v.package.version,
            severity_label(v),
            v.advisory.title,
            patched(v),
        ));
    }
    if !audit.warnings.is_empty() {
        out.push_str(&format!(
            "\ninformational advisories ({}): not vulnerabilities, but worth knowing\n",
            audit.warnings.len()
        ));
        for w in &audit.warnings {
            let (id, title) = w.advisory.as_ref().map_or(("-".to_string(), ""), |a| {
                (a.id.to_string(), a.title.as_str())
            });
            out.push_str(&format!(
                "  {} {} {}  {id}  {title}\n",
                kind_label(w.kind),
                w.package.name,
                w.package.version,
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const HOUR: Duration = Duration::from_secs(3600);
    fn t0() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    fn at(offset: Duration) -> SystemTime {
        t0() + offset
    }

    /// An advisory file in the RustSec markdown format.
    fn advisory(id: &str, package: &str, extra: &str, patched: &str, title: &str) -> String {
        format!(
            "```toml\n[advisory]\nid = \"{id}\"\npackage = \"{package}\"\ndate = \"2099-01-01\"\n\
             {extra}\n[versions]\npatched = [{patched}]\n```\n\n# {title}\n\nSomething is wrong.\n"
        )
    }

    const HIGH: &str = "cvss = \"CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:N/I:N/A:H\"";
    const CRITICAL: &str = "cvss = \"CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H\"";

    fn db_files() -> Vec<(String, String)> {
        let entries = [
            (
                "fake-high",
                advisory(
                    "RUSTSEC-2099-0001",
                    "fake-high",
                    HIGH,
                    "\">=1.2.0\"",
                    "Fake high severity bug",
                ),
            ),
            (
                "fake-critical",
                advisory(
                    "RUSTSEC-2099-0002",
                    "fake-critical",
                    CRITICAL,
                    "\">=3.0.0\", \"^2.5.0\"",
                    "Fake critical bug",
                ),
            ),
            (
                "fake-nosev",
                advisory(
                    "RUSTSEC-2099-0003",
                    "fake-nosev",
                    "",
                    "",
                    "Fake bug without a score",
                ),
            ),
            (
                "fake-fixed",
                advisory(
                    "RUSTSEC-2099-0004",
                    "fake-fixed",
                    HIGH,
                    "\">=1.0.0\"",
                    "Fixed long ago",
                ),
            ),
            (
                "fake-old",
                advisory(
                    "RUSTSEC-2099-0005",
                    "fake-old",
                    "informational = \"unmaintained\"",
                    "",
                    "Fake crate is unmaintained",
                ),
            ),
            (
                "fake-unsound",
                advisory(
                    "RUSTSEC-2099-0006",
                    "fake-unsound",
                    "informational = \"unsound\"",
                    "",
                    "Fake crate is unsound",
                ),
            ),
        ];
        entries
            .into_iter()
            .map(|(name, text)| {
                let id = text
                    .lines()
                    .nth(2)
                    .unwrap()
                    .split('"')
                    .nth(1)
                    .unwrap()
                    .to_string();
                (format!("advisory-db-main/crates/{name}/{id}.md"), text)
            })
            .chain([
                (
                    "advisory-db-main/README.md".into(),
                    "# not an advisory\n".into(),
                ),
                (
                    "advisory-db-main/rust/std/RUSTSEC-2099-9999.md".into(),
                    "ignored".into(),
                ),
            ])
            .collect()
    }

    /// A gzipped tarball with these `(path, content)` files.
    fn tarball(files: &[(String, String)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, content) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, content.as_bytes())
                .unwrap();
        }
        let tar_bytes = builder.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &tar_bytes).unwrap();
        gz.finish().unwrap()
    }

    fn db_archive() -> Vec<u8> {
        tarball(&db_files())
    }

    const LOCK: &str = r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["fake-high", "fake-critical", "fake-nosev", "fake-fixed", "fake-old", "fake-unsound"]

[[package]]
name = "fake-high"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "fake-critical"
version = "2.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "fake-nosev"
version = "0.5.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "fake-fixed"
version = "1.4.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "fake-old"
version = "0.3.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "fake-unsound"
version = "0.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;

    struct Stub {
        archive: Result<Vec<u8>, String>,
        calls: AtomicUsize,
    }

    impl Stub {
        fn serving(archive: Vec<u8>) -> Arc<Stub> {
            Arc::new(Stub {
                archive: Ok(archive),
                calls: AtomicUsize::new(0),
            })
        }

        fn offline() -> Arc<Stub> {
            Arc::new(Stub {
                archive: Err("network unreachable".into()),
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl AdvisoryFetcher for Stub {
        async fn fetch(&self) -> Result<Vec<u8>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.archive.clone()
        }
    }

    fn installed_cache(at_time: SystemTime) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        install(&db_archive(), dir.path(), at_time).unwrap();
        dir
    }

    fn audit_text(source: &Source, cache: &Path) -> String {
        let db = Database::open(&cache.join(DB_DIR)).unwrap();
        let lock: Lockfile = LOCK.parse().unwrap();
        render(&audit(&db, &lock), source, db.iter().count())
    }

    #[test]
    fn vulnerabilities_are_matched_and_ranked() {
        let cache = installed_cache(t0());
        let out = audit_text(&Source::Downloaded, cache.path());
        assert!(out.contains("downloaded just now, 6 advisories"), "{out}");
        assert!(
            out.contains("checked 7 packages in Cargo.lock: 3 vulnerabilities"),
            "{out}"
        );
        let critical = out
            .find("RUSTSEC-2099-0002 fake-critical 2.1.0  [critical 9.8]  Fake critical bug")
            .expect(&out);
        let high = out
            .find("RUSTSEC-2099-0001 fake-high 1.0.0  [high 7.5]  Fake high severity bug")
            .expect(&out);
        let unscored = out
            .find("RUSTSEC-2099-0003 fake-nosev 0.5.0  [severity unknown]")
            .expect(&out);
        assert!(critical < high && high < unscored, "{out}");
        assert!(out.contains("patched: >=1.2.0\n"), "{out}");
        assert!(out.contains("patched: >=3.0.0 or ^2.5.0\n"), "{out}");
        assert!(out.contains("patched: none\n"), "{out}");
        // a version at or past the patch is not reported
        assert!(!out.contains("fake-fixed"), "{out}");
    }

    #[test]
    fn informational_advisories_are_a_separate_compact_section() {
        let cache = installed_cache(t0());
        let out = audit_text(&Source::Downloaded, cache.path());
        let (vulns, info) = out.split_once("informational advisories (2)").expect(&out);
        assert!(
            !vulns.contains("fake-old") && !vulns.contains("fake-unsound"),
            "{out}"
        );
        assert!(
            info.contains(
                "  unmaintained fake-old 0.3.0  RUSTSEC-2099-0005  Fake crate is unmaintained\n"
            ),
            "{info}"
        );
        assert!(
            info.contains(
                "  unsound fake-unsound 0.1.0  RUSTSEC-2099-0006  Fake crate is unsound\n"
            ),
            "{info}"
        );
    }

    #[test]
    fn a_clean_lockfile_reports_nothing_vulnerable() {
        let cache = installed_cache(t0());
        let db = Database::open(&cache.path().join(DB_DIR)).unwrap();
        let lock: Lockfile = "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n"
            .parse()
            .unwrap();
        let out = render(&audit(&db, &lock), &Source::Cached(HOUR), 6);
        assert!(out.contains("cached copy, 1 hour old"), "{out}");
        assert!(
            out.contains("checked 1 package in Cargo.lock: 0 vulnerabilities"),
            "{out}"
        );
        assert!(!out.contains("informational"), "{out}");
    }

    #[test]
    fn only_advisory_files_are_unpacked() {
        let cache = installed_cache(t0());
        let live = cache.path().join(DB_DIR);
        assert!(live.join("crates/fake-high/RUSTSEC-2099-0001.md").is_file());
        assert!(!live.join("README.md").exists());
        assert!(!live.join("rust").exists());
        let marker = std::fs::read_to_string(live.join(FETCHED_MARKER)).unwrap();
        assert_eq!(marker, "1700000000");
        // no staging or backup directories are left next to it
        let names: Vec<_> = std::fs::read_dir(cache.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names, [DB_DIR]);
    }

    #[test]
    fn archive_paths_are_validated() {
        for (path, want) in [
            ("top/crates/a/RUSTSEC-1.md", Some(("a", "RUSTSEC-1.md"))),
            ("top/crates/a/RUSTSEC-1.txt", None),
            ("top/crates/a/b/RUSTSEC-1.md", None),
            ("top/crates/RUSTSEC-1.md", None),
            ("top/rust/a/RUSTSEC-1.md", None),
            ("top/crates/../x/RUSTSEC-1.md", None),
            ("/top/crates/a/RUSTSEC-1.md", None),
            ("top/crates/.hidden/RUSTSEC-1.md", None),
            ("top/crates/a/.md", None),
        ] {
            assert_eq!(advisory_entry(Path::new(path)), want, "{path}");
        }
    }

    #[test]
    fn a_failed_install_leaves_the_old_database_untouched() {
        let cache = installed_cache(t0());
        for bad in [
            b"not a gzip stream".to_vec(),
            tarball(&[("top/README.md".into(), "no advisories".into())]),
            db_archive()[..100].to_vec(),
        ] {
            let err = install(&bad, cache.path(), at(HOUR)).unwrap_err();
            assert!(!err.is_empty());
            assert_eq!(
                cache_age(cache.path(), at(HOUR)),
                Some(HOUR),
                "marker unchanged: {err}"
            );
            assert!(cache.path().join(DB_DIR).join("crates/fake-high").is_dir());
            let names: Vec<_> = std::fs::read_dir(cache.path())
                .unwrap()
                .flatten()
                .map(|e| e.file_name())
                .collect();
            assert_eq!(names, [DB_DIR], "no staging leftovers after: {err}");
        }
    }

    #[test]
    fn a_new_install_replaces_the_old_database() {
        let cache = installed_cache(t0());
        let files = [(
            "top/crates/only-new/RUSTSEC-2099-0100.md".to_string(),
            advisory("RUSTSEC-2099-0100", "only-new", "", "", "New one"),
        )];
        install(&tarball(&files), cache.path(), at(2 * HOUR)).unwrap();
        let live = cache.path().join(DB_DIR);
        assert!(live.join("crates/only-new").is_dir());
        assert!(!live.join("crates/fake-high").exists());
        assert_eq!(cache_age(cache.path(), at(3 * HOUR)), Some(HOUR));
    }

    #[test]
    fn old_leftovers_are_swept_but_recent_ones_are_not() {
        let dir = tempfile::tempdir().unwrap();
        for name in [".staging-old", ".old-123"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        // "now" is far past the directories' modification time: both are swept
        sweep_leftovers(dir.path(), SystemTime::now() + 2 * LEFTOVER_AGE);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        std::fs::create_dir(dir.path().join(".staging-fresh")).unwrap();
        sweep_leftovers(dir.path(), SystemTime::now());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn cache_age_follows_the_marker_and_the_clock() {
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(cache_age(empty.path(), t0()), None);
        let cache = installed_cache(t0());
        assert_eq!(cache_age(cache.path(), at(5 * HOUR)), Some(5 * HOUR));
        // a clock that went backwards does not make the copy look ancient
        assert_eq!(cache_age(cache.path(), t0() - HOUR), Some(Duration::ZERO));
        std::fs::write(cache.path().join(DB_DIR).join(FETCHED_MARKER), "garbage").unwrap();
        assert_eq!(cache_age(cache.path(), t0()), None);
    }

    #[tokio::test]
    async fn a_fresh_cache_is_used_without_the_network() {
        let cache = installed_cache(t0());
        let stub = Stub::offline();
        let (dir, source) =
            ensure_database(cache.path(), stub.as_ref(), false, at(HOUR), CACHE_TTL)
                .await
                .unwrap();
        assert_eq!(source, Source::Cached(HOUR));
        assert_eq!(dir, cache.path().join(DB_DIR));
        assert_eq!(stub.calls(), 0);
    }

    #[tokio::test]
    async fn a_stale_cache_or_refresh_downloads_again() {
        let cache = installed_cache(t0());
        let stub = Stub::serving(db_archive());
        let (_, source) =
            ensure_database(cache.path(), stub.as_ref(), false, at(25 * HOUR), CACHE_TTL)
                .await
                .unwrap();
        assert_eq!(source, Source::Downloaded);
        assert_eq!(stub.calls(), 1);
        assert_eq!(cache_age(cache.path(), at(25 * HOUR)), Some(Duration::ZERO));
        // now fresh, until `refresh` forces it
        let (_, source) =
            ensure_database(cache.path(), stub.as_ref(), false, at(26 * HOUR), CACHE_TTL)
                .await
                .unwrap();
        assert_eq!(source, Source::Cached(HOUR));
        assert_eq!(stub.calls(), 1);
        let (_, source) =
            ensure_database(cache.path(), stub.as_ref(), true, at(26 * HOUR), CACHE_TTL)
                .await
                .unwrap();
        assert_eq!(source, Source::Downloaded);
        assert_eq!(stub.calls(), 2);
    }

    #[tokio::test]
    async fn a_failed_download_falls_back_to_the_stale_cache_and_says_so() {
        let cache = installed_cache(t0());
        let stub = Stub::offline();
        let now = at(Duration::from_secs(50 * 3600));
        let (dir, source) = ensure_database(cache.path(), stub.as_ref(), false, now, CACHE_TTL)
            .await
            .unwrap();
        assert_eq!(
            source,
            Source::StaleCache {
                age: Duration::from_secs(50 * 3600),
                error: "network unreachable".into()
            }
        );
        let out = audit_text(&source, dir.parent().unwrap());
        assert!(out.starts_with("WARNING: could not refresh the RustSec advisory database (network unreachable); using the cached copy, which is 2 days old\n"), "{out}");
        // a forced refresh that fails also falls back
        let (_, source) = ensure_database(cache.path(), stub.as_ref(), true, at(HOUR), CACHE_TTL)
            .await
            .unwrap();
        assert!(matches!(source, Source::StaleCache { .. }));
    }

    #[tokio::test]
    async fn a_corrupt_download_falls_back_too() {
        let cache = installed_cache(t0());
        let stub = Stub::serving(b"<html>rate limited</html>".to_vec());
        let (_, source) = ensure_database(cache.path(), stub.as_ref(), true, at(HOUR), CACHE_TTL)
            .await
            .unwrap();
        assert!(
            matches!(source, Source::StaleCache { ref error, .. } if error.contains("corrupt")),
            "{source:?}"
        );
    }

    #[tokio::test]
    async fn no_cache_and_no_network_is_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = ensure_database(dir.path(), Stub::offline().as_ref(), false, t0(), CACHE_TTL)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no cached copy") && err.contains("network unreachable"),
            "{err}"
        );
    }

    #[test]
    fn ages_read_naturally() {
        for (secs, want) in [
            (5, "under a minute"),
            (60, "1 minute"),
            (150, "2 minutes"),
            (3600, "1 hour"),
            (7200 + 60, "2 hours"),
            (86_400, "1 day"),
            (3 * 86_400 + 5, "3 days"),
        ] {
            assert_eq!(format_age(Duration::from_secs(secs)), want, "{secs}");
        }
    }

    fn tool(cache: &Path, stub: &Arc<Stub>) -> AuditDependencies {
        AuditDependencies::with_parts(cache.to_path_buf(), stub.clone(), CACHE_TTL)
    }

    fn workspace() -> Fixture {
        Fixture::new(&[
            ("Cargo.lock", LOCK),
            ("sub/Cargo.lock", "version = 4\n"),
            ("empty/x.txt", ""),
        ])
    }

    #[tokio::test]
    async fn the_tool_audits_the_workspace_lockfile_and_reuses_the_cache() {
        let cache = tempfile::tempdir().unwrap();
        let stub = Stub::serving(db_archive());
        let t = tool(cache.path(), &stub);
        let ws = workspace();
        let out = ws.run(&t, json!({})).await.unwrap();
        assert!(out.contains("downloaded just now"), "{out}");
        assert!(out.contains("fake-high 1.0.0"), "{out}");
        let out = ws.run(&t, json!({"path": "Cargo.lock"})).await.unwrap();
        assert!(out.contains("cached copy"), "{out}");
        assert_eq!(stub.calls(), 1);
        let out = ws.run(&t, json!({"refresh": true})).await.unwrap();
        assert!(out.contains("downloaded just now"), "{out}");
        assert_eq!(stub.calls(), 2);
        let out = ws.run(&t, json!({"path": "sub"})).await.unwrap();
        assert!(out.contains("0 vulnerabilities"), "{out}");
    }

    #[tokio::test]
    async fn the_tool_refuses_bad_requests_before_touching_the_network() {
        let cache = tempfile::tempdir().unwrap();
        let stub = Stub::serving(db_archive());
        let t = tool(cache.path(), &stub);
        let mut ws = workspace();
        ws.write("broken/Cargo.lock", b"this is [not toml");
        ws.write(
            "big/Cargo.lock",
            &vec![b'#'; (MAX_LOCKFILE_BYTES + 1) as usize],
        );
        for (input, want) in [
            (json!({"path": ".."}), "outside"),
            (json!({"path": "empty"}), "no such file"),
            (json!({"path": "broken"}), "cannot parse"),
            (json!({"path": "big"}), "refusing to parse"),
            (json!({"bogus": 1}), "invalid input"),
        ] {
            let err = ws.run(&t, input.clone()).await.unwrap_err().to_string();
            assert!(err.contains(want), "{input}: {err}");
        }
        ws.deny(&["Cargo.lock"]);
        let err = ws.run(&t, json!({})).await.unwrap_err().to_string();
        assert!(err.contains("denied"), "{err}");
        assert_eq!(stub.calls(), 0);
    }

    #[tokio::test]
    async fn the_tool_reports_an_offline_first_run() {
        let cache = tempfile::tempdir().unwrap();
        let t = tool(cache.path(), &Stub::offline());
        let err = workspace()
            .run(&t, json!({}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no cached copy"), "{err}");
    }
}
