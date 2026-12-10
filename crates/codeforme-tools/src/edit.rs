//! `edit` and `multi_edit`: exact string replacement in an existing text file.

use crate::env::ToolEnv;
use crate::fsutil::resolve_for_write;
use crate::textfile::{TextFile, line_of, read_text, snippet};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput, plural};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

const SNIPPET_CONTEXT: usize = 2;
const SNIPPET_MAX_LINES: usize = 14;
const MAX_REPORTED_LINES: usize = 8;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditSpec {
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditInput {
    path: String,
    #[serde(flatten)]
    edit: EditSpec,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MultiInput {
    path: String,
    edits: Vec<EditSpec>,
}

/// Outcome of one replacement step.
struct Applied {
    /// 1-based lines (in the text before this step) of each replaced occurrence.
    lines: Vec<usize>,
    /// First replaced line and the number of lines the replacement spans afterwards.
    first_line: usize,
    new_lines: usize,
}

fn apply_edit(file: &TextFile, body: &mut String, spec: &EditSpec) -> Result<Applied, String> {
    let old = file.normalize_input(&spec.old_string);
    let new = file.normalize_input(&spec.new_string);
    if old.is_empty() {
        return Err("old_string is empty; to create or replace a whole file use write".into());
    }
    if old == new {
        return Err("old_string and new_string are identical; nothing to change".into());
    }
    let positions: Vec<usize> = body.match_indices(&old).map(|(i, _)| i).collect();
    let lines: Vec<usize> = positions.iter().map(|&i| line_of(body, i)).collect();
    match positions.len() {
        0 => return Err(not_found_hint(body, &old)),
        1 => {}
        n if !spec.replace_all => {
            let shown: Vec<String> = lines
                .iter()
                .take(MAX_REPORTED_LINES)
                .map(|l| l.to_string())
                .collect();
            return Err(format!(
                "old_string occurs {n} times (lines {}{}); include more surrounding context to make it unique, or set replace_all",
                shown.join(", "),
                if n > MAX_REPORTED_LINES { ", ..." } else { "" }
            ));
        }
        _ => {}
    }
    let first_line = lines[0];
    *body = body.replace(&old, &new);
    Ok(Applied {
        lines,
        first_line,
        new_lines: new.matches('\n').count() + 1,
    })
}

fn not_found_hint(body: &str, old: &str) -> String {
    // The most common failure is whitespace drift; point at it when that is the cause.
    let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let wanted = squash(old);
    let drift = !wanted.is_empty() && squash(body).contains(&wanted);
    if drift {
        "old_string not found, but it matches when whitespace is ignored: check indentation, tabs vs spaces and line breaks".into()
    } else {
        "old_string not found; it must match the file exactly. Re-read the file and copy the text verbatim".into()
    }
}

fn describe_lines(a: &Applied) -> String {
    let shown: Vec<String> = a
        .lines
        .iter()
        .take(MAX_REPORTED_LINES)
        .map(|l| l.to_string())
        .collect();
    format!(
        "{}{}",
        shown.join(", "),
        if a.lines.len() > MAX_REPORTED_LINES {
            ", ..."
        } else {
            ""
        }
    )
}

/// The shared read-check-modify-write sequence, run under the path lock.
async fn mutate<F>(
    env: &Arc<ToolEnv>,
    ctx: &ToolContext,
    requested: &str,
    f: F,
) -> Result<ToolOutput, ToolError>
where
    F: FnOnce(&TextFile, &mut String, &str) -> Result<String, String> + Send + 'static,
{
    let path: PathBuf = resolve_for_write(&ctx.workspace_root, requested)?;
    let shown = requested.to_string();
    let _guard = env.lock(std::slice::from_ref(&path)).await;
    let env = env.clone();
    tokio::task::spawn_blocking(move || {
        let file = read_text(&path, &shown)?;
        env.check_fresh(&path, &shown)?;
        let mut body = file.body.clone();
        let summary = f(&file, &mut body, &shown).map_err(ToolError::Failed)?;
        let updated = TextFile { body, ..file };
        env.commit(&path, &updated.encode(), &shown)?;
        Ok(ToolOutput::text(summary))
    })
    .await
    .map_err(|e| ToolError::Failed(format!("edit task failed: {e}")))?
}

pub struct Edit {
    env: Arc<ToolEnv>,
}

impl Edit {
    pub fn new(env: Arc<ToolEnv>) -> Edit {
        Edit { env }
    }
}

#[async_trait]
impl Tool for Edit {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Replace an exact string in an existing file. Read the file first. old_string must match the file \
         exactly (including indentation) and be unique unless replace_all is set; include surrounding lines \
         to make it unique. Line endings and BOM are preserved. Prefer this over write for existing files."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File to edit, relative to the workspace root."},
                "old_string": {"type": "string", "description": "Exact text to replace (must be non-empty)."},
                "new_string": {"type": "string", "description": "Replacement text."},
                "replace_all": {"type": "boolean", "description": "Replace every occurrence instead of requiring a unique one."}
            },
            "required": ["path", "old_string", "new_string"],
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let EditInput { path, edit } = ToolError::parse_input(input)?;
        mutate(&self.env, ctx, &path, move |file, body, shown| {
            let a = apply_edit(file, body, &edit)?;
            let n = a.lines.len();
            let from = a.first_line.saturating_sub(SNIPPET_CONTEXT).max(1);
            let to = (a.first_line + a.new_lines - 1 + SNIPPET_CONTEXT)
                .min(from + SNIPPET_MAX_LINES - 1);
            Ok(format!(
                "Edited {shown}: {n} replacement{} (line{} {}).\n{}",
                plural(n),
                plural(n),
                describe_lines(&a),
                snippet(body, from, to)
            ))
        })
        .await
    }

    fn output_trust(&self) -> codeforme_core::OutputTrust {
        codeforme_core::OutputTrust::Trusted
    }
}

pub struct MultiEdit {
    env: Arc<ToolEnv>,
}

impl MultiEdit {
    pub fn new(env: Arc<ToolEnv>) -> MultiEdit {
        MultiEdit { env }
    }
}

#[async_trait]
impl Tool for MultiEdit {
    fn name(&self) -> &str {
        "multi_edit"
    }

    fn description(&self) -> &str {
        "Apply several exact string replacements to ONE existing file, in order, atomically: if any edit \
         fails the file is left untouched. Each edit sees the result of the previous ones. Same matching \
         rules as edit. Read the file first."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File to edit, relative to the workspace root."},
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_string": {"type": "string", "description": "Exact text to replace (must be non-empty)."},
                            "new_string": {"type": "string", "description": "Replacement text."},
                            "replace_all": {"type": "boolean", "description": "Replace every occurrence."}
                        },
                        "required": ["old_string", "new_string"],
                        "additionalProperties": false
                    },
                    "description": "Edits applied in order."
                }
            },
            "required": ["path", "edits"],
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let MultiInput { path, edits } = ToolError::parse_input(input)?;
        if edits.is_empty() {
            return Err(ToolError::InvalidInput("edits is empty".into()));
        }
        mutate(&self.env, ctx, &path, move |file, body, shown| {
            let mut report = Vec::new();
            for (i, spec) in edits.iter().enumerate() {
                let a = apply_edit(file, body, spec)
                    .map_err(|e| format!("edit {} of {}: {e}. No changes were written.", i + 1, edits.len()))?;
                report.push(format!(
                    "  edit {}: {} replacement{} (line{} {})",
                    i + 1,
                    a.lines.len(),
                    plural(a.lines.len()),
                    plural(a.lines.len()),
                    describe_lines(&a)
                ));
            }
            Ok(format!(
                "Applied {} edits to {shown} (line numbers refer to the file as it was before each edit):\n{}\n",
                edits.len(),
                report.join("\n")
            ))
        })
        .await
    }

    fn output_trust(&self) -> codeforme_core::OutputTrust {
        codeforme_core::OutputTrust::Trusted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::FileStamp;
    use crate::testutil::Fixture;

    /// Fixture plus an env in which every fixture file has been "read".
    fn setup(files: &[(&str, &[u8])]) -> (Fixture, Arc<ToolEnv>) {
        let f = Fixture::new(&[]);
        for (p, c) in files {
            f.write(p, c);
        }
        let env = ToolEnv::detached();
        for (p, _) in files {
            let abs = f.root().join(p).canonicalize().unwrap();
            env.record_read(&abs, FileStamp::of(&abs).unwrap());
        }
        (f, env)
    }

    #[tokio::test]
    async fn edit_table() {
        // (file content, input, expected result: Ok(new content) / Err(substring))
        type Case = (&'static [u8], Value, Result<&'static [u8], &'static str>);
        let cases: Vec<Case> = vec![
            (
                b"a\nfoo\nb\n",
                json!({"old_string": "foo", "new_string": "bar"}),
                Ok(b"a\nbar\nb\n"),
            ),
            (
                b"foo foo\n",
                json!({"old_string": "foo", "new_string": "bar"}),
                Err("occurs 2 times (lines 1, 1)"),
            ),
            (
                b"foo\nx\nfoo\n",
                json!({"old_string": "foo", "new_string": "bar"}),
                Err("lines 1, 3"),
            ),
            (
                b"foo\nx\nfoo\n",
                json!({"old_string": "foo", "new_string": "bar", "replace_all": true}),
                Ok(b"bar\nx\nbar\n"),
            ),
            (
                b"foo\n",
                json!({"old_string": "nope", "new_string": "bar"}),
                Err("not found"),
            ),
            (
                b"  indented\n",
                json!({"old_string": "indented", "new_string": "x"}),
                Ok(b"  x\n"),
            ),
            (
                b"if x {\n    y();\n}\n",
                json!({"old_string": "if x {\n  y();\n}", "new_string": "z"}),
                Err("whitespace"),
            ),
            (
                b"x\n",
                json!({"old_string": "", "new_string": "y"}),
                Err("empty"),
            ),
            (
                b"x\n",
                json!({"old_string": "x", "new_string": "x"}),
                Err("identical"),
            ),
            // line endings and BOM
            (
                b"a\r\nfoo\r\nb\r\n",
                json!({"old_string": "a\nfoo", "new_string": "a\nbar\nbaz"}),
                Ok(b"a\r\nbar\r\nbaz\r\nb\r\n"),
            ),
            (
                b"a\r\nfoo\r\nb\r\n",
                json!({"old_string": "a\r\nfoo", "new_string": "q"}),
                Ok(b"q\r\nb\r\n"),
            ),
            (
                b"\xef\xbb\xbfhello\nworld\n",
                json!({"old_string": "world", "new_string": "there"}),
                Ok(b"\xef\xbb\xbfhello\nthere\n"),
            ),
            (
                b"\xef\xbb\xbfhello\r\nworld\r\n",
                json!({"old_string": "hello", "new_string": "bye"}),
                Ok(b"\xef\xbb\xbfbye\r\nworld\r\n"),
            ),
            (
                b"mixed\r\nline\nend\n",
                json!({"old_string": "line", "new_string": "LINE"}),
                Ok(b"mixed\r\nLINE\nend\n"),
            ),
            (
                b"\xff\xfe",
                json!({"old_string": "a", "new_string": "b"}),
                Err("not valid UTF-8"),
            ),
        ];
        for (content, mut input, want) in cases {
            let (f, env) = setup(&[("f.txt", content)]);
            input["path"] = json!("f.txt");
            let got = f.run(&Edit::new(env), input.clone()).await;
            match want {
                Ok(new) => {
                    let out = got.unwrap_or_else(|e| panic!("{input}: {e}"));
                    assert!(out.starts_with("Edited f.txt"), "{out}");
                    assert_eq!(
                        std::fs::read(f.root().join("f.txt")).unwrap(),
                        new,
                        "{input}"
                    );
                }
                Err(sub) => {
                    let e = got.unwrap_err().to_string();
                    assert!(e.contains(sub), "{input}: {e}");
                    assert_eq!(std::fs::read(f.root().join("f.txt")).unwrap(), content);
                }
            }
        }
    }

    #[tokio::test]
    async fn edit_reports_count_and_snippet() {
        let (f, env) = setup(&[("f.txt", b"1\n2\nfoo\n4\n5\nfoo\n")]);
        let out = f
            .run(
                &Edit::new(env),
                json!({"path": "f.txt", "old_string": "foo", "new_string": "bar", "replace_all": true}),
            )
            .await
            .unwrap();
        assert!(out.contains("2 replacements (lines 3, 6)"), "{out}");
        assert!(out.contains("     3\tbar"), "{out}");
        assert!(out.contains("     1\t1"), "{out}");
    }

    #[tokio::test]
    async fn multi_edit_applies_in_order_and_is_atomic() {
        let (f, env) = setup(&[("f.txt", b"one\ntwo\nthree\n")]);
        let tool = MultiEdit::new(env);
        // later edits see earlier results
        let out = f
            .run(
                &tool,
                json!({"path": "f.txt", "edits": [
                    {"old_string": "one", "new_string": "uno"},
                    {"old_string": "uno\ntwo", "new_string": "dos"},
                ]}),
            )
            .await
            .unwrap();
        assert!(out.starts_with("Applied 2 edits to f.txt"), "{out}");
        assert_eq!(f.read("f.txt"), "dos\nthree\n");
        // a failing edit in the middle leaves the file untouched
        for bad in [
            json!({"old_string": "missing", "new_string": "x"}),
            json!({"old_string": "dos", "new_string": "dos"}),
            json!({"old_string": "", "new_string": "x"}),
        ] {
            let err = f
                .run(
                    &tool,
                    json!({"path": "f.txt", "edits": [
                        {"old_string": "three", "new_string": "3"},
                        bad,
                    ]}),
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("edit 2 of 2") && err.contains("No changes were written"),
                "{err}"
            );
            assert_eq!(f.read("f.txt"), "dos\nthree\n", "{bad}");
        }
        let err = f
            .run(&tool, json!({"path": "f.txt", "edits": []}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn refuses_unread_stale_and_special_paths() {
        let (f, env) = setup(&[("f.txt", b"hello\n")]);
        let tool = Edit::new(env.clone());
        let input = json!({"path": "f.txt", "old_string": "hello", "new_string": "bye"});
        // changed behind our back
        f.write("f.txt", b"hello!\n");
        let err = f.run(&tool, input.clone()).await.unwrap_err().to_string();
        assert!(
            err.contains("changed on disk") && err.contains("read_file"),
            "{err}"
        );
        assert_eq!(f.read("f.txt"), "hello!\n");
        // a file never read
        f.write("g.txt", b"hello\n");
        let err = f
            .run(
                &tool,
                json!({"path": "g.txt", "old_string": "hello", "new_string": "x"}),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("has not been read"), "{err}");
        for (path, want) in [
            ("missing.txt", "does not exist"),
            ("../evil.txt", "outside the workspace"),
            (".git/config", "inside .git"),
        ] {
            let err = f
                .run(
                    &tool,
                    json!({"path": path, "old_string": "a", "new_string": "b"}),
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(want), "{path}: {err}");
        }
    }

    #[tokio::test]
    async fn successive_edits_do_not_need_a_reread() {
        let (f, env) = setup(&[("f.txt", b"a b c\n")]);
        let tool = Edit::new(env);
        for (old, new) in [("a", "1"), ("b", "2"), ("c", "3")] {
            f.run(
                &tool,
                json!({"path": "f.txt", "old_string": old, "new_string": new}),
            )
            .await
            .unwrap();
        }
        assert_eq!(f.read("f.txt"), "1 2 3\n");
    }

    #[tokio::test]
    async fn concurrent_edits_to_one_file_both_apply() {
        let (f, env) = setup(&[("f.txt", b"alpha\nbeta\ngamma\ndelta\n")]);
        let tool = Arc::new(Edit::new(env));
        let ctx = f.ctx();
        let mut tasks = Vec::new();
        for (old, new) in [
            ("alpha", "A"),
            ("beta", "B"),
            ("gamma", "G"),
            ("delta", "D"),
        ] {
            let (tool, ctx) = (tool.clone(), ctx.clone());
            tasks.push(tokio::spawn(async move {
                tool.call(
                    json!({"path": "f.txt", "old_string": old, "new_string": new}),
                    &ctx,
                )
                .await
            }));
        }
        for t in tasks {
            t.await.unwrap().unwrap();
        }
        assert_eq!(f.read("f.txt"), "A\nB\nG\nD\n");
    }
}
