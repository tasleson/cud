//! `list_dir`: entries of a directory inside the workspace.

use crate::path::resolve_in_workspace;
use crate::walk::Visibility;
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BinaryHeap;
use std::ffi::OsString;

pub const MAX_ENTRIES: usize = 1000;
/// Upper bound on directory entries read at all.
pub const MAX_SCAN: usize = 100_000;

#[derive(Debug, Deserialize)]
struct Input {
    #[serde(default)]
    path: Option<String>,
}

pub struct ListDir;

#[async_trait]
impl Tool for ListDir {
    fn name(&self) -> &str {
        "list_dir"
    }

    fn description(&self) -> &str {
        "List the entries of a directory inside the workspace, sorted by name. Directories end with '/'."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Directory path, relative to the workspace root (default: the root)."}
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        let requested = input.path.unwrap_or_else(|| ".".into());
        let dir = resolve_in_workspace(&ctx.workspace_root, &requested)?;
        let root = ctx
            .workspace_root
            .canonicalize()
            .map_err(|e| ToolError::Failed(format!("workspace root unavailable: {e}")))?;
        let vis = Visibility::new(&root, ctx);
        vis.check_request(&requested, &dir)?;
        tokio::task::spawn_blocking(move || list(&dir, &requested, &vis))
            .await
            .map_err(|e| ToolError::Failed(format!("list task failed: {e}")))?
    }
}

fn list(dir: &std::path::Path, shown: &str, vis: &Visibility) -> Result<ToolOutput, ToolError> {
    list_with_limits(dir, shown, vis, MAX_ENTRIES, MAX_SCAN)
}

/// Memory and work are bounded regardless of directory size: at most `max_scan`
/// entries are read, only the `max_entries` smallest names are kept (a max-heap of
/// that size), and only those survivors are `stat`ed.
fn list_with_limits(
    dir: &std::path::Path,
    shown: &str,
    vis: &Visibility,
    max_entries: usize,
    max_scan: usize,
) -> Result<ToolOutput, ToolError> {
    let io = |e: std::io::Error| ToolError::Failed(format!("cannot list {shown}: {e}"));
    if !dir.is_dir() {
        return Err(ToolError::Failed(format!(
            "{shown} is not a directory; use read_file"
        )));
    }
    let mut heap: BinaryHeap<OsString> = BinaryHeap::with_capacity(max_entries + 1);
    let mut scanned = 0usize;
    let mut visible = 0usize;
    let mut scan_capped = false;
    for entry in std::fs::read_dir(dir).map_err(io)? {
        if scanned >= max_scan {
            scan_capped = true;
            break;
        }
        scanned += 1;
        let entry = entry.map_err(io)?;
        let path = entry.path();
        // A link is judged by where it leads as well as by its own name.
        let is_link = entry.file_type().is_ok_and(|t| t.is_symlink());
        if vis.hide(&path) || (is_link && path.canonicalize().is_ok_and(|target| vis.hide(&target)))
        {
            continue;
        }
        visible += 1;
        heap.push(entry.file_name());
        if heap.len() > max_entries {
            heap.pop(); // drops the largest name
        }
    }
    let names = heap.into_sorted_vec();
    let mut lines: Vec<String> = names
        .iter()
        .map(|n| {
            let mut name = n.to_string_lossy().into_owned();
            // `metadata` follows symlinks, so a link to a directory shows as one.
            if dir.join(n).metadata().map(|m| m.is_dir()).unwrap_or(false) {
                name.push('/');
            }
            name
        })
        .collect();
    if lines.is_empty() {
        lines.push("[empty directory]".into());
    }
    let mut out = lines.join("\n");
    if scan_capped {
        out.push_str(&format!(
            "\n[truncated: scanned the first {scanned} entries only (scan limit); showing the {} alphabetically first of those]",
            names.len()
        ));
    } else if visible > max_entries {
        out.push_str(&format!(
            "\n[truncated: showing {max_entries} of {visible} entries]"
        ));
    }
    out.push('\n');
    out.push_str(&vis.note());
    Ok(ToolOutput::text(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn lists_sorted_with_dir_markers_and_confines() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(ws.join("b_dir")).unwrap();
        fs::write(ws.join("a.txt"), "").unwrap();
        fs::create_dir(ws.join("empty")).unwrap();
        let ctx = ToolContext::new(ws);

        let out = ListDir.call(json!({}), &ctx).await.unwrap().content;
        assert_eq!(out, "a.txt\nb_dir/\nempty/\n");
        let out = ListDir
            .call(json!({"path": "empty"}), &ctx)
            .await
            .unwrap()
            .content;
        assert!(out.contains("empty directory"));
        assert!(matches!(
            ListDir.call(json!({"path": ".."}), &ctx).await,
            Err(ToolError::Denied(_))
        ));
        assert!(ListDir.call(json!({"path": "a.txt"}), &ctx).await.is_err());
        assert!(ListDir.call(json!({"path": 3}), &ctx).await.is_err());
    }

    #[test]
    fn large_directories_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..50 {
            fs::write(dir.path().join(format!("f{i:03}")), "").unwrap();
        }
        let vis = Visibility::new(dir.path(), &ToolContext::new(dir.path()));
        let out = list_with_limits(dir.path(), ".", &vis, 5, 1000)
            .unwrap()
            .content;
        let lines: Vec<_> = out.lines().collect();
        assert_eq!(&lines[..5], ["f000", "f001", "f002", "f003", "f004"]);
        assert!(lines[5].contains("showing 5 of 50"), "{out}");
        let out = list_with_limits(dir.path(), ".", &vis, 5, 20)
            .unwrap()
            .content;
        assert!(
            out.contains("scan limit") && out.contains("first 20 entries"),
            "{out}"
        );
        assert_eq!(out.lines().count(), 6);
    }

    #[tokio::test]
    async fn deny_rules_hide_entries_and_links_to_them() {
        let mut f =
            crate::testutil::Fixture::new(&[("a.txt", ""), ("secrets/k", ""), ("src/b.rs", "")]);
        f.symlink("secrets", "src/x");
        f.symlink("secrets/k", "kk");
        f.deny(&["secrets/**"]);
        // (path, expected output; None = refused)
        let cases = [
            (
                None,
                Some("a.txt\nsrc/\n(2 paths hidden by permission rules)\n"),
            ),
            (
                Some("."),
                Some("a.txt\nsrc/\n(2 paths hidden by permission rules)\n"),
            ),
            (
                Some("src"),
                Some("b.rs\n(1 path hidden by permission rules)\n"),
            ),
            (Some("secrets"), None),
            (Some("src/x"), None),
        ];
        for (path, want) in cases {
            let input = path.map_or(json!({}), |p| json!({"path": p}));
            match (f.run(&ListDir, input).await, want) {
                (Ok(got), Some(want)) => assert_eq!(got, want, "{path:?}"),
                (Err(ToolError::Denied(m)), None) => {
                    assert!(m.contains("permissions rule"), "{path:?}: {m}")
                }
                (got, want) => panic!("{path:?}: {got:?} vs {want:?}"),
            }
        }
    }
}
