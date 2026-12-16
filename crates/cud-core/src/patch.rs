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

/// Header lines that carry a file mode in git-style patches.
const MODE_HEADERS: &[&str] = &[
    "old mode ",
    "new mode ",
    "new file mode ",
    "deleted file mode ",
];
/// `100644` and `100755`: the only regular-file modes the diff parser accepts.
const MODE_PLAIN: &str = "100644";
const MODE_EXECUTABLE: &str = "100755";
/// File type bits of an octal mode, and the value for a regular file.
const TYPE_MASK: u32 = 0o170_000;
const TYPE_REGULAR: u32 = 0o100_000;
const PERMISSION_MASK: u32 = 0o777;

/// A regular-file mode other than `100644`/`100755` (`100600`, `100664`, ...), which the
/// parser would reject, reduced to the one of those two with the same executable bit.
fn simplified_mode(mode: &str) -> Option<&'static str> {
    let value = u32::from_str_radix(mode, 8).ok()?;
    if mode == MODE_PLAIN || mode == MODE_EXECUTABLE || value & TYPE_MASK != TYPE_REGULAR {
        return None;
    }
    Some(if value & 0o111 != 0 {
        MODE_EXECUTABLE
    } else {
        MODE_PLAIN
    })
}

/// Patches written on Windows (or pasted through tools that add `\r`) carry CRLF; the
/// parser and the hunk matcher work on `\n` only. Unusual regular-file modes in git
/// headers are folded into `100644`/`100755` so that they do not fail the parse; read them
/// with [`created_file_modes`] before they are lost.
pub fn normalize_patch(patch: &str) -> Cow<'_, str> {
    let mut text = Cow::Borrowed(patch);
    if patch.contains("\r\n") {
        text = Cow::Owned(patch.replace("\r\n", "\n"));
    }
    let header_mode = |line: &str| -> Option<(&'static str, &str)> {
        let prefix = MODE_HEADERS.iter().find(|p| line.starts_with(*p))?;
        let simple = simplified_mode(line[prefix.len()..].trim())?;
        Some((simple, *prefix))
    };
    if text.lines().any(|l| header_mode(l).is_some()) {
        let mut out = String::with_capacity(text.len());
        for line in text.split_inclusive('\n') {
            match header_mode(line.trim_end_matches('\n')) {
                Some((simple, prefix)) => {
                    out.push_str(prefix);
                    out.push_str(simple);
                    out.push('\n');
                }
                None => out.push_str(line),
            }
        }
        text = Cow::Owned(out);
    }
    text
}

/// The permission bits of the file each `diff --git` block creates (`new file mode`),
/// in patch order, `None` for blocks that create nothing or a non-regular file. Pass the
/// patch as received, before [`normalize_patch`].
pub fn created_file_modes(patch: &str) -> Vec<Option<u32>> {
    let mut modes: Vec<Option<u32>> = Vec::new();
    for line in patch.lines() {
        if line.starts_with("diff --git ") {
            modes.push(None);
        } else if let Some(mode) = line.strip_prefix("new file mode ")
            && let Some(slot) = modes.last_mut()
            && let Ok(value) = u32::from_str_radix(mode.trim(), 8)
            && value & TYPE_MASK == TYPE_REGULAR
        {
            *slot = Some(value & PERMISSION_MASK);
        }
    }
    modes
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

    #[test]
    fn unusual_regular_modes_parse_and_are_reported() {
        let new_file = |mode: &str| {
            format!(
                "diff --git a/f b/f\nnew file mode {mode}\nindex 0000000..e69de29\n--- /dev/null\n+++ b/f\n@@ -0,0 +1 @@\n+x\n"
            )
        };
        // (mode as written, expected permission bits)
        for (mode, want) in [
            ("100644", Some(0o644)),
            ("100755", Some(0o755)),
            ("100600", Some(0o600)),
            ("100664", Some(0o664)),
            ("100700", Some(0o700)),
            ("104755", Some(0o755)),
            ("120000", None),
            ("garbage", None),
        ] {
            let patch = new_file(mode);
            assert_eq!(created_file_modes(&patch), vec![want], "{mode}");
            if want.is_some() {
                assert_eq!(
                    ops(&patch).unwrap(),
                    vec![PatchOp::Create("f".into())],
                    "{mode}"
                );
            }
        }
        // one entry per diff --git block, in order
        let two = format!(
            "{}diff --git a/g b/g\n--- a/g\n+++ b/g\n@@ -1 +1 @@\n-a\n+b\n",
            new_file("100755")
        );
        assert_eq!(created_file_modes(&two), vec![Some(0o755), None]);
        assert!(created_file_modes("--- a/x\n+++ b/x\n").is_empty());
    }
}
