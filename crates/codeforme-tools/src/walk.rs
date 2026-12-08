//! Shared directory walking for the search tools.

use crate::fsutil::TEMP_PREFIX;
use crate::path::resolve_in_workspace;
use codeforme_core::{PathFilter, ToolContext, ToolError};
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use std::collections::HashSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

pub(crate) const GIT_DIR: &str = ".git";

/// The walk for tools that look for credentials: hidden files (`.env`) are exactly where
/// they end up; ignore files still apply.
pub(crate) const SCAN_WALK: WalkOpts = WalkOpts {
    hidden: true,
    no_ignore: false,
};

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct WalkOpts {
    /// Include hidden files and directories.
    pub hidden: bool,
    /// Ignore .gitignore, .ignore and friends.
    pub no_ignore: bool,
}

/// What the permission rules hide from a directory-walking tool, and how much it hid.
#[derive(Debug, Clone)]
pub(crate) struct Visibility {
    root: PathBuf,
    filter: Arc<dyn PathFilter>,
    /// Distinct paths hidden so far.
    hidden: Arc<Mutex<HashSet<String>>>,
}

/// Where a directory-walking tool looks: the canonical workspace root, the resolved
/// start path and what the permission rules hide.
pub(crate) struct Target {
    pub root: PathBuf,
    pub base: PathBuf,
    pub vis: Visibility,
}

impl Target {
    /// Resolve `requested` (default: the root) inside the workspace and refuse it when a
    /// permission rule denies it, as written or after symlink resolution.
    pub(crate) fn resolve(ctx: &ToolContext, requested: Option<&str>) -> Result<Target, ToolError> {
        let root = ctx
            .workspace_root
            .canonicalize()
            .map_err(|e| ToolError::Failed(format!("workspace root unavailable: {e}")))?;
        let requested = requested.unwrap_or(".");
        let base = resolve_in_workspace(&root, requested)?;
        let vis = Visibility::new(&root, ctx);
        vis.check_request(requested, &base)?;
        Ok(Target { root, base, vis })
    }
}

/// The caller's `max_results`, or `default`, kept within `1..=max`.
pub(crate) fn clamp_results(requested: Option<usize>, default: usize, max: usize) -> usize {
    requested.unwrap_or(default).clamp(1, max)
}

/// `path` relative to `root` for display, or as is when it is elsewhere.
pub(crate) fn shown(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// `requested` as a workspace-relative `/`-separated path, with `.` and `..` resolved
/// lexically (no file system access). A path that leaves the root keeps a leading `..`.
pub(crate) fn lexical_rel(root: &Path, requested: &str) -> String {
    let mut out = PathBuf::new();
    for c in root.join(requested).components() {
        match c {
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    match out.strip_prefix(root) {
        Ok(rel) => slash(rel),
        Err(_) => format!("../{}", slash(&out).trim_start_matches('/')),
    }
}

fn slash(p: &Path) -> String {
    p.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Stands in for a file name below a directory when asking whether everything under
/// that directory is denied (`secrets/**` denies `secrets/<anything>`).
const PROBE: &str = "\0probe";

impl Visibility {
    /// `root` must be the canonical workspace root.
    pub(crate) fn new(root: &Path, ctx: &ToolContext) -> Visibility {
        Visibility {
            root: root.to_path_buf(),
            filter: ctx.path_filter.clone(),
            hidden: Arc::default(),
        }
    }

    fn rel_of(&self, path: &Path) -> Option<String> {
        path.strip_prefix(&self.root).ok().map(slash)
    }

    /// Is the workspace-relative `rel` (a file, or a directory with everything below
    /// it) denied?
    pub(crate) fn denies(&self, rel: &str) -> bool {
        self.filter.is_denied(rel)
            || self.filter.is_denied(&if rel.is_empty() {
                PROBE.to_string()
            } else {
                format!("{rel}/{PROBE}")
            })
    }

    /// Refuse a request whose path, as written or after symlink resolution, is denied.
    /// `canonical` is the resolved absolute path.
    pub(crate) fn check_request(&self, requested: &str, canonical: &Path) -> Result<(), ToolError> {
        let lexical = lexical_rel(&self.root, requested);
        let denied =
            self.denies(&lexical) || self.rel_of(canonical).is_some_and(|rel| self.denies(&rel));
        if denied {
            Err(ToolError::Denied(format!(
                "`{requested}` is denied by a permissions rule"
            )))
        } else {
            Ok(())
        }
    }

    /// True (and counted) when the walked absolute path must be left out.
    pub(crate) fn hide(&self, path: &Path) -> bool {
        self.rel_of(path).is_some_and(|rel| self.hide_rel(&rel))
    }

    /// [`Self::hide`] for a workspace-relative path.
    pub(crate) fn hide_rel(&self, rel: &str) -> bool {
        let denied = self.denies(rel);
        if denied {
            self.hidden.lock().unwrap().insert(rel.to_string());
        }
        denied
    }

    /// The line to append to the output, empty when nothing was hidden.
    pub(crate) fn note(&self) -> String {
        match self.hidden.lock().unwrap().len() {
            0 => String::new(),
            1 => "(1 path hidden by permission rules)\n".into(),
            n => format!("({n} paths hidden by permission rules)\n"),
        }
    }
}

/// Files larger than this are generated or data, not source worth analysing.
pub(crate) const MAX_SCAN_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// A file whose first bytes contain NUL is binary.
const BINARY_SNIFF_BYTES: usize = 8000;

/// Text files of reasonable size: binaries and huge files are not worth comparing.
pub(crate) fn is_scannable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if meta.len() > MAX_SCAN_FILE_BYTES {
        return false;
    }
    let mut head = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(BINARY_SNIFF_BYTES as u64).read_to_end(&mut head))
        .is_ok_and(|_| !head.contains(&0))
}

/// Refuse a scan too big to hold in memory, with advice to narrow it.
pub(crate) fn check_budget(
    files: &[PathBuf],
    max_files: usize,
    max_bytes: u64,
) -> Result<(), ToolError> {
    let bytes: u64 = files
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum();
    if files.len() > max_files || bytes > max_bytes {
        return Err(ToolError::InvalidInput(format!(
            "{} files, {} MiB of text is too much to scan at once (limit {max_files} files, {} MiB); \
             narrow the path or use include/exclude",
            files.len(),
            bytes >> 20,
            max_bytes >> 20,
        )));
    }
    Ok(())
}

/// The regular files below `base` (or `base` itself when it is a file), sorted by path,
/// as chosen by [`builder`] and `opts`. `include` and `exclude` are rg-style globs.
pub(crate) fn collect_files(
    base: &Path,
    opts: WalkOpts,
    include: &[String],
    exclude: &[String],
    vis: &Visibility,
) -> Result<Vec<PathBuf>, String> {
    let mut globs = include.to_vec();
    globs.extend(exclude.iter().map(|g| format!("!{g}")));
    let mut files: Vec<PathBuf> = builder(base, opts, &globs, vis)?
        .build()
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(|e| e.into_path())
        .collect();
    files.sort();
    Ok(files)
}

/// A walker over `base` that honours ignore files (also outside a git repository), never
/// follows symlinks and never enters `.git`. `overrides` are rg-style globs: plain
/// patterns include, `!pattern` excludes.
pub(crate) fn builder(
    base: &Path,
    opts: WalkOpts,
    overrides: &[String],
    vis: &Visibility,
) -> Result<WalkBuilder, String> {
    let mut b = WalkBuilder::new(base);
    // Order matters: `standard_filters` also sets `hidden`.
    b.standard_filters(!opts.no_ignore)
        .hidden(!opts.hidden)
        .require_git(false)
        .git_global(false)
        .follow_links(false)
        .filter_entry({
            let vis = vis.clone();
            move |e| {
                e.file_name() != GIT_DIR
                    && !e
                        .file_name()
                        .to_str()
                        .is_some_and(|n| n.starts_with(TEMP_PREFIX))
                    && !vis.hide(e.path())
            }
        });
    if !overrides.is_empty() {
        let mut ob = OverrideBuilder::new(base);
        for g in overrides {
            ob.add(g).map_err(|e| format!("invalid glob `{g}`: {e}"))?;
        }
        b.overrides(ob.build().map_err(|e| format!("invalid globs: {e}"))?);
    }
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_scans_are_refused_with_advice() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<PathBuf> = (0..3)
            .map(|i| {
                let p = dir.path().join(format!("{i}.txt"));
                std::fs::write(&p, "x".repeat(2 << 20)).unwrap();
                p
            })
            .collect();
        assert!(check_budget(&files, 3, 6 << 20).is_ok());
        for (max_files, max_bytes) in [(2, u64::MAX), (3, 5 << 20)] {
            let err = check_budget(&files, max_files, max_bytes).unwrap_err();
            assert!(err.to_string().contains("narrow the path"), "{err}");
        }
    }
}
