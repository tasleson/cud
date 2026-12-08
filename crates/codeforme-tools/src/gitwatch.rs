//! Notice when a shell command modifies the parts of `.git` that can run code or change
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

fn watched_paths(git: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = WATCHED_FILES.iter().map(|f| git.join(f)).collect();
    for dir in WATCHED_DIRS {
        let Ok(rd) = fs::read_dir(git.join(dir)) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if !(*dir == "hooks" && name.ends_with(SAMPLE_SUFFIX))
                && !e.file_type().is_ok_and(|t| t.is_dir())
            {
                out.push(git.join(dir).join(&*name));
            }
        }
    }
    out
}

impl GitSnapshot {
    /// Record the watched files of `root/.git`, which must be a real directory (not a
    /// `gitdir:` file or a link, which would lead outside the workspace).
    pub(crate) fn take(root: &Path) -> GitSnapshot {
        let git = root.join(GIT_DIR);
        let is_real_dir = fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir());
        let files = if is_real_dir {
            watched_paths(&git)
                .into_iter()
                .filter_map(|p| read_state(&p).map(|s| (p, s)))
                .collect()
        } else {
            BTreeMap::new()
        };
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
}
