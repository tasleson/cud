//! `apply_patch`: apply a unified diff (possibly multi-file) atomically.
//!
//! Parsing uses `diffy` (unified and git-extended formats, create/delete/rename). Applying
//! is done here because diffy's applier matches context exactly: this one also tolerates
//! whitespace-only differences and, like GNU patch, a little fuzz (ignoring up to
//! [`MAX_FUZZ`] context lines at each end of a hunk), and searches the whole file for the
//! nearest match so shifted line numbers are fine.

use crate::env::ToolEnv;
use crate::fsutil::resolve_for_write;
use crate::textfile::{MAX_EDIT_BYTES, TextFile};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput};
use diffy::patch_set::{FileOperation, ParseOptions, PatchKind, PatchSet};
use diffy::{Hunk, Line};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

pub const MAX_FUZZ: usize = 2;
const MAX_PATCH_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    patch: String,
}

pub struct ApplyPatch {
    env: Arc<ToolEnv>,
}

impl ApplyPatch {
    pub fn new(env: Arc<ToolEnv>) -> ApplyPatch {
        ApplyPatch { env }
    }
}

#[async_trait]
impl Tool for ApplyPatch {
    fn name(&self) -> &str {
        "apply_patch"
    }

    fn description(&self) -> &str {
        "Apply a unified diff (as produced by `git diff` or `diff -u`) to one or more files. Supports creating, \
         deleting and renaming files. Hunks may be offset from their stated line numbers and may differ slightly \
         in whitespace or outer context lines. All-or-nothing: if any hunk fails to apply, no file is changed. \
         Paths are relative to the workspace root (a/ and b/ prefixes are stripped)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "patch": {"type": "string", "description": "The unified diff text."}
            },
            "required": ["patch"],
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let Input { patch } = ToolError::parse_input(input)?;
        if patch.len() > MAX_PATCH_BYTES {
            return Err(ToolError::InvalidInput(format!(
                "patch is larger than {MAX_PATCH_BYTES} bytes"
            )));
        }
        let plan = parse_plan(&patch, ctx)?;
        let paths: Vec<PathBuf> = plan.touched().cloned().collect();
        let _guard = self.env.lock(&paths).await;
        let env = self.env.clone();
        let root = ctx.workspace_root.clone();
        tokio::task::spawn_blocking(move || execute(&env, &root, plan, &patch))
            .await
            .map_err(|e| ToolError::Failed(format!("patch task failed: {e}")))?
    }
}

/// What to do to one path.
enum Action {
    Create,
    Delete,
    Modify,
    Rename { to: PathBuf, to_shown: String },
}

struct FileJob {
    path: PathBuf,
    shown: String,
    action: Action,
    /// Index into the parsed patch set.
    index: usize,
}

struct Plan {
    jobs: Vec<FileJob>,
}

impl Plan {
    fn touched(&self) -> impl Iterator<Item = &PathBuf> {
        self.jobs.iter().flat_map(|j| {
            let to = match &j.action {
                Action::Rename { to, .. } => Some(to),
                _ => None,
            };
            std::iter::once(&j.path).chain(to)
        })
    }
}

/// Strip a leading `a/` or `b/` that diff tools add, unless that directory really exists.
fn clean_path(root: &std::path::Path, raw: &str, prefix: &str, git: bool) -> String {
    let raw = raw.trim();
    match raw.strip_prefix(prefix) {
        Some(rest) if git || !root.join(prefix.trim_end_matches('/')).is_dir() => rest.to_string(),
        _ => raw.to_string(),
    }
}

fn parse_plan(patch: &str, ctx: &ToolContext) -> Result<Plan, ToolError> {
    let git = patch.contains("diff --git ");
    let set = PatchSet::parse(patch, parse_options(patch));
    let mut jobs = Vec::new();
    for (index, fp) in set.enumerate() {
        let fp = fp.map_err(parse_error)?;
        if matches!(fp.patch(), PatchKind::Binary(_)) {
            return Err(ToolError::InvalidInput(
                "binary patches are not supported".into(),
            ));
        }
        let root = &ctx.workspace_root;
        let job = match fp.operation() {
            FileOperation::Create(p) => (clean_path(root, p, "b/", git), Action::Create, None),
            FileOperation::Delete(p) => (clean_path(root, p, "a/", git), Action::Delete, None),
            FileOperation::Modify { original, modified } => {
                let o = clean_path(root, original, "a/", git);
                let m = clean_path(root, modified, "b/", git);
                if o != m {
                    return Err(ToolError::InvalidInput(format!(
                        "patch changes the path {o} to {m} without a rename header; use git-style rename headers"
                    )));
                }
                (o, Action::Modify, None)
            }
            FileOperation::Rename { from, to } => {
                let to = clean_path(root, to, "b/", git);
                let p = resolve_for_write(root, &to)?;
                (
                    clean_path(root, from, "a/", git),
                    Action::Rename {
                        to: p,
                        to_shown: to,
                    },
                    None::<()>,
                )
            }
            FileOperation::Copy { .. } => {
                return Err(ToolError::InvalidInput(
                    "copy patches are not supported".into(),
                ));
            }
        };
        let (shown, action, _) = job;
        let path = resolve_for_write(root, &shown)?;
        jobs.push(FileJob {
            path,
            shown,
            action,
            index,
        });
    }
    if jobs.is_empty() {
        return Err(ToolError::InvalidInput(
            "patch contains no file changes; expected unified diff with ---/+++ headers and @@ hunks".into(),
        ));
    }
    Ok(Plan { jobs })
}

/// diffy's git mode only recognizes `diff --git` headers, so plain diffs need unidiff mode.
fn parse_options(patch: &str) -> ParseOptions {
    if patch.contains("diff --git ") {
        ParseOptions::gitdiff()
    } else {
        ParseOptions::unidiff()
    }
}

fn parse_error(e: impl std::fmt::Display) -> ToolError {
    ToolError::InvalidInput(format!(
        "cannot parse patch: {e}; expected a unified diff with ---/+++ headers and @@ hunks"
    ))
}

/// A file as it will be after the patch: `None` = deleted.
type Planned = BTreeMap<PathBuf, Option<TextFile>>;

fn load(path: &PathBuf, shown: &str, planned: &Planned) -> Result<Option<TextFile>, ToolError> {
    if let Some(p) = planned.get(path) {
        return Ok(p.clone());
    }
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() <= MAX_EDIT_BYTES => {
            let bytes = std::fs::read(path)
                .map_err(|e| ToolError::Failed(format!("cannot read {shown}: {e}")))?;
            TextFile::decode(bytes, shown).map(Some)
        }
        Ok(m) if m.is_file() => Err(ToolError::Failed(format!("{shown} is too large to patch"))),
        Ok(_) => Err(ToolError::Failed(format!("{shown} is not a regular file"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ToolError::Failed(format!("cannot read {shown}: {e}"))),
    }
}

fn execute(
    env: &Arc<ToolEnv>,
    _root: &std::path::Path,
    plan: Plan,
    patch: &str,
) -> Result<ToolOutput, ToolError> {
    // Phase 1: compute every result in memory. Nothing is written if any step fails.
    let set: Vec<_> = PatchSet::parse(patch, parse_options(patch))
        .collect::<Result<_, _>>()
        .map_err(parse_error)?;
    let mut planned: Planned = BTreeMap::new();
    let mut report = Vec::new();
    for job in &plan.jobs {
        let fp = &set[job.index];
        let text = fp.patch().as_text().expect("binary rejected earlier");
        let current = load(&job.path, &job.shown, &planned)?;
        let (base, dest, dest_shown): (TextFile, PathBuf, String) = match &job.action {
            Action::Create => {
                if current.is_some() {
                    return Err(ToolError::Failed(format!(
                        "{} already exists; the patch would create it",
                        job.shown
                    )));
                }
                (
                    TextFile::from_new(String::new()),
                    job.path.clone(),
                    job.shown.clone(),
                )
            }
            Action::Delete | Action::Modify | Action::Rename { .. } => {
                let Some(cur) = current else {
                    return Err(ToolError::Failed(format!(
                        "{} does not exist; cannot patch it",
                        job.shown
                    )));
                };
                match &job.action {
                    Action::Rename { to, to_shown } => (cur, to.clone(), to_shown.clone()),
                    _ => (cur, job.path.clone(), job.shown.clone()),
                }
            }
        };
        let mut body = base.body.clone();
        let mut notes = Vec::new();
        for (i, hunk) in text.hunks().iter().enumerate() {
            let note = apply_hunk(&mut body, hunk, i + 1).map_err(|why| {
                ToolError::Failed(format!("{}: {why}. No files were changed.", job.shown))
            })?;
            notes.extend(note);
        }
        let result = TextFile { body, ..base };
        match &job.action {
            Action::Delete => {
                if !result.body.is_empty() {
                    return Err(ToolError::Failed(format!(
                        "{}: the patch deletes the file but its content differs from the patch. No files were changed.",
                        job.shown
                    )));
                }
                planned.insert(job.path.clone(), None);
                report.push(format!("deleted {}", job.shown));
            }
            Action::Rename { .. } => {
                if dest != job.path && load(&dest, &dest_shown, &planned)?.is_some() {
                    return Err(ToolError::Failed(format!(
                        "{dest_shown} already exists; cannot rename onto it"
                    )));
                }
                planned.insert(job.path.clone(), None);
                planned.insert(dest, Some(result));
                report.push(format!("renamed {} -> {dest_shown}", job.shown));
            }
            Action::Create => {
                planned.insert(dest, Some(result));
                report.push(format!("created {}", job.shown));
            }
            Action::Modify => {
                planned.insert(dest, Some(result));
                report.push(format!("modified {}", job.shown));
            }
        }
        report.extend(notes.into_iter().map(|n| format!("  {}: {n}", job.shown)));
    }

    // Phase 2: write. Restore everything on a failure part-way.
    let mut originals: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    let write_all = || -> Result<(), ToolError> {
        for (path, state) in &planned {
            let before = std::fs::read(path).ok();
            originals.push((path.clone(), before));
            let shown = path.display().to_string();
            match state {
                Some(file) => {
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| {
                            ToolError::Failed(format!("cannot create directories for {shown}: {e}"))
                        })?;
                    }
                    env.commit(path, &file.encode(), &shown)?;
                }
                None => {
                    env.recorder().before_write(path).map_err(|e| {
                        ToolError::Failed(format!("cannot checkpoint {shown}: {e}"))
                    })?;
                    std::fs::remove_file(path)
                        .map_err(|e| ToolError::Failed(format!("cannot delete {shown}: {e}")))?;
                }
            }
        }
        Ok(())
    };
    let mut write_all = write_all;
    if let Err(e) = write_all() {
        for (path, before) in originals.into_iter().rev() {
            let _ = match before {
                Some(bytes) => crate::fsutil::atomic_write(&path, &bytes),
                None => std::fs::remove_file(&path),
            };
        }
        return Err(ToolError::Failed(format!("{e}; changes were rolled back")));
    }
    Ok(ToolOutput::text(format!(
        "Applied patch to {} file{}:\n{}\n",
        plan.jobs.len(),
        if plan.jobs.len() == 1 { "" } else { "s" },
        report.join("\n")
    )))
}

/// Compare ignoring trailing whitespace and the line terminator.
fn loose_eq(a: &str, b: &str) -> bool {
    a.trim_end() == b.trim_end()
}

/// Apply one hunk to `body` in place. Returns a note when it needed an offset, fuzz or
/// whitespace tolerance.
fn apply_hunk(
    body: &mut String,
    hunk: &Hunk<'_, str>,
    number: usize,
) -> Result<Option<String>, String> {
    let lines = hunk.lines();
    let image: Vec<&str> = body.split_inclusive('\n').collect();
    let lead = lines
        .iter()
        .take_while(|l| matches!(l, Line::Context(_)))
        .count();
    let trail = lines
        .iter()
        .rev()
        .take_while(|l| matches!(l, Line::Context(_)))
        .count();
    let expected = hunk.old_range().start().saturating_sub(1);

    for fuzz in 0..=MAX_FUZZ {
        let skip_l = fuzz.min(lead);
        let skip_t = fuzz.min(trail.saturating_sub(if lead == lines.len() { skip_l } else { 0 }));
        if fuzz > 0 && skip_l == 0 && skip_t == 0 {
            break;
        }
        let active = &lines[skip_l..lines.len() - skip_t];
        let pre: Vec<&str> = active
            .iter()
            .filter_map(|l| match l {
                Line::Context(s) | Line::Delete(s) => Some(*s),
                Line::Insert(_) => None,
            })
            .collect();
        let want_at = expected + skip_l;
        for loose in [false, true] {
            let matches_at = |pos: usize| {
                image.get(pos..pos + pre.len()).is_some_and(|w| {
                    w.iter()
                        .zip(&pre)
                        .all(|(a, b)| if loose { loose_eq(a, b) } else { a == b })
                })
            };
            let found = if pre.is_empty() {
                // pure insertion without context: trust the stated position
                (fuzz == 0 && !loose).then_some(want_at.min(image.len()))
            } else {
                nearest(want_at.min(image.len()), image.len(), matches_at)
            };
            let Some(pos) = found else { continue };
            let mut out = String::with_capacity(body.len());
            image[..pos].iter().for_each(|l| out.push_str(l));
            // Context lines keep the file's own text (it may differ in whitespace).
            let mut at = pos;
            for l in active {
                match l {
                    Line::Context(_) => {
                        out.push_str(image[at]);
                        at += 1;
                    }
                    Line::Delete(_) => at += 1,
                    Line::Insert(s) => out.push_str(s),
                }
            }
            image[pos + pre.len()..]
                .iter()
                .for_each(|l| out.push_str(l));
            *body = out;
            let off = pos as isize - want_at as isize;
            let mut notes = Vec::new();
            if off != 0 {
                notes.push(format!("offset {off:+} lines"));
            }
            if fuzz > 0 {
                notes.push(format!("fuzz {fuzz}"));
            }
            if loose {
                notes.push("whitespace differences ignored".to_string());
            }
            return Ok((!notes.is_empty())
                .then(|| format!("hunk {number} applied with {}", notes.join(", "))));
        }
    }
    let first = lines
        .iter()
        .find_map(|l| match l {
            Line::Context(s) | Line::Delete(s) => Some(s.trim_end()),
            Line::Insert(_) => None,
        })
        .unwrap_or("");
    Err(format!(
        "hunk {number} (near line {}) does not apply: the context starting with `{}` was not found",
        hunk.old_range().start(),
        first.chars().take(80).collect::<String>()
    ))
}

/// Closest position to `want` (searching both directions) satisfying `ok`.
fn nearest(want: usize, len: usize, ok: impl Fn(usize) -> bool) -> Option<usize> {
    (0..=len).find_map(|d| {
        let up = want.checked_add(d).filter(|&p| p <= len);
        let down = want.checked_sub(d);
        up.filter(|&p| ok(p))
            .or_else(|| down.filter(|_| d > 0).filter(|&p| ok(p)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;

    fn tool() -> ApplyPatch {
        ApplyPatch::new(ToolEnv::detached())
    }

    const BASE: &str = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\n";

    async fn apply(f: &Fixture, patch: &str) -> Result<String, ToolError> {
        f.run(&tool(), json!({"patch": patch})).await
    }

    #[tokio::test]
    async fn multi_file_create_modify_delete_rename() {
        let f = Fixture::new(&[
            ("a.txt", "one\ntwo\nthree\n"),
            ("gone.txt", "bye\n"),
            ("old/name.txt", "same\n"),
        ]);
        let patch = "\
diff --git a/a.txt b/a.txt
--- a/a.txt
+++ b/a.txt
@@ -1,3 +1,3 @@
 one
-two
+TWO
 three
diff --git a/new/dir/n.txt b/new/dir/n.txt
new file mode 100644
--- /dev/null
+++ b/new/dir/n.txt
@@ -0,0 +1,2 @@
+hello
+world
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/old/name.txt b/new/moved.txt
similarity index 100%
rename from old/name.txt
rename to new/moved.txt
";
        let out = apply(&f, patch).await.unwrap();
        assert!(out.starts_with("Applied patch to 4 files"), "{out}");
        assert_eq!(f.read("a.txt"), "one\nTWO\nthree\n");
        assert_eq!(f.read("new/dir/n.txt"), "hello\nworld\n");
        assert!(!f.exists("gone.txt"));
        assert!(!f.exists("old/name.txt"));
        assert_eq!(f.read("new/moved.txt"), "same\n");
    }

    #[tokio::test]
    async fn plain_unified_diff_with_and_without_prefixes() {
        for (old, new) in [("a/f.txt", "b/f.txt"), ("f.txt", "f.txt")] {
            let f = Fixture::new(&[("f.txt", "x\ny\n")]);
            let patch = format!("--- {old}\n+++ {new}\n@@ -1,2 +1,2 @@\n x\n-y\n+z\n");
            apply(&f, &patch).await.unwrap();
            assert_eq!(f.read("f.txt"), "x\nz\n");
        }
    }

    #[tokio::test]
    async fn offsets_whitespace_and_fuzz_are_tolerated() {
        // (patch, expected note substring, expected content)
        let cases: Vec<(&str, &str, String)> = vec![
            // stated line numbers are 5 lines too early: found via offset
            (
                "--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n l6\n-l7\n+L7\n l8\n",
                "offset +5",
                BASE.replace("l7", "L7"),
            ),
            // trailing whitespace drift in context
            (
                "--- a/f\n+++ b/f\n@@ -2,3 +2,3 @@\n l2  \n-l3\n+L3\n l4\n",
                "whitespace",
                BASE.replace("l3", "L3"),
            ),
            // outer context line wrong: needs fuzz 1
            (
                "--- a/f\n+++ b/f\n@@ -2,3 +2,3 @@\n WRONG\n-l3\n+L3\n l4\n",
                "fuzz 1",
                BASE.replace("l3", "L3"),
            ),
            // both outer context lines wrong: fuzz 1 handles both ends
            (
                "--- a/f\n+++ b/f\n@@ -2,3 +2,3 @@\n WRONG\n-l3\n+L3\n WRONG2\n",
                "fuzz 1",
                BASE.replace("l3", "L3"),
            ),
        ];
        for (patch, note, want) in cases {
            let f = Fixture::new(&[("f", BASE)]);
            let out = apply(&f, patch)
                .await
                .unwrap_or_else(|e| panic!("{patch}: {e}"));
            assert!(out.contains(note), "{patch}: {out}");
            assert_eq!(f.read("f"), want, "{patch}");
        }
    }

    #[tokio::test]
    async fn a_bad_hunk_leaves_every_file_untouched() {
        let f = Fixture::new(&[
            ("a.txt", "a1\na2\n"),
            ("b.txt", "b1\nb2\n"),
            ("c.txt", "c1\n"),
        ]);
        let patch = "\
--- a/a.txt
+++ b/a.txt
@@ -1,2 +1,2 @@
 a1
-a2
+A2
--- a/b.txt
+++ b/b.txt
@@ -1,2 +1,2 @@
 b1
-NOT THERE
+B2
--- /dev/null
+++ b/created.txt
@@ -0,0 +1 @@
+x
";
        let err = apply(&f, patch).await.unwrap_err().to_string();
        assert!(
            err.contains("b.txt")
                && err.contains("hunk 1")
                && err.contains("No files were changed"),
            "{err}"
        );
        assert_eq!(f.read("a.txt"), "a1\na2\n");
        assert_eq!(f.read("b.txt"), "b1\nb2\n");
        assert!(!f.exists("created.txt"));
        // second hunk of one file failing
        let patch = "--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n a1\n-a2\n+A2\n@@ -9,2 +9,2 @@\n zz\n-yy\n+xx\n";
        let err = apply(&f, patch).await.unwrap_err().to_string();
        assert!(err.contains("hunk 2"), "{err}");
        assert_eq!(f.read("a.txt"), "a1\na2\n");
    }

    #[tokio::test]
    async fn error_cases() {
        let f = Fixture::new(&[("a.txt", "a\n")]);
        for (patch, want) in [
            ("", "expected a unified diff"),
            ("hello there", "expected a unified diff"),
            (
                "--- /dev/null\n+++ b/a.txt\n@@ -0,0 +1 @@\n+x\n",
                "already exists",
            ),
            (
                "--- a/nope.txt\n+++ b/nope.txt\n@@ -1 +1 @@\n-a\n+b\n",
                "does not exist",
            ),
            (
                "--- a/../evil\n+++ b/../evil\n@@ -1 +1 @@\n-a\n+b\n",
                "outside the workspace",
            ),
            (
                "--- a/.git/config\n+++ b/.git/config\n@@ -1 +1 @@\n-a\n+b\n",
                "inside .git",
            ),
            (
                "--- a/a.txt\n+++ b/other.txt\n@@ -1 +1 @@\n-a\n+b\n",
                "rename header",
            ),
        ] {
            let err = apply(&f, patch).await.unwrap_err().to_string();
            assert!(err.contains(want), "{patch:?}: {err}");
        }
        assert_eq!(f.read("a.txt"), "a\n");
    }

    #[tokio::test]
    async fn crlf_files_are_patched_and_keep_their_endings() {
        let f = Fixture::new(&[]);
        f.write("w.txt", b"one\r\ntwo\r\nthree\r\n");
        apply(
            &f,
            "--- a/w.txt\n+++ b/w.txt\n@@ -1,3 +1,3 @@\n one\n-two\n+2\n three\n",
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(f.root().join("w.txt")).unwrap(),
            b"one\r\n2\r\nthree\r\n"
        );
    }
}
