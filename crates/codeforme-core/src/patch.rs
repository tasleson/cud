//! Which files a unified diff touches. The permission gate and `apply_patch` both use this
//! one parser, so the paths that are authorized are exactly the paths that get changed.

use diffy::patch_set::{FileOperation, ParseOptions, PatchKind, PatchSet};
use std::borrow::Cow;
use std::path::Path;

/// What a patch does to one path. Paths are workspace-relative as written in the patch,
/// with the `a/` and `b/` prefixes that diff tools add removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchOp {
    Create(String),
    Delete(String),
    Modify(String),
    Rename { from: String, to: String },
    Copy { from: String, to: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchFile {
    pub op: PatchOp,
    pub binary: bool,
}

impl PatchFile {
    /// Every path the operation reads or writes, source first.
    pub fn paths(&self) -> Vec<&str> {
        match &self.op {
            PatchOp::Create(p) | PatchOp::Delete(p) | PatchOp::Modify(p) => vec![p],
            PatchOp::Rename { from, to } | PatchOp::Copy { from, to } => vec![from, to],
        }
    }
}

/// Patches written on Windows (or pasted through tools that add `\r`) carry CRLF; the
/// parser and the hunk matcher work on `\n` only.
pub fn normalize_patch(patch: &str) -> Cow<'_, str> {
    if patch.contains("\r\n") {
        Cow::Owned(patch.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(patch)
    }
}

/// diffy's git mode only recognizes `diff --git` headers, so plain diffs need unidiff mode.
pub fn parse_options(patch: &str) -> ParseOptions {
    if patch.contains("diff --git ") {
        ParseOptions::gitdiff()
    } else {
        ParseOptions::unidiff()
    }
}

/// Strip a leading `a/` or `b/` that diff tools add, unless that directory really exists
/// in `root` (and the patch is not in git format, where the prefix is certain).
fn clean_path(root: &Path, raw: &str, prefix: &str, git: bool) -> String {
    let raw = raw.trim();
    match raw.strip_prefix(prefix) {
        Some(rest) if git || !root.join(prefix.trim_end_matches('/')).is_dir() => rest.to_string(),
        _ => raw.to_string(),
    }
}

/// Parse `patch` (already passed through [`normalize_patch`]) into one entry per file.
/// Git header-only changes (a new empty file, a pure rename) have no `---`/`+++` lines
/// and are included.
pub fn parse_patch(patch: &str, root: &Path) -> Result<Vec<PatchFile>, String> {
    let git = patch.contains("diff --git ");
    let mut files = Vec::new();
    for fp in PatchSet::parse(patch, parse_options(patch)) {
        let fp = fp.map_err(|e| e.to_string())?;
        let from = |p: &str| clean_path(root, p, "a/", git);
        let to = |p: &str| clean_path(root, p, "b/", git);
        let op = match fp.operation() {
            FileOperation::Create(p) => PatchOp::Create(to(p)),
            FileOperation::Delete(p) => PatchOp::Delete(from(p)),
            FileOperation::Modify { original, modified } => {
                let (o, m) = (from(original), to(modified));
                if o != m {
                    return Err(format!(
                        "patch changes the path {o} to {m} without a rename header; use git-style rename headers"
                    ));
                }
                PatchOp::Modify(o)
            }
            FileOperation::Rename { from: f, to: t } => PatchOp::Rename {
                from: from(f),
                to: to(t),
            },
            FileOperation::Copy { from: f, to: t } => PatchOp::Copy {
                from: from(f),
                to: to(t),
            },
        };
        files.push(PatchFile {
            op,
            binary: matches!(fp.patch(), PatchKind::Binary(_)),
        });
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ops(patch: &str) -> Result<Vec<PatchOp>, String> {
        parse_patch(&normalize_patch(patch), Path::new("/nonexistent-root"))
            .map(|v| v.into_iter().map(|f| f.op).collect())
    }

    #[test]
    fn extracts_paths_for_every_header_style() {
        let s = |x: &str| x.to_string();
        let cases: Vec<(&str, Vec<PatchOp>)> = vec![
            (
                "--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-a\n+b\n",
                vec![PatchOp::Modify(s("x.rs"))],
            ),
            (
                "--- x.rs\t2024-01-01\n+++ x.rs\t2024-01-02\n@@ -1 +1 @@\n-a\n+b\n",
                vec![PatchOp::Modify(s("x.rs"))],
            ),
            (
                "--- /dev/null\n+++ b/new/y.rs\n@@ -0,0 +1 @@\n+z\n",
                vec![PatchOp::Create(s("new/y.rs"))],
            ),
            // header-only: no ---/+++ lines at all
            (
                "diff --git a/empty.txt b/empty.txt\nnew file mode 100644\nindex 0000000..e69de29\n",
                vec![PatchOp::Create(s("empty.txt"))],
            ),
            (
                "diff --git a/old.txt b/moved/new.txt\nsimilarity index 100%\nrename from old.txt\nrename to moved/new.txt\n",
                vec![PatchOp::Rename {
                    from: s("old.txt"),
                    to: s("moved/new.txt"),
                }],
            ),
            (
                "diff --git a/gone.txt b/gone.txt\ndeleted file mode 100644\nindex e69de29..0000000\n",
                vec![PatchOp::Delete(s("gone.txt"))],
            ),
            // CRLF patch text parses the same
            (
                "--- a/x.rs\r\n+++ b/x.rs\r\n@@ -1 +1 @@\r\n-a\r\n+b\r\n",
                vec![PatchOp::Modify(s("x.rs"))],
            ),
        ];
        for (patch, want) in cases {
            assert_eq!(ops(patch).unwrap(), want, "{patch:?}");
        }
        assert!(ops("--- a/x\n+++ b/y\n@@ -1 +1 @@\n-a\n+b\n").is_err());
    }
}
