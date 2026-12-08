//! Notice when a shell command modifies the parts of `.git` (the workspace's, those of
//! repositories nested below it, and submodules') that can run code or change
//! what git does: hooks, `config`, `info/` and `HEAD`.
//!
//! The Landlock sandbox cannot take `.git` out of the writable workspace, so `bash` can
//! write there. Before a command runs the watched files are recorded (a fingerprint, the
//! permission bits and, for files that are small enough, their content); afterwards the
//! two states are compared. Differences are reported in the tool output and the previous
//! content is handed to the recorder, so that `codeforme undo` can put it back.

use crate::env::SavedFile;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const GIT_DIR: &str = ".git";
/// Files directly inside these `.git` subdirectories are watched.
pub(crate) const WATCHED_DIRS: &[&str] = &["hooks", "info"];
/// Single files of `.git` that are watched.
pub(crate) const WATCHED_FILES: &[&str] = &["config", "HEAD"];
/// Submodule repositories live under `.git/modules/<name>/`.
const MODULES_DIR: &str = "modules";
/// Nested repositories are looked for this many directories below the workspace root.
pub(crate) const MAX_NEST: usize = 3;
/// Not searched for nested repositories.
pub(crate) const SKIP_DIRS: &[&str] = &["target", "node_modules"];
/// Directories visited while looking for nested repositories, as a bound on the work.
const MAX_SCANNED_DIRS: usize = 5000;
/// Hooks with this suffix are git's inert examples.
const SAMPLE_SUFFIX: &str = ".sample";
/// Larger files are fingerprinted but not kept, so they are reported but cannot be undone.
const MAX_SAVED_BYTES: u64 = 1024 * 1024;
const PERMISSION_BITS: u32 = 0o777;
/// Warnings listed individually before the rest is summarized.
const MAX_LISTED: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    fingerprint: u64,
    mode: u32,
    /// `None` when too large or not a regular file.
    saved: Option<SavedFile>,
    regular: bool,
}

/// What a command did to one watched file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    Created,
    Modified,
    Deleted,
}

#[derive(Debug)]
pub(crate) struct Changed {
    pub path: PathBuf,
    pub what: Change,
    /// What was there before, when it can be restored (`None` for a created file, which
    /// undo deletes).
    pub before: Option<SavedFile>,
    /// Whether undo can put the old state back.
    pub restorable: bool,
    /// Content now (absent for a deleted file).
    pub after: Option<Vec<u8>>,
}

pub(crate) struct GitSnapshot {
    root: PathBuf,
    files: BTreeMap<PathBuf, State>,
}

fn fingerprint(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    h ^ bytes.len() as u64
}

fn read_state(path: &Path) -> Option<State> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::symlink_metadata(path).ok()?;
    let mode = meta.permissions().mode() & PERMISSION_BITS;
    if !meta.is_file() {
        // a link or special file: its target (or type) is what matters
        let target = fs::read_link(path)
            .map(|t| t.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Some(State {
            fingerprint: fingerprint(target.as_bytes()) ^ 1,
            mode,
            saved: None,
            regular: false,
        });
    }
    let bytes = fs::read(path).ok()?;
    Some(State {
        fingerprint: fingerprint(&bytes),
        mode,
        saved: (meta.len() <= MAX_SAVED_BYTES).then_some(SavedFile {
            content: bytes,
            mode,
        }),
        regular: true,
    })
}

/// Files directly inside `dir`, except git's inert `*.sample` hooks.
fn files_in(dir: &Path, skip_samples: bool, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !(skip_samples && name.ends_with(SAMPLE_SUFFIX))
            && !e.file_type().is_ok_and(|t| t.is_dir())
        {
            out.push(dir.join(name));
        }
    }
}

/// The watched files of one `.git` directory: `config`, `HEAD`, `hooks/*`, `info/*`, and
/// `config` and `hooks/*` of each submodule under `modules/`.
fn watched_paths(git: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = WATCHED_FILES.iter().map(|f| git.join(f)).collect();
    for dir in WATCHED_DIRS {
        files_in(&git.join(dir), *dir == "hooks", &mut out);
    }
    if let Ok(rd) = fs::read_dir(git.join(MODULES_DIR)) {
        for m in rd
            .flatten()
            .filter(|m| m.file_type().is_ok_and(|t| t.is_dir()))
        {
            out.push(m.path().join("config"));
            files_in(&m.path().join("hooks"), true, &mut out);
        }
    }
    out
}

/// The `.git` directories to watch: the workspace's own, and those of repositories nested
/// at most [`MAX_NEST`] directories below it. `target/` and `node_modules/` are not
/// searched, links are not followed, and a `.git` that is a file (a `gitdir:` pointer
/// that may lead outside the workspace) is ignored.
fn git_dirs(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut queue = std::collections::VecDeque::from([(root.to_path_buf(), 0usize)]);
    let mut scanned = 0;
    while let Some((dir, depth)) = queue.pop_front() {
        scanned += 1;
        if scanned > MAX_SCANNED_DIRS {
            break;
        }
        let git = dir.join(GIT_DIR);
        if fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir()) {
            found.push(git);
        }
        if depth >= MAX_NEST {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = rd
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter(|e| {
                let n = e.file_name();
                n != GIT_DIR && !SKIP_DIRS.iter().any(|s| n == *s)
            })
            .map(|e| e.path())
            .collect();
        children.sort();
        queue.extend(children.into_iter().map(|c| (c, depth + 1)));
    }
    found
}

/// Is `names`, a path relative to the workspace root, one of the watched files? The shapes
/// are exactly those [`GitSnapshot`] records, and nothing else: undo uses this to decide
/// which paths inside `.git` it may ever write.
pub(crate) fn is_watched_rel(names: &[&std::ffi::OsStr]) -> bool {
    let Some(k) = names.iter().position(|n| *n == GIT_DIR) else {
        return false;
    };
    let prefix_ok = k <= MAX_NEST
        && names[..k]
            .iter()
            .all(|n| !n.eq_ignore_ascii_case(GIT_DIR) && !SKIP_DIRS.iter().any(|s| *n == *s));
    if !prefix_ok {
        return false;
    }
    let tail: Vec<Option<&str>> = names[k + 1..].iter().map(|n| n.to_str()).collect();
    match tail.as_slice() {
        [Some(f)] => WATCHED_FILES.contains(f),
        [Some(d), Some(_)] => WATCHED_DIRS.contains(d),
        [Some(MODULES_DIR), Some(_), Some("config")] => true,
        [Some(MODULES_DIR), Some(_), Some("hooks"), Some(_)] => true,
        _ => false,
    }
}

impl GitSnapshot {
    /// Record the watched files of every `.git` directory found (see [`git_dirs`]).
    pub(crate) fn take(root: &Path) -> GitSnapshot {
        let files = git_dirs(root)
            .iter()
            .flat_map(|git| watched_paths(git))
            .filter_map(|p| read_state(&p).map(|s| (p, s)))
            .collect();
        GitSnapshot {
            root: root.to_path_buf(),
            files,
        }
    }

    /// What changed between this snapshot and now, in path order.
    pub(crate) fn changes(&self) -> Vec<Changed> {
        let now = GitSnapshot::take(&self.root);
        let mut paths: Vec<&PathBuf> = self.files.keys().chain(now.files.keys()).collect();
        paths.sort();
        paths.dedup();
        paths
            .into_iter()
            .filter_map(|p| {
                let (old, new) = (self.files.get(p), now.files.get(p));
                let what = match (old, new) {
                    (None, None) => return None,
                    (Some(a), Some(b)) if a.fingerprint == b.fingerprint && a.mode == b.mode => {
                        return None;
                    }
                    (None, Some(_)) => Change::Created,
                    (Some(_), None) => Change::Deleted,
                    (Some(_), Some(_)) => Change::Modified,
                };
                let restorable = old.is_none_or(|o| o.saved.is_some());
                Some(Changed {
                    path: p.clone(),
                    what,
                    before: old.and_then(|o| o.saved.clone()),
                    restorable,
                    after: new.and_then(|n| fs::read(p).ok().filter(|_| n.regular)),
                })
            })
            .collect()
    }
}

/// The warning lines for `changes`, relative to `root`.
pub(crate) fn warnings(root: &Path, changes: &[Changed]) -> Vec<String> {
    let mut lines: Vec<String> = changes
        .iter()
        .take(MAX_LISTED)
        .map(|c| {
            let shown = c.path.strip_prefix(root).unwrap_or(&c.path).display();
            let verb = match c.what {
                Change::Created => "created",
                Change::Modified => "modified",
                Change::Deleted => "deleted",
            };
            let note = if c.restorable {
                ""
            } else {
                "; it is too large or not a plain file, so `codeforme undo` cannot restore it"
            };
            format!("[warning: this command {verb} {shown}{note}]")
        })
        .collect();
    if changes.len() > MAX_LISTED {
        lines.push(format!(
            "[warning: and {} more files in .git]",
            changes.len() - MAX_LISTED
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let git = dir.path().join(GIT_DIR);
        fs::create_dir_all(git.join("hooks")).unwrap();
        fs::create_dir_all(git.join("info")).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(git.join("config"), "[core]\n").unwrap();
        fs::write(git.join("hooks/pre-commit.sample"), "#!/bin/sh\n").unwrap();
        fs::write(git.join("info/exclude"), "x\n").unwrap();
        dir
    }

    fn summary(root: &Path, snap: &GitSnapshot) -> Vec<String> {
        snap.changes()
            .iter()
            .map(|c| {
                format!(
                    "{:?} {} restorable={}",
                    c.what,
                    c.path.strip_prefix(root).unwrap().display(),
                    c.restorable
                )
            })
            .collect()
    }

    #[test]
    fn changes_to_watched_files_are_found() {
        // (what the "command" does, expected changes)
        type Edit = fn(&Path);
        let cases: Vec<(&str, Edit, Vec<&str>)> = vec![
            ("nothing", |_| {}, vec![]),
            (
                "new hook",
                |g| fs::write(g.join("hooks/pre-commit"), "#!/bin/sh\nid\n").unwrap(),
                vec!["Created .git/hooks/pre-commit restorable=true"],
            ),
            (
                "edited config",
                |g| fs::write(g.join("config"), "[alias]\n").unwrap(),
                vec!["Modified .git/config restorable=true"],
            ),
            (
                "edited HEAD and info",
                |g| {
                    fs::write(g.join("HEAD"), "ref: refs/heads/x\n").unwrap();
                    fs::write(g.join("info/attributes"), "* filter=x\n").unwrap();
                },
                vec![
                    "Modified .git/HEAD restorable=true",
                    "Created .git/info/attributes restorable=true",
                ],
            ),
            (
                "chmod of a hook",
                |g| {
                    fs::write(g.join("hooks/post-commit"), "x").unwrap();
                    fs::set_permissions(
                        g.join("hooks/post-commit"),
                        fs::Permissions::from_mode(0o755),
                    )
                    .unwrap();
                },
                vec!["Created .git/hooks/post-commit restorable=true"],
            ),
            (
                "deleted exclude",
                |g| fs::remove_file(g.join("info/exclude")).unwrap(),
                vec!["Deleted .git/info/exclude restorable=true"],
            ),
            (
                "sample hooks are inert",
                |g| fs::write(g.join("hooks/pre-commit.sample"), "changed").unwrap(),
                vec![],
            ),
            (
                "objects are not watched",
                |g| {
                    fs::create_dir_all(g.join("objects")).unwrap();
                    fs::write(g.join("objects/x"), "y").unwrap();
                    fs::write(g.join("index"), "y").unwrap();
                },
                vec![],
            ),
            (
                "oversized config",
                |g| fs::write(g.join("config"), vec![b'x'; 2 * 1024 * 1024]).unwrap(),
                vec!["Modified .git/config restorable=true"],
            ),
        ];
        for (name, edit, want) in cases {
            let dir = repo();
            let snap = GitSnapshot::take(dir.path());
            edit(&dir.path().join(GIT_DIR));
            assert_eq!(summary(dir.path(), &snap), want, "{name}");
        }
    }

    #[test]
    fn mode_only_changes_count_and_large_old_files_are_not_restorable() {
        let dir = repo();
        let git = dir.path().join(GIT_DIR);
        fs::write(git.join("hooks/pre-push"), "x").unwrap();
        fs::write(git.join("info/big"), vec![b'x'; 2 * 1024 * 1024]).unwrap();
        let snap = GitSnapshot::take(dir.path());
        fs::set_permissions(
            git.join("hooks/pre-push"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::write(git.join("info/big"), "small").unwrap();
        assert_eq!(
            summary(dir.path(), &snap),
            [
                "Modified .git/hooks/pre-push restorable=true",
                "Modified .git/info/big restorable=false"
            ]
        );
        let w = warnings(dir.path(), &snap.changes());
        assert_eq!(w[0], "[warning: this command modified .git/hooks/pre-push]");
        assert!(w[1].contains("cannot restore"), "{w:?}");
    }

    #[test]
    fn no_git_directory_or_a_gitdir_file_watches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(GitSnapshot::take(dir.path()).changes().is_empty());
        fs::write(dir.path().join(GIT_DIR), "gitdir: ../elsewhere\n").unwrap();
        let snap = GitSnapshot::take(dir.path());
        assert!(snap.files.is_empty());
    }

    #[test]
    fn many_warnings_are_summarized() {
        let dir = repo();
        let snap = GitSnapshot::take(dir.path());
        for i in 0..15 {
            fs::write(dir.path().join(GIT_DIR).join(format!("hooks/h{i:02}")), "x").unwrap();
        }
        let w = warnings(dir.path(), &snap.changes());
        assert_eq!(w.len(), MAX_LISTED + 1);
        assert_eq!(w[MAX_LISTED], "[warning: and 5 more files in .git]");
    }

    #[test]
    fn nested_repositories_and_submodules_are_watched_within_bounds() {
        let dir = repo();
        let root = dir.path();
        // (workspace-relative .git parent, watched?)
        let spots = [
            ("a", true),
            ("a/b/c", true),
            ("a/b/c/d", false), // four levels down
            ("target/x", false),
            ("node_modules/pkg", false),
            ("a/target/x", false),
        ];
        for (spot, _) in spots {
            fs::create_dir_all(root.join(spot).join(GIT_DIR).join("hooks")).unwrap();
        }
        fs::create_dir_all(root.join(GIT_DIR).join("modules/sub/hooks")).unwrap();
        fs::create_dir_all(root.join(GIT_DIR).join("modules/sub/objects")).unwrap();
        let snap = GitSnapshot::take(root);
        for (spot, _) in spots {
            let p = root.join(spot).join(GIT_DIR);
            fs::write(p.join("hooks/pre-commit"), "x").unwrap();
            fs::write(p.join("config"), "y").unwrap();
        }
        let m = root.join(GIT_DIR).join("modules/sub");
        fs::write(m.join("hooks/post-merge"), "x").unwrap();
        fs::write(m.join("config"), "y").unwrap();
        fs::write(m.join("HEAD"), "z").unwrap(); // not watched for submodules
        fs::write(m.join("objects/o"), "z").unwrap();
        let got: Vec<String> = snap
            .changes()
            .iter()
            .map(|c| c.path.strip_prefix(root).unwrap().display().to_string())
            .collect();
        let mut want: Vec<String> = [
            "a/.git/config",
            "a/.git/hooks/pre-commit",
            "a/b/c/.git/config",
            "a/b/c/.git/hooks/pre-commit",
            ".git/modules/sub/config",
            ".git/modules/sub/hooks/post-merge",
        ]
        .map(String::from)
        .to_vec();
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn watched_shapes_for_undo() {
        use std::ffi::OsStr;
        // (relative path, watched)
        for (path, want) in [
            (".git/config", true),
            (".git/HEAD", true),
            (".git/hooks/pre-commit", true),
            (".git/info/exclude", true),
            ("a/b/c/.git/hooks/x", true),
            ("a/.git/config", true),
            (".git/modules/m/config", true),
            (".git/modules/m/hooks/x", true),
            ("a/b/c/d/.git/config", false),
            ("target/.git/config", false),
            ("a/node_modules/b/.git/config", false),
            ("a/.GIT/config", false),
            (".git/index", false),
            (".git/objects/ab", false),
            (".git/hooks/sub/x", false),
            (".git/modules/m/HEAD", false),
            (".git/modules/m/hooks/sub/x", false),
            (".git/modules/m/info/exclude", false),
            (".git/modules/config", false),
            (".git/.git/config", false),
            ("src/a.txt", false),
        ] {
            let names: Vec<&OsStr> = path.split('/').map(OsStr::new).collect();
            assert_eq!(is_watched_rel(&names), want, "{path}");
        }
    }
}
