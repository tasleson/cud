//! Safe file mutation helpers: write-path confinement and atomic replacement.

use codeforme_core::ToolError;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

/// Mode for newly created files (the process umask is not consulted).
#[cfg(unix)]
const NEW_FILE_MODE: u32 = 0o644;
const GIT_DIR: &str = ".git";
/// Prefix of the temp files [`atomic_write`] leaves in a directory for a moment. The search
/// tools skip them, so a concurrent grep never reports a half-written file.
pub(crate) const TEMP_PREFIX: &str = ".codeforme-tmp-";

/// Canonical path of `requested` under `root` where the final path (and some of its
/// parents) may not exist yet: the deepest existing ancestor is canonicalized and must lie
/// inside the workspace; the rest must be plain names (no `..`).
fn resolve_confined(root: &Path, requested: &str) -> Result<(PathBuf, PathBuf), ToolError> {
    let root = root.canonicalize().map_err(|e| {
        ToolError::Failed(format!(
            "workspace root {} is unavailable: {e}",
            root.display()
        ))
    })?;
    let outside = || ToolError::Denied(format!("path `{requested}` is outside the workspace root"));
    let candidate = root.join(requested);
    let mut existing = candidate.as_path();
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    let base = loop {
        match existing.canonicalize() {
            Ok(c) => break c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // `file_name` is None for `..`: such a path cannot be confined lexically.
                let (Some(name), Some(parent)) = (existing.file_name(), existing.parent()) else {
                    return Err(ToolError::Denied(format!(
                        "path `{requested}` has `..` through a missing directory"
                    )));
                };
                tail.push(name);
                existing = parent;
            }
            Err(e) => {
                return Err(ToolError::Failed(format!("cannot access {requested}: {e}")));
            }
        }
    };
    if !base.starts_with(&root) {
        return Err(outside());
    }
    let mut full = base;
    full.extend(tail.iter().rev());
    if !full.starts_with(&root) {
        return Err(outside());
    }
    Ok((root, full))
}

/// Like [`crate::resolve_in_workspace`], but the final path (and some of its parents)
/// may not exist yet. The deepest existing ancestor is canonicalized and must lie inside
/// the workspace; the rest must be plain names (no `..`). Writes into `.git` are refused
/// even though they would be inside the workspace.
pub fn resolve_for_write(root: &Path, requested: &str) -> Result<PathBuf, ToolError> {
    let (root, full) = resolve_confined(root, requested)?;
    let rel = full.strip_prefix(&root).expect("confined");
    if rel
        .components()
        .any(|c| matches!(c, Component::Normal(n) if n.eq_ignore_ascii_case(GIT_DIR)))
    {
        return Err(ToolError::Denied(format!(
            "`{requested}` is inside .git, which the agent may not modify"
        )));
    }
    Ok(full)
}

/// [`resolve_for_write`] without the `.git` rule, for read-only queries about a path that
/// may not exist (a deleted file, a path in an old revision). Still confined to the
/// workspace.
pub fn resolve_for_read(root: &Path, requested: &str) -> Result<PathBuf, ToolError> {
    resolve_confined(root, requested).map(|(_, full)| full)
}

/// Replace `path` with `bytes` atomically: write a temp file in the same directory, then
/// rename it over the target. An existing file keeps its permissions. Parent directories
/// must exist.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    atomic_write_with_mode(path, bytes, None)
}

/// Like [`atomic_write`], but a file that does not exist yet gets the permission bits
/// `new_mode` (default 0644), e.g. to keep a renamed script executable.
pub fn atomic_write_with_mode(
    path: &Path,
    bytes: &[u8],
    new_mode: Option<u32>,
) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .tempfile_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    match fs::metadata(path) {
        Ok(meta) => fs::set_permissions(tmp.path(), meta.permissions())?,
        #[cfg(unix)]
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            use std::os::unix::fs::PermissionsExt;
            let mode = new_mode.map_or(NEW_FILE_MODE, |m| m & 0o777);
            fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    tmp.persist(path).map_err(|e| e.error)?;
    // Make the rename itself durable too. A directory that cannot be opened or synced
    // (some file systems refuse) does not undo a write that already happened.
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_confinement_table() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(dir.path().join("outside.txt"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path(), root.join("escape")).unwrap();
        // (requested, ok)
        let cases = [
            ("new.txt", true),
            ("sub/new.txt", true),
            ("sub/deep/er/new.txt", true),
            ("sub/../new.txt", true),
            ("../evil.txt", false),
            ("sub/nope/../../../evil.txt", false),
            ("nope/../../evil.txt", false),
            ("/etc/evil", false),
            ("escape/evil.txt", false),
            (".git/config", false),
            (".git/hooks/pre-commit", false),
            ("sub/.git/x", false),
            (".gitignore", true),
            // case-insensitive file systems reach .git under other spellings
            (".GIT/config", false),
            ("sub/.Git/x", false),
        ];
        for (req, ok) in cases {
            let r = resolve_for_write(&root, req);
            assert_eq!(r.is_ok(), ok, "{req}: {r:?}");
            if let Ok(p) = r {
                assert!(p.starts_with(root.canonicalize().unwrap()), "{req}: {p:?}");
            }
        }
    }

    #[test]
    fn read_resolution_is_confined_but_allows_dot_git() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(dir.path().join("x.gitignore"), "x").unwrap();
        // (requested, ok)
        for (req, ok) in [
            (".git/config", true),
            (".git", true),
            (".GIT/HEAD", true),
            ("gone/deleted.rs", true),
            (".gitignore", true),
            ("../x.gitignore", false),
            ("../.git/config", false),
            ("sub/../../x.gitignore", false),
            ("/etc/passwd", false),
            ("nope/../../x.gitignore", false),
        ] {
            let r = resolve_for_read(&root, req);
            assert_eq!(r.is_ok(), ok, "{req}: {r:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_keeps_mode_and_leaves_no_temp() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.sh");
        fs::write(&p, "old").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        atomic_write(&p, b"new").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "new");
        assert_eq!(
            fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let fresh = dir.path().join("fresh");
        atomic_write(&fresh, b"x").unwrap();
        assert_eq!(
            fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            NEW_FILE_MODE
        );
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }
}
