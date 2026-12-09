//! Read-only git tools built on `gix`: status, diff, log and blame. No `git` binary is
//! ever spawned.

use crate::diff::unified;
use crate::fsutil::resolve_for_read;
use crate::limits::cap_output;
use crate::walk::Visibility;
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput};
use gix::bstr::{BStr, ByteSlice};
use gix::date::time::format::ISO8601;
use serde::Deserialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

const DEFAULT_LOG_COUNT: usize = 20;
const MAX_LOG_COUNT: usize = 200;
const SHORT_ID_LEN: usize = 8;
const BINARY_SNIFF: usize = 8000;
const MAX_BLAME_NAME: usize = 14;

fn git_err(what: &str, e: impl std::fmt::Display) -> ToolError {
    ToolError::Failed(format!("{what}: {e}"))
}

fn slash_path(p: &std::path::Path) -> String {
    p.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// An opened repository plus the workspace's position inside it.
struct Repo {
    repo: gix::Repository,
    workdir: std::path::PathBuf,
    root: std::path::PathBuf,
    /// The workspace's own position in the repository (`""` when it is the work tree
    /// root). Queries without a path are limited to this directory.
    prefix: String,
    /// Paths the permission rules hide; see [`Repo::hide`].
    vis: Visibility,
}

impl Repo {
    fn open(ctx: &ToolContext) -> Result<Repo, ToolError> {
        let root = ctx
            .workspace_root
            .canonicalize()
            .map_err(|e| git_err("workspace root unavailable", e))?;
        let repo = gix::discover(&root).map_err(|_| {
            ToolError::Failed("the workspace is not inside a git repository".into())
        })?;
        let workdir = repo
            .workdir()
            .ok_or_else(|| ToolError::Failed("bare repositories are not supported".into()))?
            .canonicalize()
            .map_err(|e| git_err("cannot resolve the repository work tree", e))?;
        let prefix = root
            .strip_prefix(&workdir)
            .map(slash_path)
            .map_err(|_| ToolError::Denied("the workspace is outside the work tree".into()))?;
        let vis = Visibility::new(&root, ctx);
        Ok(Repo {
            repo,
            workdir,
            root,
            prefix,
            vis,
        })
    }

    /// Should this repository-relative path be left out of the output because a
    /// permission rule denies it? Counted, so the output can say how many were hidden.
    fn hide(&self, path: &str) -> bool {
        let path = path.trim_end_matches('/');
        let rel = if self.prefix.is_empty() {
            Some(path)
        } else if path == self.prefix {
            Some("")
        } else {
            path.strip_prefix(&self.prefix)
                .and_then(|r| r.strip_prefix('/'))
        };
        rel.is_some_and(|r| self.vis.hide_rel(r))
    }

    /// The scope of a query: the given path, or the whole workspace.
    fn scope(&self, path: Option<&str>) -> Result<String, ToolError> {
        match path {
            Some(p) => self.rel(p),
            None => Ok(self.prefix.clone()),
        }
    }

    /// Repository-relative, `/`-separated form of a workspace-relative path (the path
    /// need not exist, e.g. a deleted file). `""` is the repository root. The path stays
    /// confined to the workspace; `.git` may be named, since this only reads.
    fn rel(&self, requested: &str) -> Result<String, ToolError> {
        let abs = resolve_for_read(&self.root, requested)?;
        self.vis.check_request(requested, &abs)?;
        let rel = abs
            .strip_prefix(&self.workdir)
            .map_err(|_| ToolError::Denied(format!("`{requested}` is outside the repository")))?;
        Ok(slash_path(rel))
    }

    fn short(&self, id: gix::ObjectId) -> String {
        id.to_hex_with_len(SHORT_ID_LEN).to_string()
    }

    fn head_tree_files(&self) -> Result<Files, ToolError> {
        match self.repo.head_commit() {
            Ok(c) => {
                let tree = c.tree().map_err(|e| git_err("cannot read HEAD tree", e))?;
                self.tree_files(&tree)
            }
            // an unborn branch has no tree: everything in the index is new
            Err(_) => Ok(Files::new()),
        }
    }

    fn tree_files(&self, tree: &gix::Tree<'_>) -> Result<Files, ToolError> {
        let mut rec = gix::traverse::tree::Recorder::default();
        tree.traverse()
            .breadthfirst(&mut rec)
            .map_err(|e| git_err("cannot walk tree", e))?;
        Ok(rec
            .records
            .into_iter()
            .filter(|e| e.mode.is_blob())
            .map(|e| {
                let blob = Blob {
                    id: e.oid,
                    executable: e.mode.kind() == gix::objs::tree::EntryKind::BlobExecutable,
                };
                (e.filepath.to_str_lossy().into_owned(), blob)
            })
            .collect())
    }

    fn index_files(&self) -> Result<Files, ToolError> {
        let index = self
            .repo
            .index_or_empty()
            .map_err(|e| git_err("cannot read the index", e))?;
        Ok(index
            .entries()
            .iter()
            .filter(|e| e.stage_raw() == 0 && e.mode.contains(gix::index::entry::Mode::FILE))
            .map(|e| {
                let blob = Blob {
                    id: e.id,
                    executable: e.mode.contains(gix::index::entry::Mode::FILE_EXECUTABLE),
                };
                (e.path(&index).to_str_lossy().into_owned(), blob)
            })
            .collect())
    }

    fn blob(&self, id: gix::ObjectId) -> Result<Vec<u8>, ToolError> {
        Ok(self
            .repo
            .find_object(id)
            .map_err(|e| git_err("cannot read object", e))?
            .detach()
            .data)
    }

    /// The commit `rev` names, with errors that quote `rev` as the caller wrote it.
    fn commit_of(&self, rev: &str) -> Result<gix::Commit<'_>, ToolError> {
        let id = self.repo.rev_parse_single(rev).map_err(|e| {
            if rev == "HEAD" && self.repo.head_commit().is_err() {
                ToolError::Failed(
                    "HEAD does not name a commit: the repository has no commits yet".into(),
                )
            } else {
                ToolError::Failed(format!("cannot resolve `{rev}`: {e}"))
            }
        })?;
        id.object()
            .map_err(|e| git_err("cannot read object", e))?
            .peel_to_commit()
            .map_err(|e| ToolError::Failed(format!("`{rev}` is not a commit: {e}")))
    }

    /// Files of the tree `rev` names (a commit, or a tree such as the empty one).
    fn rev_tree_files(&self, rev: &str) -> Result<Files, ToolError> {
        let id = self
            .repo
            .rev_parse_single(rev)
            .map_err(|e| ToolError::Failed(format!("cannot resolve `{rev}`: {e}")))?;
        let tree = id
            .object()
            .map_err(|e| git_err("cannot read object", e))?
            .peel_to_tree()
            .map_err(|e| ToolError::Failed(format!("`{rev}` is not a commit or tree: {e}")))?;
        self.tree_files(&tree)
    }
}

/// A regular file as git stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Blob {
    id: gix::ObjectId,
    executable: bool,
}

impl Blob {
    fn mode(self) -> &'static str {
        mode_str(self.executable)
    }
}

/// Repository-relative path to file.
type Files = BTreeMap<String, Blob>;

fn in_scope(path: &str, scope: &str) -> bool {
    scope.is_empty()
        || path == scope
        || path.strip_prefix(scope).is_some_and(|r| r.starts_with('/'))
}

fn is_binary(data: &[u8]) -> bool {
    data[..data.len().min(BINARY_SNIFF)].contains(&0)
}

/// One side of a file diff.
#[derive(Clone, Copy)]
struct Side<'a> {
    data: &'a [u8],
    executable: bool,
}

fn as_side(s: &Option<(Vec<u8>, bool)>) -> Option<Side<'_>> {
    s.as_ref().map(|(data, executable)| Side {
        data,
        executable: *executable,
    })
}

fn mode_str(executable: bool) -> &'static str {
    if executable { "100755" } else { "100644" }
}

fn render_file_diff(path: &str, old: Option<Side<'_>>, new: Option<Side<'_>>) -> String {
    let mut out = format!("diff --git a/{path} b/{path}\n");
    match (old, new) {
        (None, Some(_)) => out.push_str("new file\n"),
        (Some(_), None) => out.push_str("deleted file\n"),
        (Some(o), Some(n)) if o.executable != n.executable => out.push_str(&format!(
            "old mode {}\nnew mode {}\n",
            mode_str(o.executable),
            mode_str(n.executable)
        )),
        _ => {}
    }
    let (old, new) = (old.map(|s| s.data), new.map(|s| s.data));
    if old.is_some_and(is_binary) || new.is_some_and(is_binary) {
        if old != new {
            out.push_str("Binary files differ\n");
        }
        return out;
    }
    let text = |d: Option<&[u8]>| d.map(|d| String::from_utf8_lossy(d).into_owned());
    let (a, b) = (text(old).unwrap_or_default(), text(new).unwrap_or_default());
    let names = (
        if old.is_some() {
            format!("a/{path}")
        } else {
            "/dev/null".into()
        },
        if new.is_some() {
            format!("b/{path}")
        } else {
            "/dev/null".into()
        },
    );
    if let Some(d) = unified(&a, &b, &names.0, &names.1) {
        out.push_str(&d);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// A file removed and another added with the very same content is a rename. Only exact
/// matches are detected (no similarity scoring), and only when the content is unique on
/// both sides.
fn exact_renames<'a>(
    removed: &BTreeMap<&'a str, Blob>,
    added: &BTreeMap<&'a str, Blob>,
) -> BTreeMap<&'a str, &'a str> {
    let mut renames = BTreeMap::new();
    for (from, old) in removed {
        let same = |b: &&Blob| b.id == old.id;
        let mut targets = added.iter().filter(|(_, b)| same(b));
        let (first, second) = (targets.next(), targets.next());
        let sources = removed.values().filter(|b| same(b)).count();
        if let (Some((to, _)), None, 1) = (first, second, sources) {
            renames.insert(*from, *to);
        }
    }
    renames
}

/// Diff two id maps (trees or the index).
fn diff_maps(repo: &Repo, old: &Files, new: &Files, scope: &str) -> Result<String, ToolError> {
    let paths: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    let changed: Vec<&String> = paths
        .into_iter()
        .filter(|p| in_scope(p, scope) && old.get(*p) != new.get(*p) && !repo.hide(p))
        .collect();
    let removed: BTreeMap<&str, Blob> = changed
        .iter()
        .filter(|p| !new.contains_key(**p))
        .map(|p| (p.as_str(), old[*p]))
        .collect();
    let added: BTreeMap<&str, Blob> = changed
        .iter()
        .filter(|p| !old.contains_key(**p))
        .map(|p| (p.as_str(), new[*p]))
        .collect();
    let renames = exact_renames(&removed, &added);
    let renamed_to: BTreeSet<&str> = renames.values().copied().collect();
    let mut out = String::new();
    for p in changed {
        if renamed_to.contains(p.as_str()) {
            continue;
        }
        if let Some(to) = renames.get(p.as_str()) {
            let (o, n) = (old[p], new[*to]);
            out.push_str(&format!("diff --git a/{p} b/{to}\n"));
            if o.executable != n.executable {
                out.push_str(&format!("old mode {}\nnew mode {}\n", o.mode(), n.mode()));
            }
            out.push_str(&format!(
                "similarity index 100%\nrename from {p}\nrename to {to}\n"
            ));
            continue;
        }
        let side = |blob: Option<&Blob>| -> Result<Option<(Vec<u8>, bool)>, ToolError> {
            blob.map(|b| Ok((repo.blob(b.id)?, b.executable)))
                .transpose()
        };
        let (od, nd) = (side(old.get(p))?, side(new.get(p))?);
        out.push_str(&render_file_diff(p, as_side(&od), as_side(&nd)));
    }
    Ok(out)
}

/// Whether the file on disk has an executable bit, as git would record it. Where the
/// file system has none (or `core.fileMode` is off) the staged mode is kept.
#[cfg(unix)]
fn disk_executable(repo: &Repo, meta: &std::fs::Metadata, staged: bool) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match repo.repo.filesystem_options() {
        Ok(caps) if !caps.executable_bit => staged,
        _ => meta.permissions().mode() & 0o111 != 0,
    }
}

#[cfg(not(unix))]
fn disk_executable(_repo: &Repo, _meta: &std::fs::Metadata, staged: bool) -> bool {
    staged
}

/// Diff the index against the work tree (tracked files only, like `git diff`).
fn diff_worktree(repo: &Repo, scope: &str) -> Result<String, ToolError> {
    let index = repo.index_files()?;
    let mut out = String::new();
    for (p, blob) in index.iter().filter(|(p, _)| in_scope(p, scope)) {
        let full = repo.workdir.join(p);
        let disk = match std::fs::read(&full) {
            Ok(d) => {
                let meta = std::fs::metadata(&full)
                    .map_err(|e| git_err(&format!("cannot stat {p}"), e))?;
                Some((d, disk_executable(repo, &meta, blob.executable)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(git_err(&format!("cannot read {p}"), e)),
        };
        let staged = repo.blob(blob.id)?;
        if disk
            .as_ref()
            .is_some_and(|(d, exec)| *d == staged && *exec == blob.executable)
        {
            continue;
        }
        if repo.hide(p) {
            continue; // only changed files count as hidden
        }
        out.push_str(&render_file_diff(
            p,
            Some(Side {
                data: &staged,
                executable: blob.executable,
            }),
            disk.as_ref().map(|(data, executable)| Side {
                data,
                executable: *executable,
            }),
        ));
    }
    Ok(out)
}

macro_rules! git_tool {
    ($name:ident, $tool:literal, $desc:literal, $schema:expr, $run:path) => {
        pub struct $name;

        #[async_trait]
        impl Tool for $name {
            fn name(&self) -> &str {
                $tool
            }
            fn description(&self) -> &str {
                $desc
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
                let input = ToolError::parse_input(input)?;
                let ctx = ctx.clone();
                tokio::task::spawn_blocking(move || {
                    let repo = Repo::open(&ctx)?;
                    $run(&repo, input).map(ToolOutput::text)
                })
                .await
                .map_err(|e| ToolError::Failed(format!("git task failed: {e}")))?
            }
        }
    };
}

// ---- git_status ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusInput {}

git_tool!(
    GitStatus,
    "git_status",
    "Show the current branch and which files are staged, modified or untracked (like `git status --short`). \
     Renames are shown as `R old -> new`, untracked directories with a trailing `/`. When the workspace is a \
     subdirectory of the repository only that directory is covered.",
    json!({"type": "object", "properties": {}, "additionalProperties": false}),
    run_status
);

fn run_status(repo: &Repo, _input: StatusInput) -> Result<String, ToolError> {
    use gix::status::index_worktree::iter::Summary;
    let head = repo
        .repo
        .head()
        .map_err(|e| git_err("cannot read HEAD", e))?;
    let branch = head
        .referent_name()
        .map(|n| n.shorten().to_string())
        .unwrap_or_else(|| "(detached HEAD)".into());
    let head_desc = match repo.repo.head_id() {
        Ok(id) => format!("{branch} ({})", repo.short(id.detach())),
        Err(_) => format!("{branch} (no commits yet)"),
    };

    let mut staged: BTreeSet<(String, char)> = BTreeSet::new();
    let mut unstaged: BTreeSet<(String, char)> = BTreeSet::new();
    let mut untracked: BTreeSet<String> = BTreeSet::new();
    let platform = repo
        .repo
        .status(gix::progress::Discard)
        .map_err(|e| git_err("cannot compute status", e))?;
    // like `git status .` from the workspace directory
    let patterns: Vec<gix::bstr::BString> = (!repo.prefix.is_empty())
        .then(|| gix::bstr::BString::from(repo.prefix.as_str()))
        .into_iter()
        .collect();
    let iter = platform
        .into_iter(patterns)
        .map_err(|e| git_err("cannot compute status", e))?;
    for item in iter {
        let item = item.map_err(|e| git_err("status failed", e))?;
        match item {
            gix::status::Item::TreeIndex(change) => {
                use gix::diff::index::ChangeRef as C;
                let shown = change.location().to_str_lossy().into_owned();
                staged.insert(match &change {
                    C::Addition { .. } => (shown, 'A'),
                    C::Deletion { .. } => (shown, 'D'),
                    C::Modification { .. } => (shown, 'M'),
                    C::Rewrite {
                        source_location,
                        copy,
                        ..
                    } => (
                        format!("{} -> {shown}", source_location.to_str_lossy()),
                        if *copy { 'C' } else { 'R' },
                    ),
                });
            }
            gix::status::Item::IndexWorktree(item) => {
                let mut path = item.rela_path().to_str_lossy().into_owned();
                if let gix::status::index_worktree::Item::DirectoryContents { entry, .. } = &item
                    && entry.disk_kind == Some(gix::dir::entry::Kind::Directory)
                {
                    path.push('/'); // a collapsed untracked directory
                }
                match item.summary() {
                    Some(Summary::Added) => {
                        untracked.insert(path);
                    }
                    Some(Summary::Removed) => {
                        unstaged.insert((path, 'D'));
                    }
                    Some(Summary::Modified | Summary::TypeChange) => {
                        unstaged.insert((path, 'M'));
                    }
                    Some(Summary::Renamed | Summary::Copied) => {
                        unstaged.insert((path, 'R'));
                    }
                    Some(Summary::Conflict) => {
                        unstaged.insert((path, 'U'));
                    }
                    Some(Summary::IntentToAdd) => {
                        staged.insert((path, 'A'));
                    }
                    None => {}
                }
            }
        }
    }
    let shown = |path: &str| {
        // a rename shows both names; either one denied hides the entry
        !path.split(" -> ").any(|p| repo.hide(p))
    };
    staged.retain(|(p, _)| shown(p));
    unstaged.retain(|(p, _)| shown(p));
    untracked.retain(|p| shown(p));
    let mut out = format!("On branch {head_desc}\n");
    for (title, set) in [("Staged", &staged), ("Unstaged", &unstaged)] {
        if !set.is_empty() {
            out.push_str(&format!("{title}:\n"));
            for (p, c) in set {
                out.push_str(&format!("  {c} {p}\n"));
            }
        }
    }
    if !untracked.is_empty() {
        out.push_str("Untracked:\n");
        for p in &untracked {
            out.push_str(&format!("  ? {p}\n"));
        }
    }
    if staged.is_empty() && unstaged.is_empty() && untracked.is_empty() {
        out.push_str("Working tree clean\n");
    }
    Ok(cap_output(out, "too many changed files") + &repo.vis.note())
}

// ---- git_diff ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiffInput {
    #[serde(default)]
    staged: bool,
    from: Option<String>,
    to: Option<String>,
    path: Option<String>,
}

git_tool!(
    GitDiff,
    "git_diff",
    "Show a unified diff from git. By default: work tree vs index (unstaged changes). staged=true: index vs HEAD. \
     from (and optional to, default HEAD): between two revisions. path limits the diff to a file or directory (default: the workspace directory). \
     Mode changes are shown as `old mode`/`new mode`; a file removed and added with identical content is shown \
     as a rename (edited renames appear as a delete and an add). Untracked files are not included.",
    json!({
        "type": "object",
        "properties": {
            "staged": {"type": "boolean", "description": "Diff the index against HEAD (staged changes)."},
            "from": {"type": "string", "description": "Revision (commit, branch, tag, HEAD~2, ...) to diff from."},
            "to": {"type": "string", "description": "Revision to diff to (default HEAD); only with from."},
            "path": {"type": "string", "description": "Limit to this file or directory, relative to the workspace root."}
        },
        "additionalProperties": false
    }),
    run_diff
);

fn run_diff(repo: &Repo, input: DiffInput) -> Result<String, ToolError> {
    if input.to.is_some() && input.from.is_none() {
        return Err(ToolError::InvalidInput("`to` requires `from`".into()));
    }
    if input.from.is_some() && input.staged {
        return Err(ToolError::InvalidInput(
            "`staged` cannot be combined with `from`".into(),
        ));
    }
    let scope = repo.scope(input.path.as_deref())?;
    let out = if let Some(from) = &input.from {
        let to = input.to.as_deref().unwrap_or("HEAD");
        diff_maps(
            repo,
            &repo.rev_tree_files(from)?,
            &repo.rev_tree_files(to)?,
            &scope,
        )?
    } else if input.staged {
        diff_maps(repo, &repo.head_tree_files()?, &repo.index_files()?, &scope)?
    } else {
        diff_worktree(repo, &scope)?
    };
    Ok(if out.is_empty() {
        "no differences\n".to_string()
    } else {
        cap_output(out, "limit the diff with path")
    } + &repo.vis.note())
}

// ---- git_log ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LogInput {
    n: Option<usize>,
    path: Option<String>,
    #[serde(default)]
    oneline: bool,
    rev: Option<String>,
}

git_tool!(
    GitLog,
    "git_log",
    "Show commit history, newest first. n limits the count (default 20, max 200); path restricts to commits touching \
     a file or directory (default: the workspace directory); oneline gives `<id> <subject>` per commit; rev is the starting point (default HEAD).",
    json!({
        "type": "object",
        "properties": {
            "n": {"type": "integer", "minimum": 1, "maximum": MAX_LOG_COUNT, "description": "Number of commits (default 20)."},
            "path": {"type": "string", "description": "Only commits that changed this file or directory."},
            "oneline": {"type": "boolean", "description": "One line per commit."},
            "rev": {"type": "string", "description": "Start from this revision (default HEAD)."}
        },
        "additionalProperties": false
    }),
    run_log
);

fn entry_id(commit: &gix::Commit<'_>, scope: &str) -> Result<Option<gix::ObjectId>, ToolError> {
    let tree = commit.tree().map_err(|e| git_err("cannot read tree", e))?;
    Ok(tree
        .lookup_entry_by_path(scope)
        .map_err(|e| git_err("cannot look up path", e))?
        .map(|e| e.object_id()))
}

fn run_log(repo: &Repo, input: LogInput) -> Result<String, ToolError> {
    let n = input.n.unwrap_or(DEFAULT_LOG_COUNT).clamp(1, MAX_LOG_COUNT);
    let scope = repo.scope(input.path.as_deref())?;
    let start = match input.rev.as_deref() {
        Some(rev) => repo
            .repo
            .rev_parse_single(rev)
            .map_err(|e| ToolError::Failed(format!("cannot resolve `{rev}`: {e}")))?
            .detach(),
        None => match repo.repo.head_id() {
            Ok(id) => id.detach(),
            Err(_) => return Ok("no commits yet\n".into()),
        },
    };
    let walk = repo
        .repo
        .rev_walk([start])
        .sorting(gix::revision::walk::Sorting::ByCommitTime(
            gix::traverse::commit::simple::CommitTimeOrder::NewestFirst,
        ))
        .all()
        .map_err(|e| git_err("cannot walk history", e))?;
    let mut out = String::new();
    let mut shown = 0;
    for info in walk {
        let info = info.map_err(|e| git_err("history walk failed", e))?;
        let commit = repo
            .repo
            .find_commit(info.id)
            .map_err(|e| git_err("cannot read commit", e))?;
        if !scope.is_empty() {
            let here = entry_id(&commit, &scope)?;
            let mut touched = true;
            let mut has_parent = false;
            for pid in commit.parent_ids() {
                has_parent = true;
                let parent = repo
                    .repo
                    .find_commit(pid.detach())
                    .map_err(|e| git_err("cannot read parent", e))?;
                if entry_id(&parent, &scope)? == here {
                    touched = false;
                    break;
                }
            }
            if !has_parent {
                touched = here.is_some();
            }
            if !touched {
                continue;
            }
        }
        let msg = commit
            .message()
            .map_err(|e| git_err("bad commit message", e))?;
        let subject = msg.summary().to_str_lossy().into_owned();
        if input.oneline {
            out.push_str(&format!("{} {subject}\n", repo.short(info.id)));
        } else {
            let author = commit.author().map_err(|e| git_err("bad author", e))?;
            out.push_str(&format!(
                "commit {}\nAuthor: {} <{}>\nDate:   {}\n\n",
                info.id,
                author.name.to_str_lossy(),
                author.email.to_str_lossy(),
                author
                    .time()
                    .map_or_else(|_| "unknown".into(), |t| t.format_or_unix(ISO8601)),
            ));
            let full = msg.title.to_str_lossy().trim_end().to_string()
                + &msg
                    .body
                    .map(|b| format!("\n\n{}", b.to_str_lossy().trim_end()))
                    .unwrap_or_default();
            for line in full.lines() {
                if line.is_empty() {
                    out.push('\n');
                } else {
                    out.push_str(&format!("    {line}\n"));
                }
            }
            out.push('\n');
        }
        shown += 1;
        if shown >= n {
            break;
        }
    }
    Ok(if out.is_empty() {
        "no commits\n".into()
    } else {
        cap_output(out, "lower n or narrow with path")
    })
}

// ---- git_blame ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BlameInput {
    path: String,
    start_line: Option<u32>,
    end_line: Option<u32>,
    rev: Option<String>,
}

git_tool!(
    GitBlame,
    "git_blame",
    "Show which commit and author last changed each line of a file (as committed at HEAD, or at rev). \
     Use start_line/end_line (1-based, inclusive) to blame just a range.",
    json!({
        "type": "object",
        "properties": {
            "path": {"type": "string", "description": "File to blame, relative to the workspace root."},
            "start_line": {"type": "integer", "minimum": 1, "description": "First line (default 1)."},
            "end_line": {"type": "integer", "minimum": 1, "description": "Last line (default: end of file)."},
            "rev": {"type": "string", "description": "Blame the file as of this revision (default HEAD)."}
        },
        "required": ["path"],
        "additionalProperties": false
    }),
    run_blame
);

/// Who last changed a line, and when.
#[derive(Debug, Clone)]
pub(crate) struct LineAuthor {
    pub name: String,
    /// `YYYY-MM-DD`, or `unknown`.
    pub date: String,
    /// Seconds since the Unix epoch, 0 when the commit has no usable date.
    pub seconds: i64,
}

/// Commit authors looked up once per commit.
#[derive(Default)]
struct Authors(BTreeMap<gix::ObjectId, LineAuthor>);

impl Authors {
    fn of(&mut self, repo: &Repo, id: gix::ObjectId) -> Result<&LineAuthor, ToolError> {
        if let std::collections::btree_map::Entry::Vacant(slot) = self.0.entry(id) {
            let commit = repo
                .repo
                .find_commit(id)
                .map_err(|e| git_err("cannot read commit", e))?;
            let a = commit.author().map_err(|e| git_err("bad author", e))?;
            let time = a.time().ok();
            slot.insert(LineAuthor {
                name: a.name.to_str_lossy().into_owned(),
                date: time.map_or_else(
                    || "unknown".into(),
                    |t| t.format_or_unix(gix::date::time::format::SHORT),
                ),
                seconds: time.map_or(0, |t| t.seconds),
            });
        }
        Ok(&self.0[&id])
    }
}

/// The commit to blame from: `rev`, or HEAD.
fn blame_suspect(repo: &Repo, rev: Option<&str>) -> Result<gix::ObjectId, ToolError> {
    Ok(match rev {
        Some(rev) => repo
            .repo
            .rev_parse_single(rev)
            .map_err(|e| ToolError::Failed(format!("cannot resolve `{rev}`: {e}")))?
            .detach(),
        None => repo
            .repo
            .head_id()
            .map_err(|_| ToolError::Failed("the repository has no commits yet".into()))?
            .detach(),
    })
}

fn blame(
    repo: &Repo,
    rel: &str,
    suspect: gix::ObjectId,
    ranges: Option<std::ops::RangeInclusive<u32>>,
) -> Result<gix::blame::Outcome, ToolError> {
    let mut options = gix::repository::blame_file::Options::default();
    if let Some(range) = ranges {
        options.ranges = gix::blame::BlameRanges::from_one_based_inclusive_range(range)
            .map_err(|e| ToolError::InvalidInput(format!("bad line range: {e}")))?;
    }
    repo.repo
        .blame_file(BStr::new(rel.as_bytes()), suspect, options)
        .map_err(|e| ToolError::Failed(format!("cannot blame {rel}: {e}")))
}

fn run_blame(repo: &Repo, input: BlameInput) -> Result<String, ToolError> {
    let rel = repo.rel(&input.path)?;
    let suspect = blame_suspect(repo, input.rev.as_deref())?;
    let ranges = if input.start_line.is_some() || input.end_line.is_some() {
        let start = input.start_line.unwrap_or(1);
        let end = input.end_line.unwrap_or(u32::MAX);
        if start > end {
            return Err(ToolError::InvalidInput(
                "start_line is after end_line".into(),
            ));
        }
        Some(start..=end)
    } else {
        None
    };
    let outcome = blame(repo, &rel, suspect, ranges).map_err(|e| match e {
        ToolError::Failed(_) => ToolError::Failed(format!("cannot blame {}", input.path)),
        other => other,
    })?;
    let lines: Vec<&[u8]> = outcome.blob.split_inclusive(|&b| b == b'\n').collect();
    let mut authors = Authors::default();
    let mut out = String::new();
    for entry in &outcome.entries {
        let who = authors.of(repo, entry.commit_id)?;
        let name: String = who.name.chars().take(MAX_BLAME_NAME).collect();
        for i in entry.range_in_blamed_file() {
            let text = lines
                .get(i)
                .map_or(Cow::Borrowed(""), |l| String::from_utf8_lossy(l));
            out.push_str(&format!(
                "{} ({name:<w$} {}) {:>5}) {}\n",
                repo.short(entry.commit_id),
                who.date,
                i + 1,
                text.trim_end_matches(['\n', '\r']),
                w = MAX_BLAME_NAME
            ));
        }
    }
    Ok(cap_output(
        out,
        "use start_line and end_line to blame a range",
    ))
}

/// Blame for the lines of files as committed at HEAD, for tools that annotate their own
/// findings. Best effort by design: everything that goes wrong (no repository, no commits,
/// an untracked or hidden file) is `None`, never an error.
pub(crate) struct Blamer {
    repo: Repo,
    authors: Authors,
}

/// One file's blame: who last changed each line.
pub(crate) struct FileBlame {
    /// 1-based line to author.
    pub lines: std::collections::HashMap<usize, LineAuthor>,
}

impl Blamer {
    pub(crate) fn open(ctx: &ToolContext) -> Option<Blamer> {
        let repo = Repo::open(ctx).ok()?;
        repo.repo.head_id().ok()?;
        Some(Blamer {
            repo,
            authors: Authors::default(),
        })
    }

    /// The file as committed at HEAD, `None` when HEAD has no such file, and
    /// [`HeadContent::TooLarge`] (without reading it) when the blob is over `max_bytes`.
    pub(crate) fn head_content(&self, path: &str, max_bytes: u64) -> Option<HeadContent> {
        let rel = self.repo.rel(path).ok()?;
        let tree = self.repo.repo.head_commit().ok()?.tree().ok()?;
        let entry = tree.lookup_entry_by_path(&rel).ok()??;
        entry.mode().is_blob().then_some(())?;
        if self.repo.repo.find_header(entry.object_id()).ok()?.size() > max_bytes {
            return Some(HeadContent::TooLarge);
        }
        Some(HeadContent::Data(entry.object().ok()?.detach().data))
    }

    /// Who last changed the lines of the workspace-relative `path` from `first` to `last`
    /// (1-based, inclusive).
    pub(crate) fn lines(&mut self, path: &str, first: u32, last: u32) -> Option<FileBlame> {
        let rel = self.repo.rel(path).ok()?;
        let suspect = blame_suspect(&self.repo, None).ok()?;
        let outcome = blame(&self.repo, &rel, suspect, Some(first..=last)).ok()?;
        let mut lines = std::collections::HashMap::new();
        for entry in &outcome.entries {
            let who = self.authors.of(&self.repo, entry.commit_id).ok()?.clone();
            for i in entry.range_in_blamed_file() {
                lines.insert(i + 1, who.clone());
            }
        }
        Some(FileBlame { lines })
    }
}

/// What [`Blamer::head_content`] found.
pub(crate) enum HeadContent {
    Data(Vec<u8>),
    TooLarge,
}

// ---- added lines, for scan_secrets ----

/// A line the work tree adds relative to HEAD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddedLine {
    /// Workspace-relative path.
    pub path: String,
    /// 1-based line number in the work tree file.
    pub line: usize,
    pub text: String,
}

/// Repository-relative paths git reports as changed (staged or in the work tree), each with
/// the HEAD path its content came from when it was renamed. Untracked files are not
/// included; reading only changed files keeps this proportional to the change, not to the
/// repository.
fn changed_paths(repo: &Repo, scope: &str) -> Result<BTreeMap<String, Option<String>>, ToolError> {
    let platform = repo
        .repo
        .status(gix::progress::Discard)
        .map_err(|e| git_err("cannot compute status", e))?
        .untracked_files(gix::status::UntrackedFiles::None);
    let patterns: Vec<gix::bstr::BString> = (!scope.is_empty())
        .then(|| gix::bstr::BString::from(scope))
        .into_iter()
        .collect();
    let iter = platform
        .into_iter(patterns)
        .map_err(|e| git_err("cannot compute status", e))?;
    let mut changed = BTreeMap::new();
    for item in iter {
        match item.map_err(|e| git_err("status failed", e))? {
            gix::status::Item::TreeIndex(change) => {
                let source = match &change {
                    gix::diff::index::ChangeRef::Rewrite {
                        source_location, ..
                    } => Some(source_location.to_str_lossy().into_owned()),
                    _ => None,
                };
                changed.insert(change.location().to_str_lossy().into_owned(), source);
            }
            gix::status::Item::IndexWorktree(item) => {
                changed
                    .entry(item.rela_path().to_str_lossy().into_owned())
                    .or_insert(None);
            }
        }
    }
    Ok(changed)
}

/// Lines added by the uncommitted changes (staged, unstaged and untracked-but-not-ignored
/// files) relative to HEAD, limited to `path` when given. Files hidden by permission rules,
/// binary or oversized files, symlinks and files that cannot be read are left out. The
/// second value is the "hidden" note.
pub(crate) fn added_lines(
    ctx: &ToolContext,
    path: Option<&str>,
) -> Result<(Vec<AddedLine>, String), ToolError> {
    let repo = Repo::open(ctx)?;
    let scope = repo.scope(path)?;
    let head = repo.head_tree_files()?;
    let index = repo.index_files()?;
    // Unchanged tracked files are never read: only what status reports, plus untracked files.
    let mut candidates = changed_paths(&repo, &scope)?;
    let base = repo.workdir.join(&scope);
    if base.exists() {
        let walked = crate::walk::collect_files(&base, crate::walk::SCAN_WALK, &[], &[], &repo.vis)
            .map_err(ToolError::InvalidInput)?;
        for p in walked
            .iter()
            .filter_map(|p| p.strip_prefix(&repo.workdir).ok())
            .map(slash_path)
            .filter(|p| !index.contains_key(p))
        {
            candidates.entry(p).or_insert(None);
        }
    }
    let mut out = Vec::new();
    for (p, renamed_from) in candidates.iter().filter(|(p, _)| in_scope(p, &scope)) {
        if repo.hide(p) {
            continue;
        }
        let full = repo.workdir.join(p);
        // A path that resolves anywhere else has a symlink in it; following it could read
        // outside the workspace, past the permission rules.
        if full.canonicalize().ok().as_deref() != Some(full.as_path())
            || !full.is_file()
            || !crate::walk::is_scannable(&full)
        {
            continue; // deleted, symlink, binary or oversized
        }
        let Ok(new) = std::fs::read(&full) else {
            continue;
        };
        let old = renamed_from
            .as_ref()
            .and_then(|from| head.get(from))
            .or_else(|| head.get(p))
            .and_then(|b| repo.blob(b.id).ok())
            .unwrap_or_default();
        let (old, new) = (String::from_utf8_lossy(&old), String::from_utf8_lossy(&new));
        let shown = p
            .strip_prefix(&repo.prefix)
            .and_then(|r| r.strip_prefix('/'))
            .unwrap_or(p);
        for change in similar::TextDiff::from_lines(old.as_ref(), new.as_ref()).iter_all_changes() {
            if let (similar::ChangeTag::Insert, Some(i)) = (change.tag(), change.new_index()) {
                out.push(AddedLine {
                    path: shown.to_string(),
                    line: i + 1,
                    text: change.value().trim_end_matches(['\n', '\r']).to_string(),
                });
            }
        }
    }
    Ok((out, repo.vis.note()))
}

// ---- changed files, for the review step ----

/// What to compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeScope<'a> {
    /// The work tree (staged, unstaged and untracked files) against HEAD.
    WorkTree,
    /// git's `from..to`: what `to` has that `from` lacks, which is `to` against the merge
    /// base of the two (commits only on `from` do not show up as reverted).
    Range { from: &'a str, to: &'a str },
    /// What one commit changed: it against its first parent, or against the empty tree when
    /// it has no parent. For a merge, that is what the merge brought in.
    Commit { rev: &'a str },
}

/// A file a change touches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    /// Workspace-relative, `/`-separated.
    pub path: String,
    /// `A`dded (also untracked), `M`odified, `D`eleted, or (work tree only) `R`enamed.
    pub status: char,
}

/// The result of [`changed_files`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changes {
    pub files: Vec<ChangedFile>,
    /// For a revision scope, the full id of what the change is measured against (the merge
    /// base, the first parent, or the empty tree), usable as `from` of `git_diff`.
    pub base: Option<String>,
}

/// The files `scope` changes within the workspace, sorted by path. Paths that permission
/// rules deny (`ctx.path_filter`) are left out. This reads no file contents.
pub fn changed_files(ctx: &ToolContext, scope: ChangeScope<'_>) -> Result<Changes, ToolError> {
    use gix::status::index_worktree::iter::Summary;
    let repo = Repo::open(ctx)?;
    let mut found: BTreeMap<String, char> = BTreeMap::new();
    let mut base = None;
    match scope {
        ChangeScope::Range { .. } | ChangeScope::Commit { .. } => {
            let (old_id, new_commit) = match scope {
                ChangeScope::Range { from, to } => {
                    let (from_c, to_c) = (repo.commit_of(from)?, repo.commit_of(to)?);
                    let merge_base = repo
                        .repo
                        .merge_base(from_c.id, to_c.id)
                        .map_err(|e| git_err("cannot find the merge base", e))?
                        .ok_or_else(|| {
                            ToolError::Failed(format!(
                                "`{from}` and `{to}` have no common ancestor, so there is no merge base to compare against"
                            ))
                        })?;
                    (merge_base.detach(), to_c)
                }
                ChangeScope::Commit { rev } => {
                    let c = repo.commit_of(rev)?;
                    let parent = c.parent_ids().next().map(|p| p.detach());
                    (
                        parent.unwrap_or_else(|| repo.repo.object_hash().empty_tree()),
                        c,
                    )
                }
                ChangeScope::WorkTree => unreachable!("matched above"),
            };
            base = Some(old_id.to_string());
            let old = repo.rev_tree_files(&old_id.to_string())?;
            let new = repo.tree_files(
                &new_commit
                    .tree()
                    .map_err(|e| git_err("cannot read tree", e))?,
            )?;
            for p in old.keys().chain(new.keys()) {
                if in_scope(p, &repo.prefix) && old.get(p) != new.get(p) {
                    let status = match (old.contains_key(p), new.contains_key(p)) {
                        (false, _) => 'A',
                        (_, false) => 'D',
                        _ => 'M',
                    };
                    found.insert(p.clone(), status);
                }
            }
        }
        ChangeScope::WorkTree => {
            let platform = repo
                .repo
                .status(gix::progress::Discard)
                .map_err(|e| git_err("cannot compute status", e))?
                .untracked_files(gix::status::UntrackedFiles::Files);
            let patterns: Vec<gix::bstr::BString> = (!repo.prefix.is_empty())
                .then(|| gix::bstr::BString::from(repo.prefix.as_str()))
                .into_iter()
                .collect();
            let iter = platform
                .into_iter(patterns)
                .map_err(|e| git_err("cannot compute status", e))?;
            for item in iter {
                match item.map_err(|e| git_err("status failed", e))? {
                    gix::status::Item::TreeIndex(change) => {
                        use gix::diff::index::ChangeRef as C;
                        let status = match &change {
                            C::Addition { .. } => 'A',
                            C::Deletion { .. } => 'D',
                            C::Modification { .. } => 'M',
                            C::Rewrite { .. } => 'R',
                        };
                        found
                            .entry(change.location().to_str_lossy().into_owned())
                            .or_insert(status);
                    }
                    gix::status::Item::IndexWorktree(item) => {
                        let status = match item.summary() {
                            Some(Summary::Added | Summary::IntentToAdd) => 'A',
                            Some(Summary::Removed) => 'D',
                            Some(Summary::Modified | Summary::TypeChange | Summary::Conflict) => {
                                'M'
                            }
                            Some(Summary::Renamed | Summary::Copied) => 'R',
                            None => continue,
                        };
                        found
                            .entry(item.rela_path().to_str_lossy().into_owned())
                            .or_insert(status);
                    }
                }
            }
        }
    }
    let files = found
        .into_iter()
        .filter(|(p, _)| !repo.hide(p))
        .map(|(p, status)| ChangedFile {
            path: workspace_relative(&repo.prefix, &p),
            status,
        })
        .collect();
    Ok(Changes { files, base })
}

/// `path` (repository-relative) relative to the workspace's own directory `prefix`.
fn workspace_relative(prefix: &str, path: &str) -> String {
    path.strip_prefix(prefix)
        .and_then(|r| r.strip_prefix('/'))
        .unwrap_or(path)
        .to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testutil::Fixture;
    use gix::objs::tree::EntryKind;

    /// A repository created purely through gix, with the workspace at its root.
    pub(crate) struct TestRepo {
        pub fx: Fixture,
        repo: gix::Repository,
        clock: i64,
    }

    impl TestRepo {
        pub fn new() -> TestRepo {
            let fx = Fixture::new(&[]);
            let repo = gix::init(fx.root()).unwrap();
            TestRepo {
                fx,
                repo,
                clock: 1_700_000_000,
            }
        }

        /// Build a tree from HEAD's tree plus `changes` (`None` deletes).
        fn tree_with(&self, changes: &[(&str, Option<&str>)]) -> gix::ObjectId {
            let base = self
                .repo
                .head_commit()
                .ok()
                .map(|c| c.tree().unwrap())
                .unwrap_or_else(|| self.repo.empty_tree());
            let mut ed = base.edit().unwrap();
            for (path, content) in changes {
                match content {
                    Some(c) => {
                        let id = self.repo.write_blob(c.as_bytes()).unwrap();
                        ed.upsert(*path, EntryKind::Blob, id).unwrap();
                    }
                    None => {
                        ed.remove(*path).unwrap();
                    }
                }
            }
            ed.write().unwrap().detach()
        }

        /// HEAD's tree with `path` set to `content`, executable.
        fn tree_with_exec(&self, path: &str, content: &str) -> gix::ObjectId {
            let id = self.repo.write_blob(content.as_bytes()).unwrap();
            let mut ed = self
                .repo
                .head_commit()
                .unwrap()
                .tree()
                .unwrap()
                .edit()
                .unwrap();
            ed.upsert(path, EntryKind::BlobExecutable, id).unwrap();
            ed.write().unwrap().detach()
        }

        fn write_index(&self, tree: gix::ObjectId) {
            let mut index = self.repo.index_from_tree(&tree).unwrap();
            index.write(Default::default(), Default::default()).unwrap();
        }

        /// Write files to the work tree, commit them and sync the index.
        pub fn commit(&mut self, changes: &[(&str, Option<&str>)], msg: &str) -> gix::ObjectId {
            for (p, c) in changes {
                match c {
                    Some(c) => self.fx.write(p, c.as_bytes()),
                    None => std::fs::remove_file(self.fx.root().join(p)).unwrap(),
                }
            }
            self.commit_tree(changes, msg)
        }

        /// Commit `changes` on top of HEAD and sync the index, without touching the work tree.
        fn commit_tree(&mut self, changes: &[(&str, Option<&str>)], msg: &str) -> gix::ObjectId {
            let tree = self.tree_with(changes);
            self.clock += 60;
            let sig = gix::actor::Signature {
                name: "Test Author".into(),
                email: "test@example.com".into(),
                time: gix::date::Time::new(self.clock, 0),
            };
            let mut buf = gix::date::parse::TimeBuf::default();
            let mut buf2 = gix::date::parse::TimeBuf::default();
            let parents: Vec<gix::ObjectId> = self
                .repo
                .head_id()
                .ok()
                .map(|i| i.detach())
                .into_iter()
                .collect();
            let id = self
                .repo
                .commit_as(
                    sig.to_ref(&mut buf),
                    sig.to_ref(&mut buf2),
                    "HEAD",
                    msg,
                    tree,
                    parents,
                )
                .unwrap()
                .detach();
            self.write_index(tree);
            id
        }
    }

    impl TestRepo {
        /// A commit with the given parents whose tree is `base`'s tree plus `changes`; no
        /// reference, work tree or index is touched.
        fn side_commit(
            &mut self,
            parents: &[gix::ObjectId],
            base: Option<gix::ObjectId>,
            changes: &[(&str, Option<&str>)],
        ) -> gix::ObjectId {
            let start = match base {
                Some(b) => self.repo.find_commit(b).unwrap().tree().unwrap(),
                None => self.repo.empty_tree(),
            };
            let mut ed = start.edit().unwrap();
            for (path, content) in changes {
                match content {
                    Some(c) => {
                        let id = self.repo.write_blob(c.as_bytes()).unwrap();
                        ed.upsert(*path, EntryKind::Blob, id).unwrap();
                    }
                    None => {
                        ed.remove(*path).unwrap();
                    }
                }
            }
            let tree = ed.write().unwrap().detach();
            self.clock += 60;
            let sig = gix::actor::Signature {
                name: "Test Author".into(),
                email: "test@example.com".into(),
                time: gix::date::Time::new(self.clock, 0),
            };
            self.repo
                .write_object(&gix::objs::Commit {
                    tree,
                    parents: parents.iter().copied().collect(),
                    author: sig.clone(),
                    committer: sig,
                    encoding: None,
                    message: "side".into(),
                    extra_headers: Vec::new(),
                })
                .unwrap()
                .detach()
        }
    }

    async fn run<T: Tool>(t: &TestRepo, tool: T, input: Value) -> Result<String, ToolError> {
        t.fx.run(&tool, input).await
    }

    fn two_commit_repo() -> (TestRepo, gix::ObjectId, gix::ObjectId) {
        let mut t = TestRepo::new();
        let c1 = t.commit(
            &[
                ("a.txt", Some("one\ntwo\nthree\n")),
                ("sub/b.txt", Some("b1\n")),
                ("gone.txt", Some("bye\n")),
            ],
            "first commit",
        );
        let c2 = t.commit(
            &[
                ("a.txt", Some("one\nTWO\nthree\n")),
                ("gone.txt", None),
                ("c.txt", Some("c\n")),
            ],
            "second commit\n\nwith a body",
        );
        (t, c1, c2)
    }

    #[tokio::test]
    async fn added_lines_cover_staged_unstaged_and_untracked_changes() {
        let (t, _, _) = two_commit_repo();
        let lines = |path: Option<&str>| {
            let (added, _) = added_lines(&t.fx.ctx(), path).unwrap();
            added
                .into_iter()
                .map(|l| format!("{}:{}:{}", l.path, l.line, l.text))
                .collect::<Vec<_>>()
        };
        assert!(lines(None).is_empty(), "clean tree adds nothing");

        t.fx.write("a.txt", b"one\nTWO\nnew\nthree\n"); // unstaged insert
        t.fx.write("sub/n.txt", b"x\ny\n"); // untracked
        t.fx.write("c.txt", b""); // emptied: removes only
        t.fx.write(".gitignore", b"ign.txt\n");
        t.fx.write("ign.txt", b"ignored\n");
        std::fs::remove_file(t.fx.root().join("sub/b.txt")).unwrap(); // deleted
        assert_eq!(
            lines(None),
            [
                ".gitignore:1:ign.txt",
                "a.txt:3:new",
                "sub/n.txt:1:x",
                "sub/n.txt:2:y"
            ]
        );
        assert_eq!(lines(Some("sub")), ["sub/n.txt:1:x", "sub/n.txt:2:y"]);
        assert!(added_lines(&t.fx.ctx(), Some("../x")).is_err());
    }

    /// `path:line:text` for every added line.
    fn added(t: &TestRepo, path: Option<&str>) -> Vec<String> {
        let (added, _) = added_lines(&t.fx.ctx(), path).unwrap();
        added
            .into_iter()
            .map(|l| format!("{}:{}:{}", l.path, l.line, l.text))
            .collect()
    }

    #[tokio::test]
    async fn added_lines_follow_the_work_tree_for_staged_then_edited_files() {
        let mut t = TestRepo::new();
        t.commit(&[("a.txt", Some("one\ntwo\n"))], "init");
        // staged: a line appended; then edited again in the work tree
        t.write_index(t.tree_with(&[("a.txt", Some("one\ntwo\nstaged\n"))]));
        t.fx.write("a.txt", b"zero\none\ntwo\nstaged\nlater\n");
        assert_eq!(
            added(&t, None),
            ["a.txt:1:zero", "a.txt:4:staged", "a.txt:5:later"]
        );
    }

    #[tokio::test]
    async fn added_lines_see_a_staged_rename_as_only_its_edits() {
        let mut t = TestRepo::new();
        let body = "l1\nl2\nl3\nl4\nl5\nl6\n";
        t.commit(&[("old.txt", Some(body))], "init");
        std::fs::rename(t.fx.root().join("old.txt"), t.fx.root().join("new.txt")).unwrap();
        t.write_index(t.tree_with(&[("old.txt", None), ("new.txt", Some(body))]));
        assert!(added(&t, None).is_empty(), "a pure rename adds nothing");
        t.fx.write("new.txt", format!("{body}extra\n").as_bytes());
        assert_eq!(added(&t, None), ["new.txt:7:extra"]);
    }

    #[tokio::test]
    async fn added_lines_handle_crlf_and_non_utf8_files() {
        let mut t = TestRepo::new();
        t.commit(&[("w.txt", Some("a\r\nb\r\n"))], "init");
        t.fx.write("w.txt", b"a\r\nb\r\nc\r\n");
        t.fx.write("latin.txt", b"ok\n\xe9 caf\xe9\n");
        assert_eq!(
            added(&t, None),
            [
                "latin.txt:1:ok",
                "latin.txt:2:\u{fffd} caf\u{fffd}",
                "w.txt:3:c"
            ]
        );
    }

    #[tokio::test]
    async fn added_lines_skip_symlinks_deleted_and_binary_files() {
        let mut t = TestRepo::new();
        t.commit(
            &[("a.txt", Some("one\n")), ("gone.txt", Some("bye\n"))],
            "init",
        );
        let outside = t.fx.dir.path().join("outside.txt");
        std::fs::write(&outside, "outside\n").unwrap();
        // a tracked file replaced by a link out of the workspace, an untracked link too
        std::fs::remove_file(t.fx.root().join("a.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, t.fx.root().join("a.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, t.fx.root().join("new_link")).unwrap();
        std::fs::remove_file(t.fx.root().join("gone.txt")).unwrap();
        t.fx.write("blob.bin", b"text\0binary\n");
        t.fx.write("ok.txt", b"fine\n");
        assert_eq!(added(&t, None), ["ok.txt:1:fine"]);
    }

    #[tokio::test]
    async fn added_lines_check_permissions_before_reading() {
        let mut t = TestRepo::new();
        t.commit(&[("a.txt", Some("one\n"))], "init");
        t.fx.write("a.txt", b"one\nsecret\n");
        t.fx.write("denied/x.txt", b"hidden\n");
        t.fx.deny(&["denied/**", "a.txt"]);
        let (added, note) = added_lines(&t.fx.ctx(), None).unwrap();
        assert!(added.is_empty(), "{added:?}");
        assert!(note.contains("2 paths hidden"), "{note}");
    }

    #[tokio::test]
    async fn added_lines_work_on_an_unborn_branch() {
        let t = TestRepo::new();
        t.fx.write("u.txt", b"untracked\n");
        t.fx.write("s.txt", b"staged\n");
        t.write_index(t.tree_with(&[("s.txt", Some("staged\n"))]));
        assert_eq!(added(&t, None), ["s.txt:1:staged", "u.txt:1:untracked"]);
    }

    #[tokio::test]
    async fn added_lines_in_a_subdirectory_workspace_use_workspace_paths() {
        let fx = Fixture::new(&[]);
        let repo = gix::init(fx.dir.path()).unwrap();
        let mut t = TestRepo {
            fx,
            repo,
            clock: 1_700_000_000,
        };
        let outer = t.fx.dir.path().join("outer.txt");
        std::fs::write(&outer, "o\n").unwrap();
        t.fx.write("x.txt", b"x1\n");
        t.commit_tree(
            &[("outer.txt", Some("o\n")), ("ws/x.txt", Some("x1\n"))],
            "init",
        );
        std::fs::write(&outer, "o\nchanged\n").unwrap();
        t.fx.write("x.txt", b"x1\nx2\n");
        t.fx.write("y.txt", b"y\n");
        assert_eq!(added(&t, None), ["x.txt:2:x2", "y.txt:1:y"]);
        assert_eq!(added(&t, Some("y.txt")), ["y.txt:1:y"]);
    }

    fn files_of(t: &TestRepo, scope: ChangeScope<'_>) -> Vec<(String, char)> {
        changed_files(&t.fx.ctx(), scope)
            .unwrap()
            .files
            .into_iter()
            .map(|f| (f.path, f.status))
            .collect()
    }

    fn error_of(t: &TestRepo, scope: ChangeScope<'_>) -> String {
        changed_files(&t.fx.ctx(), scope).unwrap_err().to_string()
    }

    #[test]
    fn changed_files_for_the_work_tree_and_for_revisions() {
        let (t, c1, c2) = two_commit_repo();
        let names = |scope| files_of(&t, scope);
        let (c1, c2) = (c1.to_string(), c2.to_string());
        let want = [
            ("a.txt".into(), 'M'),
            ("c.txt".into(), 'A'),
            ("gone.txt".into(), 'D'),
        ];
        assert_eq!(names(ChangeScope::Range { from: &c1, to: &c2 }), want);
        assert_eq!(
            names(ChangeScope::Range {
                from: "HEAD~1",
                to: "HEAD"
            }),
            want
        );
        assert_eq!(names(ChangeScope::Commit { rev: "HEAD" }), want);
        let changes = changed_files(&t.fx.ctx(), ChangeScope::Commit { rev: "HEAD" }).unwrap();
        assert_eq!(changes.base.as_deref(), Some(c1.as_str()));
        assert!(
            names(ChangeScope::Range {
                from: "HEAD",
                to: "HEAD"
            })
            .is_empty()
        );
        let e = error_of(
            &t,
            ChangeScope::Range {
                from: "nope",
                to: "HEAD",
            },
        );
        assert!(e.contains("cannot resolve `nope`"), "{e}");
        // the error names the revision the user gave, not its parent
        let e = error_of(&t, ChangeScope::Commit { rev: "nope" });
        assert!(
            e.contains("cannot resolve `nope`") && !e.contains("nope^"),
            "{e}"
        );
        // a clean tree has no changes; edits, new and removed files show up
        assert!(names(ChangeScope::WorkTree).is_empty());
        t.fx.write("a.txt", b"edited\n");
        t.fx.write("new/n.txt", b"n\n");
        std::fs::remove_file(t.fx.root().join("c.txt")).unwrap();
        assert_eq!(
            names(ChangeScope::WorkTree),
            [
                ("a.txt".into(), 'M'),
                ("c.txt".into(), 'D'),
                ("new/n.txt".into(), 'A')
            ]
        );
    }

    #[test]
    fn a_range_is_measured_from_the_merge_base() {
        // base --- main2 (main moved on: adds m.txt)
        //     \--- topic (adds t.txt, edits a.txt)
        let mut t = TestRepo::new();
        let base = t.commit(&[("a.txt", Some("a\n")), ("b.txt", Some("b\n"))], "base");
        let main2 = t.side_commit(&[base], Some(base), &[("m.txt", Some("m\n"))]);
        let topic = t.side_commit(
            &[base],
            Some(base),
            &[("t.txt", Some("t\n")), ("a.txt", Some("a2\n"))],
        );
        let (main2, topic, base) = (main2.to_string(), topic.to_string(), base.to_string());
        // only what topic did; m.txt is not shown as removed
        let changes = changed_files(
            &t.fx.ctx(),
            ChangeScope::Range {
                from: &main2,
                to: &topic,
            },
        )
        .unwrap();
        let names: Vec<_> = changes
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.status))
            .collect();
        assert_eq!(names, [("a.txt", 'M'), ("t.txt", 'A')]);
        assert_eq!(changes.base.as_deref(), Some(base.as_str()));
        // the other way round: what main2 did
        assert_eq!(
            files_of(
                &t,
                ChangeScope::Range {
                    from: &topic,
                    to: &main2
                }
            ),
            [("m.txt".into(), 'A')]
        );
    }

    #[test]
    fn unrelated_histories_have_no_merge_base() {
        let mut t = TestRepo::new();
        let a = t.commit(&[("a.txt", Some("a\n"))], "a");
        let b = t.side_commit(&[], None, &[("b.txt", Some("b\n"))]);
        let (a, b) = (a.to_string(), b.to_string());
        let e = error_of(&t, ChangeScope::Range { from: &a, to: &b });
        assert!(e.contains("no common ancestor") && e.contains(&a), "{e}");
    }

    #[tokio::test]
    async fn a_root_commit_is_compared_with_the_empty_tree() {
        let mut t = TestRepo::new();
        t.commit(&[("a.txt", Some("a\n")), ("d/b.txt", Some("b\n"))], "root");
        let changes = changed_files(&t.fx.ctx(), ChangeScope::Commit { rev: "HEAD" }).unwrap();
        let names: Vec<_> = changes
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.status))
            .collect();
        assert_eq!(names, [("a.txt", 'A'), ("d/b.txt", 'A')]);
        // the base is the empty tree, which git_diff accepts as `from`
        let base = changes.base.unwrap();
        assert_eq!(base, t.repo.object_hash().empty_tree().to_string());
        let out = run(&t, GitDiff, json!({"from": base, "to": "HEAD"}))
            .await
            .unwrap();
        assert!(out.contains("+a") && out.contains("b/d/b.txt"), "{out}");
    }

    #[test]
    fn a_merge_commit_is_compared_with_its_first_parent() {
        let mut t = TestRepo::new();
        let base = t.commit(&[("a.txt", Some("a\n"))], "base");
        let main2 = t.side_commit(&[base], Some(base), &[("m.txt", Some("m\n"))]);
        let topic = t.side_commit(&[base], Some(base), &[("t.txt", Some("t\n"))]);
        let merge = t.side_commit(&[main2, topic], Some(main2), &[("t.txt", Some("t\n"))]);
        let merge = merge.to_string();
        let changes = changed_files(&t.fx.ctx(), ChangeScope::Commit { rev: &merge }).unwrap();
        assert_eq!(changes.base, Some(main2.to_string()));
        let names: Vec<_> = changes.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(names, ["t.txt"]);
    }

    #[test]
    fn a_range_on_an_unborn_branch_says_there_are_no_commits() {
        let t = TestRepo::new();
        for scope in [
            ChangeScope::Range {
                from: "HEAD",
                to: "HEAD",
            },
            ChangeScope::Commit { rev: "HEAD" },
        ] {
            let e = error_of(&t, scope);
            assert!(e.contains("no commits yet"), "{e}");
        }
    }

    #[test]
    fn changed_files_hide_denied_paths() {
        let (mut t, _, _) = two_commit_repo();
        t.fx.write("secret/k.txt", b"k\n");
        t.fx.write("a.txt", b"edited\n");
        t.fx.deny(&["secret/**"]);
        let files = changed_files(&t.fx.ctx(), ChangeScope::WorkTree)
            .unwrap()
            .files;
        assert_eq!(
            files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            ["a.txt"]
        );
    }

    #[tokio::test]
    async fn status_clean_modified_staged_untracked() {
        let (t, _, _) = two_commit_repo();
        let out = run(&t, GitStatus, json!({})).await.unwrap();
        assert!(
            out.contains("On branch main") || out.contains("On branch master"),
            "{out}"
        );
        assert!(out.ends_with("Working tree clean\n"), "{out}");

        t.fx.write("a.txt", b"one\nTWO!\nthree\n"); // unstaged edit
        t.fx.write("new.txt", b"x\n"); // untracked
        let staged = t.tree_with(&[("c.txt", Some("c2\n"))]);
        t.write_index(staged); // index differs from HEAD, work tree has the old c.txt
        t.fx.write("c.txt", b"c2\n");
        let out = run(&t, GitStatus, json!({})).await.unwrap();
        assert!(out.contains("Staged:\n  M c.txt\n"), "{out}");
        assert!(out.contains("Unstaged:\n  M a.txt\n"), "{out}");
        assert!(out.contains("Untracked:\n  ? new.txt\n"), "{out}");
        // deterministic
        assert_eq!(run(&t, GitStatus, json!({})).await.unwrap(), out);
    }

    #[tokio::test]
    async fn diff_modes() {
        let (t, c1, c2) = two_commit_repo();
        assert_eq!(
            run(&t, GitDiff, json!({})).await.unwrap(),
            "no differences\n"
        );

        t.fx.write("a.txt", b"one\nTWO\nthree\nfour\n");
        t.fx.write("sub/b.txt", b"b2\n");
        let out = run(&t, GitDiff, json!({})).await.unwrap();
        assert!(out.contains("diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,4 @@\n one\n TWO\n three\n+four\n"), "{out}");
        assert!(out.contains("-b1\n+b2\n"), "{out}");
        // path limits
        let out = run(&t, GitDiff, json!({"path": "sub"})).await.unwrap();
        assert!(out.contains("sub/b.txt") && !out.contains("a.txt"), "{out}");
        let out = run(&t, GitDiff, json!({"path": "a.txt"})).await.unwrap();
        assert!(out.contains("a.txt") && !out.contains("sub/"), "{out}");

        // staged: index vs HEAD
        let idx = t.tree_with(&[("c.txt", Some("c staged\n")), ("new.txt", Some("n\n"))]);
        t.write_index(idx);
        let out = run(&t, GitDiff, json!({"staged": true})).await.unwrap();
        assert!(out.contains("-c\n+c staged\n"), "{out}");
        assert!(
            out.contains("new file\n--- /dev/null\n+++ b/new.txt"),
            "{out}"
        );

        // between revisions
        let out = run(
            &t,
            GitDiff,
            json!({"from": c1.to_string(), "to": c2.to_string()}),
        )
        .await
        .unwrap();
        assert!(out.contains("-two\n+TWO\n"), "{out}");
        assert!(
            out.contains("deleted file\n--- a/gone.txt\n+++ /dev/null"),
            "{out}"
        );
        assert!(
            out.contains("new file\n--- /dev/null\n+++ b/c.txt"),
            "{out}"
        );
        let out = run(&t, GitDiff, json!({"from": "HEAD~1"})).await.unwrap();
        assert!(out.contains("-two\n+TWO"), "{out}");
        let out = run(&t, GitDiff, json!({"from": "HEAD~1", "path": "c.txt"}))
            .await
            .unwrap();
        assert!(out.contains("c.txt") && !out.contains("a.txt"), "{out}");

        for (input, want) in [
            (json!({"to": "HEAD"}), "requires `from`"),
            (
                json!({"from": "HEAD", "staged": true}),
                "cannot be combined",
            ),
            (json!({"from": "no-such-rev"}), "cannot resolve"),
            (json!({"path": "../x"}), "outside"),
        ] {
            let e = run(&t, GitDiff, input.clone())
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains(want), "{input}: {e}");
        }
    }

    #[tokio::test]
    async fn status_shows_renames_and_untracked_directories() {
        let (t, _, _) = two_commit_repo();
        // `git mv a.txt renamed.txt`: index and work tree agree
        let staged = t.tree_with(&[("a.txt", None), ("renamed.txt", Some("one\nTWO\nthree\n"))]);
        t.write_index(staged);
        std::fs::remove_file(t.fx.root().join("a.txt")).unwrap();
        t.fx.write("renamed.txt", b"one\nTWO\nthree\n");
        t.fx.write("newdir/deep/x.txt", b"x\n");
        t.fx.write("lone.txt", b"y\n");
        let out = run(&t, GitStatus, json!({})).await.unwrap();
        assert!(
            out.ends_with(
                "Staged:\n  R a.txt -> renamed.txt\nUntracked:\n  ? lone.txt\n  ? newdir/\n"
            ),
            "{out}"
        );
    }

    #[tokio::test]
    async fn diff_shows_mode_changes() {
        let (t, _, _) = two_commit_repo();
        let mode_only = "diff --git a/a.txt b/a.txt\nold mode 100644\nnew mode 100755\n";
        // staged: the index records a new mode for unchanged content
        let idx = t.tree_with_exec("a.txt", "one\nTWO\nthree\n");
        t.write_index(idx);
        let out = run(&t, GitDiff, json!({"staged": true})).await.unwrap();
        assert_eq!(out, mode_only);
        // unstaged: chmod on disk
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let (t, _, _) = two_commit_repo();
            let p = t.fx.root().join("a.txt");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(run(&t, GitDiff, json!({})).await.unwrap(), mode_only);
            // mode and content together
            t.fx.write("a.txt", b"one\nchanged\nthree\n");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            let out = run(&t, GitDiff, json!({})).await.unwrap();
            assert!(
                out.starts_with(
                    "diff --git a/a.txt b/a.txt\nold mode 100644\nnew mode 100755\n--- a/a.txt\n"
                ),
                "{out}"
            );
        }
    }

    #[tokio::test]
    async fn staged_diff_reports_exact_renames_only() {
        let (t, _, _) = two_commit_repo();
        let idx = t.tree_with(&[("a.txt", None), ("renamed.txt", Some("one\nTWO\nthree\n"))]);
        t.write_index(idx);
        let out = run(&t, GitDiff, json!({"staged": true})).await.unwrap();
        assert_eq!(
            out,
            "diff --git a/a.txt b/renamed.txt\nsimilarity index 100%\nrename from a.txt\nrename to renamed.txt\n"
        );
        // the scope applies to both ends
        let out = run(&t, GitDiff, json!({"staged": true, "path": "renamed.txt"}))
            .await
            .unwrap();
        assert!(
            out.starts_with("diff --git a/renamed.txt b/renamed.txt\nnew file\n"),
            "{out}"
        );
        // a rename that also edits the file is shown as delete plus add (no similarity scoring)
        let idx = t.tree_with(&[
            ("a.txt", None),
            ("renamed.txt", Some("one\nTWO\nthree\nfour\n")),
        ]);
        t.write_index(idx);
        let out = run(&t, GitDiff, json!({"staged": true})).await.unwrap();
        assert!(
            out.contains("deleted file\n") && out.contains("new file\n"),
            "{out}"
        );
        assert!(!out.contains("rename from"), "{out}");
    }

    #[tokio::test]
    async fn path_arguments_stay_inside_the_workspace() {
        let (t, _, _) = two_commit_repo();
        for path in [
            "../x.gitignore",
            "../.git/config",
            "sub/../../x.gitignore",
            "/etc/passwd",
        ] {
            for tool in ["git_diff", "git_log"] {
                let r = match tool {
                    "git_diff" => run(&t, GitDiff, json!({"path": path})).await,
                    _ => run(&t, GitLog, json!({"path": path})).await,
                };
                let e = r.unwrap_err().to_string();
                assert!(e.contains("outside"), "{tool} {path}: {e}");
            }
            let e = run(&t, GitBlame, json!({"path": path})).await.unwrap_err();
            assert!(e.to_string().contains("outside"), "{path}: {e}");
        }
        // .git may be named by a read-only query, and names that merely contain it are ordinary
        for path in [".git", ".git/config", ".gitignore", "a.gitignore"] {
            run(&t, GitDiff, json!({"path": path})).await.unwrap();
        }
    }

    /// With the workspace in a subdirectory, queries without a path cover that directory,
    /// not the whole repository.
    #[tokio::test]
    async fn queries_default_to_the_workspace_directory() {
        let mut t = TestRepo::new();
        let c1 = t.commit(
            &[("top.txt", Some("t0\n")), ("sub/in.txt", Some("i0\n"))],
            "both",
        );
        let c2 = t.commit(&[("top.txt", Some("t1\n"))], "only top");
        let c3 = t.commit(&[("sub/in.txt", Some("i1\n"))], "only sub");
        let sub = ToolContext::new(t.fx.root().join("sub"));
        let short = |id: &gix::ObjectId| id.to_string()[..8].to_string();
        // history
        let out = GitLog
            .call(json!({"oneline": true}), &sub)
            .await
            .unwrap()
            .content;
        assert_eq!(
            out,
            format!("{} only sub\n{} both\n", short(&c3), short(&c1))
        );
        assert!(!out.contains(&short(&c2)));
        // work tree and index
        t.fx.write("top.txt", b"t2\n");
        t.fx.write("sub/in.txt", b"i2\n");
        let out = GitDiff.call(json!({}), &sub).await.unwrap().content;
        assert!(
            out.contains("sub/in.txt") && !out.contains("top.txt"),
            "{out}"
        );
        let idx = t.tree_with(&[("top.txt", Some("t3\n")), ("sub/in.txt", Some("i3\n"))]);
        t.write_index(idx);
        let out = GitDiff
            .call(json!({"staged": true}), &sub)
            .await
            .unwrap()
            .content;
        assert!(
            out.contains("sub/in.txt") && !out.contains("top.txt"),
            "{out}"
        );
        // revisions
        let out = GitDiff
            .call(json!({"from": c1.to_string(), "to": c3.to_string()}), &sub)
            .await
            .unwrap()
            .content;
        assert!(
            out.contains("sub/in.txt") && !out.contains("top.txt"),
            "{out}"
        );
        // status
        let out = GitStatus.call(json!({}), &sub).await.unwrap().content;
        assert!(
            out.contains("sub/in.txt") && !out.contains("top.txt"),
            "{out}"
        );
        // an explicit path is still relative to the workspace
        let out = GitDiff
            .call(json!({"path": "in.txt"}), &sub)
            .await
            .unwrap()
            .content;
        assert!(out.contains("sub/in.txt"), "{out}");
    }

    #[tokio::test]
    async fn log_formats_limits_and_path_filter() {
        let (t, c1, c2) = two_commit_repo();
        let out = run(&t, GitLog, json!({"oneline": true})).await.unwrap();
        assert_eq!(
            out,
            format!(
                "{} second commit\n{} first commit\n",
                &c2.to_string()[..8],
                &c1.to_string()[..8]
            )
        );
        let out = run(&t, GitLog, json!({"n": 1})).await.unwrap();
        assert!(
            out.starts_with(&format!(
                "commit {c2}\nAuthor: Test Author <test@example.com>\nDate:   2023-11-14 "
            )),
            "{out}"
        );
        assert!(
            out.contains("    second commit\n\n    with a body\n"),
            "{out}"
        );
        assert!(!out.contains("first commit"), "{out}");
        // path filter: sub/b.txt only changed in the first commit
        let out = run(&t, GitLog, json!({"oneline": true, "path": "sub/b.txt"}))
            .await
            .unwrap();
        assert_eq!(out, format!("{} first commit\n", &c1.to_string()[..8]));
        let out = run(&t, GitLog, json!({"oneline": true, "path": "c.txt"}))
            .await
            .unwrap();
        assert_eq!(out, format!("{} second commit\n", &c2.to_string()[..8]));
        let out = run(&t, GitLog, json!({"oneline": true, "rev": "HEAD~1"}))
            .await
            .unwrap();
        assert_eq!(out, format!("{} first commit\n", &c1.to_string()[..8]));
        let out = run(&t, GitLog, json!({"oneline": true, "path": "nothing"}))
            .await
            .unwrap();
        assert_eq!(out, "no commits\n");
    }

    #[tokio::test]
    async fn blame_attributes_lines_to_commits() {
        let (t, c1, c2) = two_commit_repo();
        let out = run(&t, GitBlame, json!({"path": "a.txt"})).await.unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "{out}");
        assert!(
            lines[0].starts_with(&c1.to_string()[..8]) && lines[0].ends_with(") one"),
            "{out}"
        );
        assert!(
            lines[1].starts_with(&c2.to_string()[..8]) && lines[1].ends_with(") TWO"),
            "{out}"
        );
        assert!(
            lines[1].contains("Test Author") && lines[1].contains("2023-11-14"),
            "{out}"
        );
        let out = run(
            &t,
            GitBlame,
            json!({"path": "a.txt", "start_line": 2, "end_line": 2}),
        )
        .await
        .unwrap();
        assert_eq!(out.lines().count(), 1, "{out}");
        assert!(out.contains("    2) TWO"), "{out}");
        let e = run(&t, GitBlame, json!({"path": "missing.txt"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("cannot blame"), "{e}");
    }

    #[tokio::test]
    async fn not_a_repository_and_empty_repository() {
        let fx = Fixture::new(&[]);
        let e = fx.run(&GitStatus, json!({})).await.unwrap_err().to_string();
        assert!(e.contains("not inside a git repository"), "{e}");
        let t = TestRepo::new();
        let out = run(&t, GitStatus, json!({})).await.unwrap();
        assert!(out.contains("no commits yet"), "{out}");
        assert_eq!(
            run(&t, GitLog, json!({})).await.unwrap(),
            "no commits yet\n"
        );
    }

    /// Deny rules for `secrets/**` hold for every git tool, not just `read_file`.
    #[tokio::test]
    async fn deny_rules_hide_paths_from_git_output() {
        let mut t = TestRepo::new();
        t.commit(
            &[
                ("a.txt", Some("a\n")),
                ("secrets/k", Some("key1\n")),
                ("secrets/old", Some("old\n")),
            ],
            "first",
        );
        t.commit(
            &[("secrets/old", None), ("secrets/new", Some("moved\n"))],
            "second",
        );
        t.fx.write("a.txt", b"a2\n");
        t.fx.write("secrets/k", b"key2\n");
        t.fx.write("secrets/untracked", b"u\n");
        t.fx.symlink("secrets", "alias");
        t.fx.deny(&["secrets/**"]);
        let hidden = |n: usize| format!("({n} paths hidden by permission rules)\n");

        let out = run(&t, GitStatus, json!({})).await.unwrap();
        assert!(
            out.contains("  M a.txt\n") && !out.contains("secrets/k"),
            "{out}"
        );
        assert!(!out.contains("untracked"), "{out}");
        assert!(out.ends_with(&hidden(2)), "{out}");

        let out = run(&t, GitDiff, json!({})).await.unwrap();
        assert!(out.contains("a.txt") && !out.contains("key"), "{out}");
        assert!(
            out.ends_with("(1 path hidden by permission rules)\n"),
            "{out}"
        );
        // revision ranges list files too
        let out = run(&t, GitDiff, json!({"from": "HEAD~1"})).await.unwrap();
        assert_eq!(out, format!("no differences\n{}", hidden(2)));

        // a denied path as the scope, as written or through a link
        for (tool, input) in [
            ("diff", json!({"path": "secrets"})),
            ("diff", json!({"path": "secrets/k"})),
            ("diff", json!({"path": "alias"})),
            ("log", json!({"path": "secrets"})),
            ("log", json!({"path": "alias/k"})),
            ("blame", json!({"path": "secrets/k"})),
            ("blame", json!({"path": "alias/k"})),
        ] {
            let r = match tool {
                "diff" => run(&t, GitDiff, input.clone()).await,
                "log" => run(&t, GitLog, input.clone()).await,
                _ => run(&t, GitBlame, input.clone()).await,
            };
            assert!(
                matches!(&r, Err(ToolError::Denied(m)) if m.contains("permissions rule")),
                "{tool} {input}: {r:?}"
            );
        }
        // other paths still work
        assert!(run(&t, GitBlame, json!({"path": "a.txt"})).await.is_ok());
        assert!(run(&t, GitLog, json!({"path": "a.txt"})).await.is_ok());
    }
}
