//! `diff`: unified diff between two files, or between a file and proposed text.

use crate::limits::cap_output;
use crate::path::resolve_in_workspace;
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use similar::TextDiff;
use std::path::Path;

const CONTEXT_LINES: usize = 3;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    other_path: Option<String>,
    text: Option<String>,
}

pub struct Diff;

fn read_utf8(path: &Path, shown: &str) -> Result<String, ToolError> {
    let bytes =
        std::fs::read(path).map_err(|e| ToolError::Failed(format!("cannot read {shown}: {e}")))?;
    String::from_utf8(bytes)
        .map_err(|_| ToolError::Failed(format!("{shown} is not valid UTF-8 text")))
}

/// Unified diff of two texts with `a/`/`b/` style headers; `None` when identical.
pub(crate) fn unified(old: &str, new: &str, old_name: &str, new_name: &str) -> Option<String> {
    if old == new {
        return None;
    }
    Some(
        TextDiff::from_lines(old, new)
            .unified_diff()
            .context_radius(CONTEXT_LINES)
            .header(old_name, new_name)
            .to_string(),
    )
}

#[async_trait]
impl Tool for Diff {
    fn name(&self) -> &str {
        "diff"
    }

    fn description(&self) -> &str {
        "Show a unified diff between a file and another file, or between a file and given text \
         (useful to preview a change). Exactly one of other_path and text is required."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The file to compare (the `old` side)."},
                "other_path": {"type": "string", "description": "A second file to compare against."},
                "text": {"type": "string", "description": "Text to compare against the file's content."}
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        if input.other_path.is_some() == input.text.is_some() {
            return Err(ToolError::InvalidInput(
                "give exactly one of other_path and text".into(),
            ));
        }
        let root = ctx.workspace_root.clone();
        tokio::task::spawn_blocking(move || {
            let a = resolve_in_workspace(&root, &input.path)?;
            let old = read_utf8(&a, &input.path)?;
            let (new, new_name) = match (&input.other_path, input.text) {
                (Some(other), None) => {
                    let b = resolve_in_workspace(&root, other)?;
                    (read_utf8(&b, other)?, format!("b/{other}"))
                }
                (None, Some(text)) => (text, format!("b/{} (proposed)", input.path)),
                _ => unreachable!("validated above"),
            };
            Ok(ToolOutput::text(
                match unified(&old, &new, &format!("a/{}", input.path), &new_name) {
                    None => "no differences\n".to_string(),
                    Some(d) => cap_output(d, "compare smaller files"),
                },
            ))
        })
        .await
        .map_err(|e| ToolError::Failed(format!("diff task failed: {e}")))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;

    #[tokio::test]
    async fn diff_table() {
        let f = Fixture::new(&[
            ("a.txt", "one\ntwo\nthree\n"),
            ("b.txt", "one\n2\nthree\n"),
            ("same.txt", "one\ntwo\nthree\n"),
        ]);
        let cases: Vec<(Value, &str)> = vec![
            (
                json!({"path": "a.txt", "other_path": "b.txt"}),
                "--- a/a.txt\n+++ b/b.txt\n@@ -1,3 +1,3 @@\n one\n-two\n+2\n three\n",
            ),
            (
                json!({"path": "a.txt", "text": "one\ntwo\nthree\nfour\n"}),
                "--- a/a.txt\n+++ b/a.txt (proposed)\n@@ -1,3 +1,4 @@\n one\n two\n three\n+four\n",
            ),
            (
                json!({"path": "a.txt", "other_path": "same.txt"}),
                "no differences\n",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(f.run(&Diff, input.clone()).await.unwrap(), want, "{input}");
        }
        for (input, want) in [
            (json!({"path": "a.txt"}), "exactly one"),
            (
                json!({"path": "a.txt", "text": "", "other_path": "b.txt"}),
                "exactly one",
            ),
            (json!({"path": "nope"}), "exactly one"),
            (json!({"path": "nope", "text": "x"}), "no such file"),
            (
                json!({"path": "a.txt", "other_path": "/etc/passwd"}),
                "outside",
            ),
        ] {
            let e = f.run(&Diff, input.clone()).await.unwrap_err().to_string();
            assert!(e.contains(want), "{input}: {e}");
        }
    }
}
