//! `apply_patch`: apply a unified diff (possibly multi-file) atomically.
//!
//! Parsing uses `diffy` (unified and git-extended formats, create/delete/rename), through
//! the same extractor the permission gate uses to learn which paths a patch touches.
//! Applying is done here because diffy's applier matches context exactly: this one also
//! tolerates whitespace-only differences and, like GNU patch, a little fuzz (ignoring up
//! to [`MAX_FUZZ`] context lines at each end of a hunk).
//!
//! A hunk is tried at its stated line first, exactly and then ignoring whitespace. Only if
//! that fails is it searched for within [`MAX_OFFSET_LINES`] of the stated line, and then
//! it must be the only place it fits: a hunk that fits in several places is refused
//! rather than guessed. The line each hunk was applied at, and any offset and fuzz used, are reported in the tool output.
//!
//! Patch text is normalized to `\n` first and files are re-encoded to their own line
//! ending once on write, so CRLF patches and files compose.

use crate::env::ToolEnv;
use crate::fsutil::{atomic_write_with_mode, resolve_for_write};
use crate::textfile::{MAX_EDIT_BYTES, TextFile};
use async_trait::async_trait;
use codeforme_core::{
    PatchOp, Tool, ToolContext, ToolError, ToolOutput, created_file_modes, normalize_patch,
    parse_options, parse_patch, plural,
};
use diffy::patch_set::PatchSet;
use diffy::{Hunk, Line};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

pub const MAX_FUZZ: usize = 2;
/// How many lines from its stated position a hunk may be found.
pub const MAX_OFFSET_LINES: usize = 200;
const MAX_PATCH_BYTES: usize = 2 * 1024 * 1024;
const MAX_REPORTED_MATCHES: usize = 6;
/// Permission bits carried over when a file is renamed or restored.
const MODE_MASK: u32 = 0o777;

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
         deleting and renaming files (a rename keeps the file's permissions). Like edit, it refuses to modify, \
         delete or rename a file that you have not read in this session or that changed on disk since; creating a \
         new file needs no read. Hunks are applied at their stated line numbers; if the context is not there they \
         are searched for within 200 lines and must match in exactly one place (otherwise add more context). Hunks \
         may differ slightly in whitespace or outer context lines, and the line each hunk went to, with any offset and fuzz used, is reported. \
         All-or-nothing: if any hunk fails to apply, no file is changed. Paths are relative to the workspace root \
         (a/ and b/ prefixes are stripped)."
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
        let modes = created_file_modes(&patch);
        let patch = normalize_patch(&patch).into_owned();
        let plan = parse_plan(&patch, &modes, ctx)?;
        let paths: Vec<PathBuf> = plan.touched().cloned().collect();
        let _guard = self.env.lock(&paths).await;
        let env = self.env.clone();
        tokio::task::spawn_blocking(move || execute(&env, plan, &patch))
            .await
            .map_err(|e| ToolError::Failed(format!("patch task failed: {e}")))?
    }

    fn output_trust(&self) -> codeforme_core::OutputTrust {
        codeforme_core::OutputTrust::Trusted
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
    /// Permission bits of a file the patch creates (`new file mode`).
    create_mode: Option<u32>,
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

fn parse_plan(patch: &str, modes: &[Option<u32>], ctx: &ToolContext) -> Result<Plan, ToolError> {
    let root = &ctx.workspace_root;
    let files = parse_patch(patch, root).map_err(parse_error)?;
    let mut jobs = Vec::new();
    for (index, file) in files.into_iter().enumerate() {
        if file.binary {
            return Err(ToolError::InvalidInput(
                "binary patches are not supported".into(),
            ));
        }
        let (shown, action) = match file.op {
            PatchOp::Create(p) => (p, Action::Create),
            PatchOp::Delete(p) => (p, Action::Delete),
            PatchOp::Modify(p) => (p, Action::Modify),
            PatchOp::Rename { from, to } => {
                let target = resolve_for_write(root, &to)?;
                (
                    from,
                    Action::Rename {
                        to: target,
                        to_shown: to,
                    },
                )
            }
            PatchOp::Copy { .. } => {
                return Err(ToolError::InvalidInput(
                    "copy patches are not supported".into(),
                ));
            }
        };
        let path = resolve_for_write(root, &shown)?;
        jobs.push(FileJob {
            path,
            shown,
            action,
            index,
            create_mode: modes.get(index).copied().flatten(),
        });
    }
    if jobs.is_empty() {
        return Err(ToolError::InvalidInput(
            "patch contains no file changes; expected unified diff with ---/+++ headers and @@ hunks".into(),
        ));
    }
    Ok(Plan { jobs })
}

fn parse_error(e: impl std::fmt::Display) -> ToolError {
    ToolError::InvalidInput(format!(
        "cannot parse patch: {e}; expected a unified diff with ---/+++ headers and @@ hunks"
    ))
}

/// A file as it will be after the patch.
#[derive(Clone)]
struct PlannedFile {
    file: TextFile,
    /// Permission bits to give the file if it does not exist yet (a rename keeps the
    /// source's).
    mode: Option<u32>,
}

/// Every path the patch changes: `None` = deleted.
type Planned = BTreeMap<PathBuf, Option<PlannedFile>>;

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(meta.permissions().mode() & MODE_MASK)
}

#[cfg(not(unix))]
fn mode_of(_meta: &std::fs::Metadata) -> Option<u32> {
    None
}

fn load(path: &PathBuf, shown: &str, planned: &Planned) -> Result<Option<PlannedFile>, ToolError> {
    if let Some(p) = planned.get(path) {
        return Ok(p.clone());
    }
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() <= MAX_EDIT_BYTES => {
            let bytes = std::fs::read(path)
                .map_err(|e| ToolError::Failed(format!("cannot read {shown}: {e}")))?;
            Ok(Some(PlannedFile {
                file: TextFile::decode(bytes, shown)?,
                mode: mode_of(&m),
            }))
        }
        Ok(m) if m.is_file() => Err(ToolError::Failed(format!("{shown} is too large to patch"))),
        Ok(_) => Err(ToolError::Failed(format!("{shown} is not a regular file"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ToolError::Failed(format!("cannot read {shown}: {e}"))),
    }
}

/// What a path looked like before the write phase, to restore it on failure.
struct Original {
    path: PathBuf,
    bytes: Option<Vec<u8>>,
    mode: Option<u32>,
}

fn execute(env: &Arc<ToolEnv>, plan: Plan, patch: &str) -> Result<ToolOutput, ToolError> {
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
        if current.is_some()
            && !matches!(job.action, Action::Create)
            && !planned.contains_key(&job.path)
        {
            // Same rule as `edit`: only change what the agent has seen as it is now.
            env.check_fresh(&job.path, &job.shown)?;
        }
        let (base, dest, dest_shown): (PlannedFile, PathBuf, String) = match &job.action {
            Action::Create => {
                if current.is_some() {
                    return Err(ToolError::Failed(format!(
                        "{} already exists; the patch would create it",
                        job.shown
                    )));
                }
                (
                    PlannedFile {
                        file: TextFile::from_new(String::new()),
                        mode: job.create_mode.map(|m| m & MODE_MASK),
                    },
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
        let mut body = base.file.body.clone();
        let mut notes = Vec::new();
        let mut shift = 0isize;
        for (i, hunk) in text.hunks().iter().enumerate() {
            let applied = apply_hunk(&mut body, hunk, i + 1, shift).map_err(|why| {
                ToolError::Failed(format!("{}: {why}. No files were changed.", job.shown))
            })?;
            shift += applied.line_delta;
            notes.push(applied.note);
        }
        let result = PlannedFile {
            file: TextFile { body, ..base.file },
            mode: base.mode,
        };
        match &job.action {
            Action::Delete => {
                if !result.file.body.is_empty() {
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
    let mut originals: Vec<Original> = Vec::new();
    let mut write_all = || -> Result<(), ToolError> {
        for (path, state) in &planned {
            originals.push(Original {
                path: path.clone(),
                bytes: std::fs::read(path).ok(),
                mode: std::fs::metadata(path).ok().and_then(|m| mode_of(&m)),
            });
            let shown = path.display().to_string();
            match state {
                Some(planned_file) => {
                    env.create_parents(path, &shown)?;
                    env.commit_with_mode(
                        path,
                        &planned_file.file.encode(),
                        &shown,
                        planned_file.mode,
                    )?;
                }
                None => env.remove(path, &shown)?,
            }
        }
        Ok(())
    };
    if let Err(e) = write_all() {
        for o in originals.into_iter().rev() {
            let _ = match o.bytes {
                Some(bytes) => atomic_write_with_mode(&o.path, &bytes, o.mode),
                None => std::fs::remove_file(&o.path),
            };
        }
        return Err(ToolError::Failed(format!("{e}; changes were rolled back")));
    }
    Ok(ToolOutput::text(format!(
        "Applied patch to {} file{}:\n{}\n",
        plan.jobs.len(),
        plural(plan.jobs.len()),
        report.join("\n")
    )))
}

/// Compare ignoring trailing whitespace and the line terminator.
fn loose_eq(a: &str, b: &str) -> bool {
    a.trim_end() == b.trim_end()
}

/// Append `piece` to `out`, first ending a final line that has no newline (the last line
/// of a file without a trailing newline), so lines never run together.
fn push_line(out: &mut String, piece: &str) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(piece);
}

struct HunkApplied {
    /// Where the hunk went, and the offset, fuzz or whitespace tolerance it needed.
    note: String,
    /// Lines the hunk added minus lines it removed.
    line_delta: isize,
}

fn ambiguous(number: usize, mut lines: Vec<usize>) -> String {
    let total = lines.len();
    lines.truncate(MAX_REPORTED_MATCHES);
    let shown: Vec<String> = lines.iter().map(usize::to_string).collect();
    format!(
        "hunk {number} is ambiguous: matches at lines {}{}; add more context",
        shown.join(", "),
        if total > lines.len() { ", ..." } else { "" }
    )
}

/// Apply one hunk to `body` in place. `shift` is how far earlier hunks of the same file
/// moved the lines below them.
fn apply_hunk(
    body: &mut String,
    hunk: &Hunk<'_, str>,
    number: usize,
    shift: isize,
) -> Result<HunkApplied, String> {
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
    let old = hunk.old_range();
    // A hunk that removes nothing is stated as "after line N"; otherwise "from line N".
    let stated = if old.is_empty() {
        old.start()
    } else {
        old.start().saturating_sub(1)
    };
    let expected = stated.saturating_add_signed(shift);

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
        let want_at = (expected + skip_l).min(image.len());
        let matches_at = |pos: usize, loose: bool| {
            image.get(pos..pos + pre.len()).is_some_and(|w| {
                w.iter()
                    .zip(&pre)
                    .all(|(a, b)| if loose { loose_eq(a, b) } else { a == b })
            })
        };
        let found: Option<(usize, bool)> = if pre.is_empty() {
            // pure insertion without context: trust the stated position
            (fuzz == 0).then_some((want_at, false))
        } else {
            // 1. where the patch says it is: exactly, then ignoring whitespace
            let at_stated = (fuzz == 0)
                .then(|| [false, true].into_iter().find(|&l| matches_at(want_at, l)))
                .flatten();
            if let Some(loose) = at_stated {
                Some((want_at, loose))
            } else {
                // 2. elsewhere nearby, but only if it fits in exactly one place
                let lo = want_at.saturating_sub(MAX_OFFSET_LINES);
                let hi = (want_at + MAX_OFFSET_LINES).min(image.len());
                let mut chosen = None;
                for loose in [false, true] {
                    let hits: Vec<usize> = (lo..=hi)
                        .filter(|&p| (fuzz > 0 || p != want_at) && matches_at(p, loose))
                        .collect();
                    match hits.len() {
                        0 => {}
                        1 => {
                            chosen = Some((hits[0], loose));
                            break;
                        }
                        _ => {
                            return Err(ambiguous(
                                number,
                                hits.iter().map(|p| p - skip_l + 1).collect(),
                            ));
                        }
                    }
                }
                chosen
            }
        };
        let Some((pos, loose)) = found else { continue };
        let mut out = String::with_capacity(body.len());
        image[..pos].iter().for_each(|l| push_line(&mut out, l));
        // Context lines keep the file's own text (it may differ in whitespace).
        let mut at = pos;
        for l in active {
            match l {
                Line::Context(_) => {
                    push_line(&mut out, image[at]);
                    at += 1;
                }
                Line::Delete(_) => at += 1,
                Line::Insert(s) => push_line(&mut out, s),
            }
        }
        image[pos + pre.len()..]
            .iter()
            .for_each(|l| push_line(&mut out, l));
        *body = out;
        let line_delta = active
            .iter()
            .map(|l| match l {
                Line::Insert(_) => 1,
                Line::Delete(_) => -1,
                Line::Context(_) => 0,
            })
            .sum();
        let offset = pos as isize - want_at as isize;
        let at = pos - skip_l + 1;
        let note = if offset != 0 || fuzz > 0 || loose {
            let mut how = vec![format!("offset {offset:+}"), format!("fuzz {fuzz}")];
            if loose {
                how.push("whitespace differences ignored".into());
            }
            format!("hunk {number} applied at line {at} with {}", how.join(", "))
        } else {
            format!("hunk {number} applied at line {at}")
        };
        return Ok(HunkApplied { note, line_delta });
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::{FileStamp, Recorder};
    use crate::testutil::Fixture;

    /// A tool whose session has read every file currently in the fixture.
    fn tool_for(f: &Fixture) -> ApplyPatch {
        let env = ToolEnv::detached();
        fn walk(env: &ToolEnv, dir: &std::path::Path) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(env, &p);
                } else {
                    env.record_read(&p, FileStamp::of(&p).unwrap());
                }
            }
        }
        walk(&env, &f.root().canonicalize().unwrap());
        ApplyPatch::new(env)
    }

    const BASE: &str = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\n";

    async fn apply(f: &Fixture, patch: &str) -> Result<String, ToolError> {
        f.run(&tool_for(f), json!({"patch": patch})).await
    }

    /// One line per word; a trailing `_` stands for two trailing spaces.
    fn lines(words: &str) -> String {
        words
            .split(' ')
            .map(|w| match w.strip_suffix('_') {
                Some(w) => format!("{w}  \n"),
                None => format!("{w}\n"),
            })
            .collect()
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
    async fn header_only_git_changes_are_applied() {
        let f = Fixture::new(&[("old.txt", "x\n")]);
        let patch = "diff --git a/empty.txt b/empty.txt\nnew file mode 100644\n\
                     diff --git a/old.txt b/moved.txt\nrename from old.txt\nrename to moved.txt\n";
        apply(&f, patch).await.unwrap();
        assert_eq!(f.read("empty.txt"), "");
        assert_eq!(f.read("moved.txt"), "x\n");
        assert!(!f.exists("old.txt"));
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
                "offset +5, fuzz 0",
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
                "offset +0, fuzz 1",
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

    /// Where a hunk lands when its context fits in more than one place.
    #[tokio::test]
    async fn hunk_placement_prefers_the_stated_line_and_refuses_to_guess() {
        let filler = (1..=10)
            .map(|i| format!("f{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let far = (1..=300)
            .map(|i| format!("g{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let hunk = " a\n-b\n+B\n c\n";
        // (file words, hunk header, hunk body, Ok(expected words) or Err(substring))
        let cases: Vec<(String, &str, &str, Result<String, &str>)> = vec![
            // The block is where the header says: that one is edited, the later copy is not.
            (
                "a b c X a b c Y".into(),
                "@@ -1,3 +1,3 @@",
                hunk,
                Ok("a B c X a b c Y".into()),
            ),
            // Header is off and the context fits twice: refuse instead of picking the nearer.
            (
                "Z a b c X a b c Y".into(),
                "@@ -1,3 +1,3 @@",
                hunk,
                Err("hunk 1 is ambiguous: matches at lines 2, 6; add more context"),
            ),
            // ...but one more context line makes it unique.
            (
                "Z a b c X a b c Y".into(),
                "@@ -1,4 +1,4 @@",
                " a\n-b\n+B\n c\n Y\n",
                Ok("Z a b c X a B c Y".into()),
            ),
            // Whitespace drift at the stated line beats an exact match ten lines away.
            (
                format!("ctx val_ end {filler} ctx val end"),
                "@@ -1,3 +1,3 @@",
                " ctx\n-val\n+VAL\n end\n",
                Ok(format!("ctx VAL end {filler} ctx val end")),
            ),
            // With fuzz the stated line gets no priority, so duplicates are ambiguous.
            (
                "a b c X a b c Y".into(),
                "@@ -1,3 +1,3 @@",
                " WRONG\n-b\n+B\n c\n",
                Err("ambiguous: matches at lines 1, 5"),
            ),
            // Beyond the search window nothing is found.
            (
                format!("{far} a b c"),
                "@@ -1,3 +1,3 @@",
                hunk,
                Err("does not apply"),
            ),
            (
                format!("{} a b c", &far[..far.len() / 2]),
                "@@ -1,3 +1,3 @@",
                hunk,
                Ok(format!("{} a B c", &far[..far.len() / 2])),
            ),
        ];
        for (file, header, body, want) in cases {
            let f = Fixture::new(&[("f", &lines(&file))]);
            let patch = format!("--- a/f\n+++ b/f\n{header}\n{body}");
            let got = apply(&f, &patch).await;
            match want {
                Ok(words) => {
                    got.unwrap_or_else(|e| panic!("{file}: {e}"));
                    assert_eq!(f.read("f"), lines(&words), "{file}");
                }
                Err(needle) => {
                    let e = got.unwrap_err().to_string();
                    assert!(e.contains(needle), "{file}: {e}");
                    assert_eq!(f.read("f"), lines(&file), "no change on failure");
                }
            }
        }
    }

    #[tokio::test]
    async fn later_hunks_follow_the_lines_earlier_ones_moved() {
        // The second hunk is stated in the original numbering; it must not need an offset.
        let f = Fixture::new(&[("f", BASE)]);
        let patch = "--- a/f\n+++ b/f\n@@ -2,2 +2,5 @@\n l2\n+n1\n+n2\n+n3\n l3\n@@ -8,2 +11,2 @@\n l8\n-l9\n+L9\n";
        let out = apply(&f, patch).await.unwrap();
        assert!(!out.contains("offset"), "{out}");
        // every hunk says where it went, not only the ones that moved
        assert!(
            out.contains("  f: hunk 1 applied at line 2\n")
                && out.contains("  f: hunk 2 applied at line 11\n"),
            "{out}"
        );
        assert_eq!(
            f.read("f"),
            "l1\nl2\nn1\nn2\nn3\nl3\nl4\nl5\nl6\nl7\nl8\nL9\nl10\n"
        );
        // "after line N" insertions without context
        let f = Fixture::new(&[("f", BASE)]);
        apply(&f, "--- a/f\n+++ b/f\n@@ -2,0 +3 @@\n+new\n")
            .await
            .unwrap();
        assert_eq!(
            f.read("f"),
            "l1\nl2\nnew\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\n"
        );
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

    /// Patches, files and endings in every combination of LF, CRLF and a missing final
    /// newline.
    #[tokio::test]
    async fn line_endings_and_missing_final_newlines() {
        let append = " a\n b\n+c\n"; // what a model writes: no markers
        let append_git = "-b\n\\ No newline at end of file\n+b\n+c\n\\ No newline at end of file\n";
        // (file bytes, patch body, header, expected file bytes)
        let cases: Vec<(&[u8], &str, &str, &[u8])> = vec![
            // appending to a file without a trailing newline no longer joins lines
            (b"a\nb", append, "@@ -1,2 +1,3 @@", b"a\nb\nc\n"),
            (b"a\r\nb", append, "@@ -1,2 +1,3 @@", b"a\r\nb\r\nc\r\n"),
            // the git form: old and new side both lack the final newline
            (b"a\nb", append_git, "@@ -2 +2,2 @@", b"a\nb\nc"),
            // old side lacks it, new side gains it
            (
                b"a\nb",
                "-b\n\\ No newline at end of file\n+B\n",
                "@@ -2 +2 @@",
                b"a\nB\n",
            ),
            // new side loses it
            (
                b"a\nb\n",
                "-b\n+B\n\\ No newline at end of file\n",
                "@@ -2 +2 @@",
                b"a\nB",
            ),
            // context on the last line without a newline
            (
                b"a\nb",
                " a\n-b\n\\ No newline at end of file\n+B\n\\ No newline at end of file\n",
                "@@ -1,2 +1,2 @@",
                b"a\nB",
            ),
            // a CRLF patch on a CRLF file: no doubled \r
            (
                b"one\r\ntwo\r\nthree\r\n",
                " one\r\n-two\r\n+2\r\n three\r\n",
                "@@ -1,3 +1,3 @@",
                b"one\r\n2\r\nthree\r\n",
            ),
            // LF patch on a CRLF file keeps CRLF, CRLF patch on an LF file stays LF
            (
                b"one\r\ntwo\r\n",
                " one\n-two\n+2\n",
                "@@ -1,2 +1,2 @@",
                b"one\r\n2\r\n",
            ),
            (
                b"one\ntwo\n",
                " one\r\n-two\r\n+2\r\n",
                "@@ -1,2 +1,2 @@",
                b"one\n2\n",
            ),
            // a CRLF patch with markers on a CRLF file without a final newline
            (
                b"a\r\nb",
                " a\r\n-b\r\n\\ No newline at end of file\r\n+B\r\n+c\r\n",
                "@@ -1,2 +1,3 @@",
                b"a\r\nB\r\nc\r\n",
            ),
            // mixed endings are left as they are around the change
            (
                b"a\r\nb\nc\n",
                " a\n-b\n+B\n c\n",
                "@@ -1,3 +1,3 @@",
                b"a\r\nB\nc\n",
            ),
        ];
        for (file, body, header, want) in cases {
            let f = Fixture::new(&[]);
            f.write("f", file);
            let crlf = body.contains('\r');
            let head = format!("--- a/f\n+++ b/f\n{header}\n");
            let patch = if crlf {
                format!("{head}{body}")
                    .replace('\n', "\r\n")
                    .replace("\r\r\n", "\r\n")
            } else {
                format!("{head}{body}")
            };
            apply(&f, &patch)
                .await
                .unwrap_or_else(|e| panic!("{file:?} {patch:?}: {e}"));
            assert_eq!(
                std::fs::read(f.root().join("f")).unwrap(),
                want,
                "{file:?} with {patch:?}"
            );
        }
    }

    #[tokio::test]
    async fn existing_files_must_have_been_read_and_be_unchanged() {
        let patch_of = |path: &str| format!("--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-a\n+b\n");
        let delete = "--- a/f.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-a\n";
        let rename = "diff --git a/f.txt b/g.txt\nrename from f.txt\nrename to g.txt\n";
        let create = "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+x\n";
        let cases = [
            ("modify", patch_of("f.txt"), false),
            ("delete", delete.to_string(), false),
            ("rename", rename.to_string(), false),
            ("create", create.to_string(), true), // needs no read
        ];
        for (what, patch, ok_unread) in cases {
            let f = Fixture::new(&[("f.txt", "a\n")]);
            // a tool that has read nothing
            let unread = ApplyPatch::new(ToolEnv::detached());
            let r = f.run(&unread, json!({"patch": patch})).await;
            if ok_unread {
                r.unwrap_or_else(|e| panic!("{what}: {e}"));
            } else {
                let e = r.unwrap_err().to_string();
                assert!(
                    e.contains("not been read") && e.contains("read_file"),
                    "{what}: {e}"
                );
                assert_eq!(f.read("f.txt"), "a\n", "{what}");
                // read, then change on disk behind its back
                let t = tool_for(&f);
                f.write("f.txt", b"a changed\n");
                let e = f
                    .run(&t, json!({"patch": patch}))
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(e.contains("changed on disk"), "{what}: {e}");
                assert!(!f.exists("new.txt") && !f.exists("g.txt"), "{what}");
            }
        }
        // a file the patch itself wrote counts as read for the next step of the same session
        let f = Fixture::new(&[("f.txt", "a\n")]);
        let t = tool_for(&f);
        f.run(&t, json!({"patch": patch_of("f.txt")}))
            .await
            .unwrap();
        f.run(
            &t,
            json!({"patch": "--- a/f.txt\n+++ b/f.txt\n@@ -1 +1 @@\n-b\n+c\n"}),
        )
        .await
        .unwrap();
        assert_eq!(f.read("f.txt"), "c\n");
    }

    #[cfg(unix)]
    mod modes {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn mode(f: &Fixture, rel: &str) -> u32 {
            std::fs::metadata(f.root().join(rel))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        }

        fn chmod(f: &Fixture, rel: &str, mode: u32) {
            std::fs::set_permissions(f.root().join(rel), std::fs::Permissions::from_mode(mode))
                .unwrap();
        }

        #[tokio::test]
        async fn renames_keep_the_executable_bit() {
            for (patch, dest) in [
                (
                    "diff --git a/run.sh b/bin/run.sh\nrename from run.sh\nrename to bin/run.sh\n",
                    "bin/run.sh",
                ),
                (
                    "diff --git a/run.sh b/bin/run.sh\nrename from run.sh\nrename to bin/run.sh\n--- a/run.sh\n+++ b/bin/run.sh\n@@ -1 +1 @@\n-echo 1\n+echo 2\n",
                    "bin/run.sh",
                ),
            ] {
                let f = Fixture::new(&[("run.sh", "echo 1\n")]);
                chmod(&f, "run.sh", 0o755);
                apply(&f, patch).await.unwrap();
                assert!(!f.exists("run.sh"));
                assert_eq!(mode(&f, dest), 0o755, "{patch}");
            }
        }

        #[tokio::test]
        async fn created_files_get_the_mode_from_the_patch() {
            let body =
                "index 0000000..e69de29\n--- /dev/null\n+++ b/new.sh\n@@ -0,0 +1 @@\n+echo\n";
            // (header line, expected permission bits)
            for (header, want) in [
                ("new file mode 100755", 0o755),
                ("new file mode 100644", 0o644),
                ("new file mode 100600", 0o600),
                ("new file mode 100700", 0o700),
                ("new file mode 100664", 0o664),
                ("new file mode 104755", 0o755),
            ] {
                let f = Fixture::new(&[]);
                let patch = format!("diff --git a/new.sh b/new.sh\n{header}\n{body}");
                apply(&f, &patch).await.unwrap();
                assert_eq!(f.read("new.sh"), "echo\n");
                assert_eq!(mode(&f, "new.sh"), want, "{header}");
            }
            // without a mode header the default stays
            let f = Fixture::new(&[]);
            apply(&f, "--- /dev/null\n+++ b/new.sh\n@@ -0,0 +1 @@\n+echo\n")
                .await
                .unwrap();
            assert_eq!(mode(&f, "new.sh"), 0o644);
            // an empty file created by a header-only patch too
            let f = Fixture::new(&[]);
            apply(
                &f,
                "diff --git a/e b/e\nnew file mode 100755\nindex 0000000..e69de29\n",
            )
            .await
            .unwrap();
            assert_eq!(mode(&f, "e"), 0o755);
        }

        /// Writes fail for one path, after another file was already deleted.
        struct FailOn(&'static str);

        impl Recorder for FailOn {
            fn before_write(&self, path: &std::path::Path) -> std::io::Result<()> {
                if path.ends_with(self.0) {
                    Err(std::io::Error::other("disk full"))
                } else {
                    Ok(())
                }
            }
        }

        #[tokio::test]
        async fn rollback_restores_content_and_modes() {
            let f = Fixture::new(&[("run.sh", "echo 1\n"), ("keep.txt", "k\n")]);
            chmod(&f, "run.sh", 0o750);
            let env = ToolEnv::new(Arc::new(FailOn("z.txt")));
            let root = f.root().canonicalize().unwrap();
            for name in ["run.sh", "keep.txt"] {
                let p = root.join(name);
                env.record_read(&p, FileStamp::of(&p).unwrap());
            }
            // "run.sh" sorts before "z.txt": it is deleted before the failing write
            let patch = "--- a/run.sh\n+++ /dev/null\n@@ -1 +0,0 @@\n-echo 1\n\
                         --- /dev/null\n+++ b/z.txt\n@@ -0,0 +1 @@\n+z\n";
            let e = f
                .run(&ApplyPatch::new(env), json!({"patch": patch}))
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("rolled back"), "{e}");
            assert_eq!(f.read("run.sh"), "echo 1\n");
            assert_eq!(mode(&f, "run.sh"), 0o750);
            assert!(!f.exists("z.txt"));
        }
    }
}
