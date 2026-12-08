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
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Where the advisory database comes from: the main branch as a tarball.
pub const ADVISORY_DB_URL: &str =
    "https://github.com/rustsec/advisory-db/archive/refs/heads/main.tar.gz";
/// A downloaded database is used without asking the network for this long.
pub const CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Size limits on the download and the unpacking; a struct so tests can use small ones.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Largest download accepted (the archive is a few MiB).
    pub download: usize,
    /// Largest unpacked size accepted, a guard against decompression bombs.
    pub unpacked: u64,
    /// Largest advisory file accepted; bigger ones are skipped.
    pub advisory: u64,
}

pub(crate) const LIMITS: Limits = Limits {
    download: 64 * 1024 * 1024,
    unpacked: 256 * 1024 * 1024,
    advisory: 1024 * 1024,
};
/// Redirects followed while downloading.
const MAX_REDIRECTS: usize = 3;
/// Hosts a download may be redirected to, over https only.
const REDIRECT_HOSTS: [&str; 2] = ["github.com", "codeload.github.com"];
/// After a failed download the cached copy is used without retrying for this long.
const RETRY_BACKOFF: Duration = Duration::from_secs(10 * 60);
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
/// In the cache root: seconds since the epoch of the last failed download, then the error.
const ATTEMPT_MARKER: &str = ".last-attempt";
/// In the cache root: advisory lock serialising installs and readers across processes.
const LOCK_FILE: &str = ".lock";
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
    /// The database as a gzipped tarball of at most [`Limits::download`] bytes.
    async fn fetch(&self) -> Result<Vec<u8>, String>;
}

struct HttpFetcher {
    max_bytes: usize,
}

/// Only https to GitHub's own hosts, a few hops.
fn redirect_allowed(url: &reqwest::Url) -> bool {
    url.scheme() == "https" && url.host_str().is_some_and(|h| REDIRECT_HOSTS.contains(&h))
}

fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if redirect_allowed(attempt.url()) {
            attempt.follow()
        } else {
            let message = format!("redirect to {} is not allowed", attempt.url());
            attempt.error(message)
        }
    })
}

/// Add `chunk` to `body` unless that would pass `max` bytes.
fn append_capped(body: &mut Vec<u8>, chunk: &[u8], max: usize) -> Result<(), String> {
    if body.len().saturating_add(chunk.len()) > max {
        return Err(too_big_message(max));
    }
    body.extend_from_slice(chunk);
    Ok(())
}

#[async_trait]
impl AdvisoryFetcher for HttpFetcher {
    async fn fetch(&self) -> Result<Vec<u8>, String> {
        let client = reqwest::Client::builder()
            .timeout(DOWNLOAD_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(APP_NAME)
            .redirect(redirect_policy())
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
            .is_some_and(|n| n > self.max_bytes as u64)
        {
            return Err(too_big_message(self.max_bytes));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("download of {ADVISORY_DB_URL} failed: {e}"))?
        {
            append_capped(&mut body, &chunk, self.max_bytes)?;
        }
        Ok(body)
    }
}

fn too_big_message(max: usize) -> String {
    format!(
        "the advisory database download is larger than {} KiB; refusing it",
        max >> 10
    )
}

pub struct AuditDependencies {
    /// The directory holding the unpacked database; `None` uses the user's cache directory.
    cache_dir: Option<PathBuf>,
    fetcher: Arc<dyn AdvisoryFetcher>,
    ttl: Duration,
    limits: Limits,
    /// Concurrent calls in one turn share one download.
    fetching: tokio::sync::Mutex<()>,
}

impl Default for AuditDependencies {
    fn default() -> Self {
        AuditDependencies {
            cache_dir: None,
            fetcher: Arc::new(HttpFetcher {
                max_bytes: LIMITS.download,
            }),
            ttl: CACHE_TTL,
            limits: LIMITS,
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
            limits: LIMITS,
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
        let (lock, db_dir, source) = {
            let _one_download = self.fetching.lock().await;
            let root = cache.clone();
            let lock = tokio::task::spawn_blocking(move || CacheLock::exclusive(&root))
                .await
                .map_err(|e| ToolError::Failed(format!("lock task failed: {e}")))?
                .map_err(ToolError::Failed)?;
            let (dir, source) = ensure_database(
                &cache,
                self.fetcher.as_ref(),
                input.refresh,
                SystemTime::now(),
                self.ttl,
                self.limits,
            )
            .await?;
            (lock, dir, source)
        };
        tokio::task::spawn_blocking(move || {
            // readers share the lock, so no install swaps the database under them
            let _shared = lock.share().map_err(ToolError::Failed)?;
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

/// An advisory `flock` on a file in the cache root. Installs hold it exclusively, readers
/// of the database share it; the kernel drops it when the file closes or the process dies.
struct CacheLock(File);

impl CacheLock {
    fn exclusive(cache_root: &Path) -> Result<CacheLock, String> {
        let fail = |e: std::io::Error| format!("cannot lock the advisory cache: {e}");
        std::fs::create_dir_all(cache_root).map_err(fail)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(cache_root.join(LOCK_FILE))
            .map_err(fail)?;
        file.lock().map_err(fail)?;
        Ok(CacheLock(file))
    }

    /// Turn the claim into a shared one (waits for no one when nobody else holds it).
    fn share(self) -> Result<CacheLock, String> {
        self.0
            .lock_shared()
            .map_err(|e| format!("cannot lock the advisory cache: {e}"))?;
        Ok(self)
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
    let fetched = UNIX_EPOCH + Duration::from_secs(installed_at(&cache_root.join(DB_DIR))?);
    // a clock set back makes the copy look new, not infinitely old
    Some(now.duration_since(fetched).unwrap_or_default())
}

/// The directory of a usable database and where it came from: the cache when it is fresh
/// (and `refresh` is off), else a download, else a stale cache with the reason. After a
/// failed download a stale cache is used for [`RETRY_BACKOFF`] without trying again,
/// unless `refresh` asks.
pub(crate) async fn ensure_database(
    cache_root: &Path,
    fetcher: &dyn AdvisoryFetcher,
    refresh: bool,
    now: SystemTime,
    ttl: Duration,
    limits: Limits,
) -> Result<(PathBuf, Source), ToolError> {
    let live = cache_root.join(DB_DIR);
    let age = cache_age(cache_root, now);
    if let Some(age) = age
        && !refresh
        && age < ttl
    {
        return Ok((live, Source::Cached(age)));
    }
    if let Some(age) = age
        && !refresh
        && let Some(error) = recent_failure(cache_root, now)
    {
        return Ok((live, Source::StaleCache { age, error }));
    }
    let downloaded = match fetcher.fetch().await {
        Ok(archive) => {
            let root = cache_root.to_path_buf();
            tokio::task::spawn_blocking(move || install(&archive, &root, now, &limits))
                .await
                .map_err(|e| format!("install task failed: {e}"))
                .and_then(|r| r)
        }
        Err(e) => Err(e),
    };
    match &downloaded {
        Ok(()) => {
            let _ = std::fs::remove_file(cache_root.join(ATTEMPT_MARKER));
        }
        Err(error) => record_failure(cache_root, now, error),
    }
    match (downloaded, age) {
        (Ok(()), _) => Ok((live, Source::Downloaded)),
        (Err(error), Some(age)) => Ok((live, Source::StaleCache { age, error })),
        (Err(error), None) => Err(ToolError::Failed(format!(
            "cannot get the RustSec advisory database and there is no cached copy: {error}. \
             Check the network connection and try again"
        ))),
    }
}

fn epoch_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Remember a failed download, best effort: the time, then the error.
fn record_failure(cache_root: &Path, now: SystemTime, error: &str) {
    let _ = std::fs::write(
        cache_root.join(ATTEMPT_MARKER),
        format!("{}\n{error}", epoch_secs(now)),
    );
}

/// The error of a download that failed within [`RETRY_BACKOFF`] before `now`, if any.
fn recent_failure(cache_root: &Path, now: SystemTime) -> Option<String> {
    let text = std::fs::read_to_string(cache_root.join(ATTEMPT_MARKER)).ok()?;
    let (secs, error) = text.split_once('\n')?;
    let tried = UNIX_EPOCH + Duration::from_secs(secs.parse().ok()?);
    // a clock set back counts as recent too
    let since = now.duration_since(tried).unwrap_or_default();
    (since < RETRY_BACKOFF).then(|| {
        format!(
            "{error}; not retrying for {} (use refresh=true to try now)",
            format_age(RETRY_BACKOFF - since)
        )
    })
}

/// Unpack the advisory archive into a staging directory, check that the result opens as
/// a database, and swap it in for the live one, so an interrupted or bad install never
/// replaces a good database. Only `<top>/crates/<name>/<file>.md` regular files are read,
/// whatever else the archive holds, and every path is rebuilt from validated components.
pub(crate) fn install(
    archive: &[u8],
    cache_root: &Path,
    now: SystemTime,
    limits: &Limits,
) -> Result<(), String> {
    install_with(archive, cache_root, now, limits, &|from, to| {
        std::fs::rename(from, to)
    })
}

type Rename<'a> = &'a dyn Fn(&Path, &Path) -> std::io::Result<()>;

fn install_with(
    archive: &[u8],
    cache_root: &Path,
    now: SystemTime,
    limits: &Limits,
    rename: Rename,
) -> Result<(), String> {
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
    unpack(archive, staging.path(), limits)?;
    std::fs::write(
        staging.path().join(FETCHED_MARKER),
        epoch_secs(now).to_string(),
    )
    .map_err(io("cannot write the cache marker"))?;
    Database::open(staging.path())
        .map_err(|e| format!("the downloaded advisory database failed validation: {e}"))?;
    swap_in(cache_root, staging.keep(), epoch_secs(now), rename)
}

/// Extract the advisory files of `archive` into `staging`.
fn unpack(archive: &[u8], staging: &Path, limits: &Limits) -> Result<(), String> {
    let io = |e: std::io::Error| format!("cannot write an advisory: {e}");
    let max = limits.unpacked;
    let corrupt = |e: std::io::Error| {
        format!(
            "the advisory archive is corrupt or over {} KiB unpacked: {e}",
            max >> 10
        )
    };
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive).take(max));
    let mut advisories = 0usize;
    for entry in tar.entries().map_err(corrupt)? {
        let mut entry = entry.map_err(corrupt)?;
        if !entry.header().entry_type().is_file() || entry.size() > limits.advisory {
            continue;
        }
        let path = entry.path().map_err(corrupt)?.into_owned();
        let Some((name, file)) = advisory_entry(&path) else {
            continue;
        };
        let dir = staging.join("crates").join(name);
        std::fs::create_dir_all(&dir).map_err(io)?;
        let mut out = File::create(dir.join(file)).map_err(io)?;
        std::io::copy(&mut entry, &mut out).map_err(corrupt)?;
        advisories += 1;
    }
    // a cut-off stream must not pass for a whole archive
    if tar.into_inner().limit() == 0 {
        return Err(corrupt(std::io::Error::other(
            "unpacked size limit reached",
        )));
    }
    if advisories == 0 {
        return Err("the downloaded archive contains no advisories".into());
    }
    Ok(())
}

/// Replace the live database with `staged`. When the second rename fails the old copy
/// is put back, so a failed swap never leaves the cache empty.
fn swap_in(cache_root: &Path, staged: PathBuf, secs: u64, rename: Rename) -> Result<(), String> {
    let live = cache_root.join(DB_DIR);
    let discard = |p: &Path| {
        let _ = std::fs::remove_dir_all(p);
    };
    // a unique, empty directory to move the old database onto
    let old = match tempfile::Builder::new()
        .prefix(OLD_PREFIX)
        .tempdir_in(cache_root)
    {
        Ok(dir) => dir.keep(),
        Err(e) => {
            discard(&staged);
            return Err(format!("cannot create a backup directory: {e}"));
        }
    };
    let had_old = rename(&live, &old).is_ok();
    let Err(e) = rename(&staged, &live) else {
        discard(&old);
        return Ok(());
    };
    // another process installed at the same moment; its copy is as good only if it is
    // not older than this one
    if installed_at(&live).is_some_and(|t| t >= secs) {
        discard(&staged);
        discard(&old);
        return Ok(());
    }
    if had_old {
        let _ = rename(&old, &live);
    }
    discard(&staged);
    discard(&old);
    Err(format!("cannot move the advisory database into place: {e}"))
}

/// The time in the `.fetched-at` marker of the database at `dir`.
fn installed_at(dir: &Path) -> Option<u64> {
    std::fs::read_to_string(dir.join(FETCHED_MARKER))
        .ok()?
        .trim()
        .parse()
        .ok()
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
        install(&db_archive(), dir.path(), at_time, &LIMITS).unwrap();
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
            let err = install(&bad, cache.path(), at(HOUR), &LIMITS).unwrap_err();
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
        install(&tarball(&files), cache.path(), at(2 * HOUR), &LIMITS).unwrap();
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
        let (dir, source) = ensure_database(
            cache.path(),
            stub.as_ref(),
            false,
            at(HOUR),
            CACHE_TTL,
            LIMITS,
        )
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
        let (_, source) = ensure_database(
            cache.path(),
            stub.as_ref(),
            false,
            at(25 * HOUR),
            CACHE_TTL,
            LIMITS,
        )
        .await
        .unwrap();
        assert_eq!(source, Source::Downloaded);
        assert_eq!(stub.calls(), 1);
        assert_eq!(cache_age(cache.path(), at(25 * HOUR)), Some(Duration::ZERO));
        // now fresh, until `refresh` forces it
        let (_, source) = ensure_database(
            cache.path(),
            stub.as_ref(),
            false,
            at(26 * HOUR),
            CACHE_TTL,
            LIMITS,
        )
        .await
        .unwrap();
        assert_eq!(source, Source::Cached(HOUR));
        assert_eq!(stub.calls(), 1);
        let (_, source) = ensure_database(
            cache.path(),
            stub.as_ref(),
            true,
            at(26 * HOUR),
            CACHE_TTL,
            LIMITS,
        )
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
        let (dir, source) =
            ensure_database(cache.path(), stub.as_ref(), false, now, CACHE_TTL, LIMITS)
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
        let (_, source) = ensure_database(
            cache.path(),
            stub.as_ref(),
            true,
            at(HOUR),
            CACHE_TTL,
            LIMITS,
        )
        .await
        .unwrap();
        assert!(matches!(source, Source::StaleCache { .. }));
    }

    #[tokio::test]
    async fn a_corrupt_download_falls_back_too() {
        let cache = installed_cache(t0());
        let stub = Stub::serving(b"<html>rate limited</html>".to_vec());
        let (_, source) = ensure_database(
            cache.path(),
            stub.as_ref(),
            true,
            at(HOUR),
            CACHE_TTL,
            LIMITS,
        )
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
        let err = ensure_database(
            dir.path(),
            Stub::offline().as_ref(),
            false,
            t0(),
            CACHE_TTL,
            LIMITS,
        )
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

    /// A gzipped tarball of `(path, type, content or link target)` entries.
    fn typed_tarball(entries: &[(&str, tar::EntryType, &str)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, kind, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_mode(0o644);
            if kind.is_file() {
                header.set_size(content.len() as u64);
                header.set_cksum();
                builder
                    .append_data(&mut header, path, content.as_bytes())
                    .unwrap();
            } else {
                header.set_size(0);
                builder.append_link(&mut header, path, content).unwrap();
            }
        }
        let tar_bytes = builder.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &tar_bytes).unwrap();
        gz.finish().unwrap()
    }

    fn dir_names(dir: &Path) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        names.sort();
        names
    }

    fn assert_old_database_kept(cache: &Path) {
        assert!(cache.join(DB_DIR).join("crates/fake-high").is_dir());
        assert_eq!(cache_age(cache, at(HOUR)), Some(HOUR));
    }

    #[test]
    fn an_unparseable_database_is_not_installed() {
        let cache = installed_cache(t0());
        let mut files = db_files();
        files.push((
            "advisory-db-main/crates/bad/RUSTSEC-2099-0200.md".into(),
            "```toml\nthis is [not valid\n```\n".into(),
        ));
        let bad = tarball(&files);
        let err = install(&bad, cache.path(), at(HOUR), &LIMITS).unwrap_err();
        assert!(err.contains("failed validation"), "{err}");
        assert_old_database_kept(cache.path());
        assert_eq!(dir_names(cache.path()), [DB_DIR]);
    }

    #[tokio::test]
    async fn an_unparseable_download_keeps_the_old_copy_with_a_warning() {
        let cache = installed_cache(t0());
        let mut files = db_files();
        files.push((
            "advisory-db-main/crates/bad/RUSTSEC-2099-0200.md".into(),
            "```toml\nthis is [not valid\n```\n".into(),
        ));
        let stub = Stub::serving(tarball(&files));
        let (dir, source) = ensure_database(
            cache.path(),
            stub.as_ref(),
            true,
            at(HOUR),
            CACHE_TTL,
            LIMITS,
        )
        .await
        .unwrap();
        let out = audit_text(&source, dir.parent().unwrap());
        assert!(out.starts_with("WARNING: could not refresh the RustSec advisory database (the downloaded advisory database failed validation"), "{out}");
        assert!(out.contains("fake-high 1.0.0"), "{out}");
    }

    #[test]
    fn a_failed_final_rename_puts_the_old_database_back() {
        let cache = installed_cache(t0());
        let fail_into_live = |from: &Path, to: &Path| {
            let staged = from
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(STAGING_PREFIX));
            if staged && to.ends_with(DB_DIR) {
                return Err(std::io::Error::other("injected failure"));
            }
            std::fs::rename(from, to)
        };
        let err = install_with(
            &db_archive(),
            cache.path(),
            at(HOUR),
            &LIMITS,
            &fail_into_live,
        )
        .unwrap_err();
        assert!(err.contains("injected failure"), "{err}");
        // the old copy is back, with its old marker, and nothing is left over
        assert_eq!(cache_age(cache.path(), at(HOUR)), Some(HOUR));
        assert_eq!(dir_names(cache.path()), [DB_DIR]);
        assert!(cache.path().join(DB_DIR).join("crates/fake-high").is_dir());
    }

    #[test]
    fn a_lost_swap_race_counts_only_when_the_winner_is_not_older() {
        for (winner_secs, ok) in [
            (1_700_003_600u64, true),
            (1_700_007_200, true),
            (1_700_000_001, false),
        ] {
            let cache = installed_cache(t0());
            let root = cache.path().to_path_buf();
            // another process installs its own copy just before ours would land
            let rival = move |from: &Path, to: &Path| {
                let is_staging = from
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with(STAGING_PREFIX));
                if is_staging && to.ends_with(DB_DIR) {
                    let live = root.join(DB_DIR);
                    std::fs::create_dir_all(&live).unwrap();
                    std::fs::write(live.join(FETCHED_MARKER), winner_secs.to_string()).unwrap();
                    return Err(std::io::Error::other("directory not empty"));
                }
                std::fs::rename(from, to)
            };
            let res = install_with(&db_archive(), cache.path(), at(HOUR), &LIMITS, &rival);
            assert_eq!(res.is_ok(), ok, "winner at {winner_secs}: {res:?}");
            assert!(
                dir_names(cache.path()).iter().all(|n| n == DB_DIR),
                "leftovers: {:?}",
                dir_names(cache.path())
            );
        }
    }

    #[test]
    fn links_in_the_archive_are_skipped_and_nothing_escapes_staging() {
        let cache = installed_cache(t0());
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("victim.md");
        std::fs::write(&target, "untouched").unwrap();
        let good = advisory("RUSTSEC-2099-0300", "good", "", "", "Good one");
        let archive = typed_tarball(&[
            (
                "top/crates/good/RUSTSEC-2099-0300.md",
                tar::EntryType::Regular,
                &good,
            ),
            (
                "top/crates/sym/RUSTSEC-2099-0301.md",
                tar::EntryType::Symlink,
                target.to_str().unwrap(),
            ),
            (
                "top/crates/hard/RUSTSEC-2099-0302.md",
                tar::EntryType::Link,
                target.to_str().unwrap(),
            ),
            (
                "top/crates/good/RUSTSEC-2099-0303.md",
                tar::EntryType::Symlink,
                "../../../outside",
            ),
        ]);
        install(&archive, cache.path(), at(HOUR), &LIMITS).unwrap();
        let live = cache.path().join(DB_DIR).join("crates");
        assert_eq!(dir_names(&live), ["good"]);
        assert_eq!(dir_names(&live.join("good")), ["RUSTSEC-2099-0300.md"]);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
        assert_eq!(dir_names(outside.path()), ["victim.md"]);
    }

    #[test]
    fn a_decompression_bomb_is_refused_and_the_old_copy_kept() {
        let cache = installed_cache(t0());
        let small = Limits {
            unpacked: 4096,
            ..LIMITS
        };
        let bomb = tarball(&[(
            "top/crates/bomb/RUSTSEC-2099-0400.md".into(),
            "0".repeat(1 << 20),
        )]);
        assert!(bomb.len() < 1 << 18, "compresses well");
        let err = install(&bomb, cache.path(), at(HOUR), &small).unwrap_err();
        assert!(err.contains("corrupt or over 4 KiB"), "{err}");
        assert_old_database_kept(cache.path());
        assert_eq!(dir_names(cache.path()), [DB_DIR]);
    }

    #[test]
    fn a_stream_cut_off_by_the_size_cap_is_not_installed() {
        let cache = installed_cache(t0());
        // 512 byte header plus one 512 byte block: the cap ends exactly after the first
        // entry, where the tar reader sees a clean end of archive
        let one = advisory("RUSTSEC-2099-0500", "first", "", "", "First");
        assert!(one.len() <= 512);
        let archive = tarball(&[
            ("top/crates/first/RUSTSEC-2099-0500.md".into(), one),
            (
                "top/crates/second/RUSTSEC-2099-0501.md".into(),
                advisory("RUSTSEC-2099-0501", "second", "", "", "Second"),
            ),
        ]);
        let small = Limits {
            unpacked: 1024,
            ..LIMITS
        };
        let err = install(&archive, cache.path(), at(HOUR), &small).unwrap_err();
        assert!(err.contains("corrupt or over 1 KiB"), "{err}");
        assert_old_database_kept(cache.path());
    }

    #[test]
    fn oversized_advisory_files_are_skipped() {
        let cache = tempfile::tempdir().unwrap();
        let small_text = advisory("RUSTSEC-2099-0600", "small", "", "", "Small");
        let big_text = advisory("RUSTSEC-2099-0601", "big", "", "", &"x".repeat(2000));
        let limits = Limits {
            advisory: 1000,
            ..LIMITS
        };
        assert!((small_text.len() as u64) < limits.advisory);
        let archive = tarball(&[
            ("top/crates/small/RUSTSEC-2099-0600.md".into(), small_text),
            ("top/crates/big/RUSTSEC-2099-0601.md".into(), big_text),
        ]);
        install(&archive, cache.path(), t0(), &limits).unwrap();
        let live = cache.path().join(DB_DIR).join("crates");
        assert_eq!(dir_names(&live), ["small"]);
    }

    #[test]
    fn the_download_cap_applies_chunk_by_chunk() {
        let mut body = Vec::new();
        append_capped(&mut body, &[1; 4], 10).unwrap();
        append_capped(&mut body, &[2; 6], 10).unwrap();
        assert_eq!(body.len(), 10);
        let err = append_capped(&mut body, &[3], 10).unwrap_err();
        assert!(err.contains("larger than"), "{err}");
        assert_eq!(body.len(), 10, "the refused chunk is not kept");
        assert!(append_capped(&mut Vec::new(), &[0; 11], 10).is_err());
        assert!(append_capped(&mut Vec::new(), &[0], usize::MAX).is_ok());
    }

    #[test]
    fn redirects_only_go_to_https_github() {
        for (url, want) in [
            (
                "https://github.com/rustsec/advisory-db/archive/refs/heads/main.tar.gz",
                true,
            ),
            (
                "https://codeload.github.com/rustsec/advisory-db/tar.gz/refs/heads/main",
                true,
            ),
            ("http://github.com/x", false),
            ("https://evil.example/x", false),
            ("https://github.com.evil.example/x", false),
            ("https://raw.githubusercontent.com/x", false),
            ("ftp://github.com/x", false),
        ] {
            let url: reqwest::Url = url.parse().unwrap();
            assert_eq!(redirect_allowed(&url), want, "{url}");
        }
    }

    #[tokio::test]
    async fn a_failed_download_is_not_retried_straight_away() {
        let cache = installed_cache(t0());
        let stub = Stub::offline();
        let go = |refresh: bool, now: SystemTime| {
            let stub = stub.clone();
            let root = cache.path().to_path_buf();
            async move {
                ensure_database(&root, stub.as_ref(), refresh, now, CACHE_TTL, LIMITS)
                    .await
                    .unwrap()
                    .1
            }
        };
        let base = at(50 * HOUR);
        let minutes = |m: u64| base + Duration::from_secs(m * 60);
        assert!(matches!(go(false, base).await, Source::StaleCache { .. }));
        assert_eq!(stub.calls(), 1);
        // inside the window: the cache is used and the stored error is reported
        let Source::StaleCache { error, .. } = go(false, minutes(5)).await else {
            panic!("expected the stale cache");
        };
        assert!(
            error.contains("network unreachable") && error.contains("not retrying"),
            "{error}"
        );
        assert_eq!(stub.calls(), 1);
        // refresh forces an attempt
        go(true, minutes(6)).await;
        assert_eq!(stub.calls(), 2);
        // the window counts from the latest attempt, and ends
        go(false, minutes(10)).await;
        assert_eq!(stub.calls(), 2);
        go(false, minutes(17)).await;
        assert_eq!(stub.calls(), 3);
    }

    #[tokio::test]
    async fn a_successful_download_clears_the_backoff() {
        let cache = installed_cache(t0());
        record_failure(cache.path(), at(50 * HOUR), "earlier failure");
        let stub = Stub::serving(db_archive());
        let (_, source) = ensure_database(
            cache.path(),
            stub.as_ref(),
            true,
            at(50 * HOUR),
            CACHE_TTL,
            LIMITS,
        )
        .await
        .unwrap();
        assert_eq!(source, Source::Downloaded);
        assert_eq!(recent_failure(cache.path(), at(50 * HOUR)), None);
    }

    #[test]
    fn the_cache_lock_excludes_writers_and_lets_readers_share() {
        let dir = tempfile::tempdir().unwrap();
        let open = || File::open(dir.path().join(LOCK_FILE)).unwrap();
        let writer = CacheLock::exclusive(dir.path()).unwrap();
        // while an install holds it, readers wait
        assert!(open().try_lock_shared().is_err());
        let reader = writer.share().unwrap();
        // readers do not exclude each other, but do exclude a new install
        let other = open();
        other.try_lock_shared().unwrap();
        other.unlock().unwrap();
        assert!(open().try_lock().is_err());
        drop(reader);
        open().try_lock().unwrap();
    }
}
