//! What a tool call is about, extracted from its JSON input.

use serde_json::Value;
use std::path::{Component, Path, PathBuf};

const PREVIEW_MAX_LINES: usize = 30;
const PREVIEW_LINE_CHARS: usize = 160;

/// Broad category that selects a built-in default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolClass {
    ReadOnly,
    Write,
    Shell,
    /// Unknown tool: treated like a write.
    Other,
}

const READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "list_dir",
    "grep",
    "glob",
    "diff",
    "git_status",
    "git_diff",
    "git_log",
    "git_blame",
];
const WRITE_TOOLS: &[&str] = &["edit", "multi_edit", "write", "apply_patch"];
const SHELL_TOOL: &str = "bash";

pub fn classify(tool: &str) -> ToolClass {
    if READ_ONLY_TOOLS.contains(&tool) {
        ToolClass::ReadOnly
    } else if WRITE_TOOLS.contains(&tool) {
        ToolClass::Write
    } else if tool == SHELL_TOOL {
        ToolClass::Shell
    } else {
        ToolClass::Other
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub tool: String,
    pub class: ToolClass,
    /// Workspace-relative paths the call touches (lexically normalized; may start with
    /// `..` when the call escapes the workspace).
    pub paths: Vec<String>,
    /// The shell command, for bash.
    pub command: Option<String>,
    /// One line for the prompt.
    pub summary: String,
    /// Diff-like preview of what an edit would do.
    pub preview: Option<String>,
}

/// Lexically normalize `requested` relative to `root`: resolves `.` and `..` without
/// touching the file system, and strips the root from absolute paths inside it.
fn relativize(root: &Path, requested: &str) -> String {
    let joined = root.join(requested);
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    match out.strip_prefix(root) {
        Ok(rel) => rel.to_string_lossy().into_owned(),
        // outside the root: keep it visibly outside
        Err(_) => format!("../{}", out.to_string_lossy().trim_start_matches('/')),
    }
}

fn clip(s: &str) -> String {
    match s.char_indices().nth(PREVIEW_LINE_CHARS) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_string(),
    }
}

fn prefixed(prefix: char, text: &str, out: &mut Vec<String>) {
    for l in text.lines() {
        out.push(format!("{prefix} {}", clip(l)));
    }
}

fn finish_preview(mut lines: Vec<String>) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    if lines.len() > PREVIEW_MAX_LINES {
        let more = lines.len() - PREVIEW_MAX_LINES;
        lines.truncate(PREVIEW_MAX_LINES);
        lines.push(format!("... {more} more lines"));
    }
    Some(lines.join("\n"))
}

/// Paths named in a unified diff's headers.
fn patch_paths(patch: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in patch.lines() {
        let rest = line
            .strip_prefix("+++ ")
            .or_else(|| line.strip_prefix("--- "))
            .or_else(|| line.strip_prefix("rename from "))
            .or_else(|| line.strip_prefix("rename to "));
        let Some(rest) = rest else { continue };
        // drop a trailing timestamp ("path\t2024-...")
        let rest = rest.split('\t').next().unwrap_or(rest).trim();
        if rest == "/dev/null" || rest.is_empty() {
            continue;
        }
        let rest = if line.starts_with("rename") {
            rest
        } else {
            rest.strip_prefix("a/")
                .or_else(|| rest.strip_prefix("b/"))
                .unwrap_or(rest)
        };
        if !paths.iter().any(|p| p == rest) {
            paths.push(rest.to_string());
        }
    }
    paths
}

/// Build the [`Request`] for a call. Never fails: malformed input yields a request with
/// what could be extracted (the tool itself will reject the input afterwards).
pub fn describe(tool: &str, input: &Value, root: &Path) -> Request {
    let str_field = |k: &str| input.get(k).and_then(Value::as_str);
    let mut raw_paths: Vec<String> = Vec::new();
    for key in ["path", "other_path"] {
        if let Some(p) = str_field(key) {
            raw_paths.push(p.to_string());
        }
    }
    let mut preview_lines = Vec::new();
    let mut command = None;
    let summary = match tool {
        "edit" => {
            prefixed(
                '-',
                str_field("old_string").unwrap_or(""),
                &mut preview_lines,
            );
            prefixed(
                '+',
                str_field("new_string").unwrap_or(""),
                &mut preview_lines,
            );
            format!("edit {}", str_field("path").unwrap_or("?"))
        }
        "multi_edit" => {
            let edits = input.get("edits").and_then(Value::as_array);
            for e in edits.into_iter().flatten() {
                prefixed(
                    '-',
                    e.get("old_string").and_then(Value::as_str).unwrap_or(""),
                    &mut preview_lines,
                );
                prefixed(
                    '+',
                    e.get("new_string").and_then(Value::as_str).unwrap_or(""),
                    &mut preview_lines,
                );
                preview_lines.push("  ...".into());
            }
            format!(
                "multi_edit {} ({} edits)",
                str_field("path").unwrap_or("?"),
                edits.map_or(0, Vec::len)
            )
        }
        "write" => {
            let content = str_field("content").unwrap_or("");
            prefixed('+', content, &mut preview_lines);
            format!(
                "write {} ({} bytes)",
                str_field("path").unwrap_or("?"),
                content.len()
            )
        }
        "apply_patch" => {
            let patch = str_field("patch").unwrap_or("");
            raw_paths = patch_paths(patch);
            preview_lines.extend(patch.lines().map(clip));
            format!("apply_patch to {}", raw_paths.join(", "))
        }
        "bash" => {
            command = str_field("command").map(str::to_string);
            format!("bash: {}", command.as_deref().unwrap_or("?"))
        }
        _ => match str_field("path") {
            Some(p) => format!("{tool} {p}"),
            None => tool.to_string(),
        },
    };
    Request {
        tool: tool.to_string(),
        class: classify(tool),
        paths: raw_paths.iter().map(|p| relativize(root, p)).collect(),
        command,
        summary,
        preview: finish_preview(preview_lines),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn describe_table() {
        let root = Path::new("/ws");
        // (tool, input, paths, command, summary prefix)
        let cases = [
            (
                "read_file",
                json!({"path": "src/a.rs"}),
                vec!["src/a.rs"],
                None,
                "read_file src/a.rs",
            ),
            (
                "edit",
                json!({"path": "./src/../a.rs", "old_string": "a", "new_string": "b"}),
                vec!["a.rs"],
                None,
                "edit ./src/../a.rs",
            ),
            (
                "write",
                json!({"path": "/ws/x/y.txt", "content": "hi"}),
                vec!["x/y.txt"],
                None,
                "write /ws/x/y.txt (2 bytes)",
            ),
            (
                "write",
                json!({"path": "../evil", "content": ""}),
                vec!["../evil"],
                None,
                "write ../evil",
            ),
            (
                "write",
                json!({"path": "/etc/passwd", "content": ""}),
                vec!["../etc/passwd"],
                None,
                "write /etc/passwd",
            ),
            (
                "bash",
                json!({"command": "cargo test"}),
                vec![],
                Some("cargo test"),
                "bash: cargo test",
            ),
            ("git_status", json!({}), vec![], None, "git_status"),
            (
                "apply_patch",
                json!({"patch": "diff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-a\n+b\n--- /dev/null\n+++ b/new/y.rs\n@@ -0,0 +1 @@\n+z\n"}),
                vec!["x.rs", "new/y.rs"],
                None,
                "apply_patch to x.rs, new/y.rs",
            ),
        ];
        for (tool, input, paths, command, summary) in cases {
            let r = describe(tool, &input, root);
            assert_eq!(r.paths, paths, "{tool} {input}");
            assert_eq!(r.command.as_deref(), command, "{tool}");
            assert!(r.summary.starts_with(summary), "{}: {}", tool, r.summary);
        }
        let r = describe(
            "edit",
            &json!({"path": "a", "old_string": "x\ny", "new_string": "z"}),
            root,
        );
        assert_eq!(r.preview.as_deref(), Some("- x\n- y\n+ z"));
        let big = "l\n".repeat(100);
        let r = describe("write", &json!({"path": "a", "content": big}), root);
        assert!(r.preview.unwrap().ends_with("... 70 more lines"));
    }

    #[test]
    fn classes() {
        for (t, c) in [
            ("grep", ToolClass::ReadOnly),
            ("git_blame", ToolClass::ReadOnly),
            ("edit", ToolClass::Write),
            ("apply_patch", ToolClass::Write),
            ("bash", ToolClass::Shell),
            ("web_fetch", ToolClass::Other),
        ] {
            assert_eq!(classify(t), c, "{t}");
        }
    }
}
