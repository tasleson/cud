//! Workspace confinement for file tools.

use codeforme_core::ToolError;
use std::path::{Path, PathBuf};

/// Resolve `requested` (absolute, or relative to the workspace root) to a canonical
/// path that is guaranteed to be inside the workspace root.
///
/// Canonicalization resolves `..` and symlinks first, so neither can be used to escape.
///
/// Known limitation (check-then-use): the file is opened after this check, so a process
/// that can modify the workspace concurrently could swap a path for a symlink in the
/// gap. The workspace is assumed not to be adversarially racing the agent.
pub fn resolve_in_workspace(root: &Path, requested: &str) -> Result<PathBuf, ToolError> {
    let root = root.canonicalize().map_err(|e| {
        ToolError::Failed(format!(
            "workspace root {} is unavailable: {e}",
            root.display()
        ))
    })?;
    let candidate = root.join(requested); // an absolute `requested` replaces the root
    let resolved = candidate.canonicalize().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            ToolError::Failed(format!("no such file or directory: {requested}"))
        }
        _ => ToolError::Failed(format!("cannot access {requested}: {e}")),
    })?;
    if resolved.starts_with(&root) {
        Ok(resolved)
    } else {
        Err(ToolError::Denied(format!(
            "path `{requested}` is outside the workspace root"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn confinement_table() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/a.txt"), "a").unwrap();
        fs::write(dir.path().join("secret.txt"), "s").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("secret.txt"), root.join("link")).unwrap();
        let abs_outside = dir.path().join("secret.txt").display().to_string();
        let abs_inside = root.join("sub/a.txt").display().to_string();

        // (requested, allowed)
        let mut cases = vec![
            ("sub/a.txt".to_string(), true),
            ("./sub/../sub/a.txt".to_string(), true),
            (abs_inside, true),
            ("sub".to_string(), true),
            ("../secret.txt".to_string(), false),
            ("sub/../../secret.txt".to_string(), false),
            (abs_outside, false),
            ("/etc/passwd".to_string(), false),
        ];
        #[cfg(unix)]
        cases.push(("link".to_string(), false));
        for (req, allowed) in cases {
            let r = resolve_in_workspace(&root, &req);
            assert_eq!(r.is_ok(), allowed, "{req}: {r:?}");
            if !allowed {
                assert!(matches!(r, Err(ToolError::Denied(_))), "{req}: {r:?}");
            }
        }
        assert!(matches!(
            resolve_in_workspace(&root, "missing"),
            Err(ToolError::Failed(_))
        ));
    }
}
