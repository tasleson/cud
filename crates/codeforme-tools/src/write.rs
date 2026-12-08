//! `write`: create or overwrite a whole file.

use crate::env::ToolEnv;
use crate::fsutil::resolve_for_write;
use crate::textfile::MAX_EDIT_BYTES;
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    content: String,
}

pub struct Write {
    env: Arc<ToolEnv>,
}

impl Write {
    pub fn new(env: Arc<ToolEnv>) -> Write {
        Write { env }
    }
}

#[async_trait]
impl Tool for Write {
    fn name(&self) -> &str {
        "write"
    }

    fn description(&self) -> &str {
        "Create a file, or overwrite an existing one with the given content. Parent directories are created. \
         Overwriting requires having read the file first and replaces it completely; for changes to an existing \
         file prefer edit. Returns a summary, not the content."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File to write, relative to the workspace root."},
                "content": {"type": "string", "description": "Complete new file content."}
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let Input {
            path: requested,
            content,
        } = ToolError::parse_input(input)?;
        if content.len() as u64 > MAX_EDIT_BYTES {
            return Err(ToolError::InvalidInput(format!(
                "content is larger than {MAX_EDIT_BYTES} bytes"
            )));
        }
        let path = resolve_for_write(&ctx.workspace_root, &requested)?;
        let _guard = self.env.lock(std::slice::from_ref(&path)).await;
        let env = self.env.clone();
        tokio::task::spawn_blocking(move || {
            let existing = match std::fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() => {
                    return Err(ToolError::Failed(format!("{requested} is a directory")));
                }
                Ok(_) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(ToolError::Failed(format!("cannot access {requested}: {e}"))),
            };
            if existing {
                env.check_fresh(&path, &requested)?;
            } else if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    ToolError::Failed(format!("cannot create directories for {requested}: {e}"))
                })?;
            }
            env.commit(&path, content.as_bytes(), &requested)?;
            let lines = content.lines().count();
            Ok(ToolOutput::text(format!(
                "{} {requested}: {lines} line{}, {} bytes.\n",
                if existing { "Overwrote" } else { "Created" },
                if lines == 1 { "" } else { "s" },
                content.len()
            )))
        })
        .await
        .map_err(|e| ToolError::Failed(format!("write task failed: {e}")))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::FileStamp;
    use crate::testutil::Fixture;

    #[tokio::test]
    async fn create_overwrite_and_refusals() {
        let f = Fixture::new(&[("old.txt", "old\n")]);
        let env = ToolEnv::detached();
        let tool = Write::new(env.clone());

        // new file with new parent dirs needs no prior read
        let out = f
            .run(&tool, json!({"path": "a/b/c.txt", "content": "x\ny\n"}))
            .await
            .unwrap();
        assert_eq!(out, "Created a/b/c.txt: 2 lines, 4 bytes.\n");
        assert_eq!(f.read("a/b/c.txt"), "x\ny\n");

        // overwriting an unread file is refused
        let err = f
            .run(&tool, json!({"path": "old.txt", "content": "new"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("has not been read"), "{err}");
        assert_eq!(f.read("old.txt"), "old\n");

        // after a read it works; then a stale file is refused again
        let abs = f.root().join("old.txt").canonicalize().unwrap();
        env.record_read(&abs, FileStamp::of(&abs).unwrap());
        let out = f
            .run(&tool, json!({"path": "old.txt", "content": "new\n"}))
            .await
            .unwrap();
        assert!(out.starts_with("Overwrote old.txt"), "{out}");
        assert!(!out.contains("new\n\n"));
        f.write("old.txt", b"changed elsewhere\n");
        let err = f
            .run(&tool, json!({"path": "old.txt", "content": "z"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("changed on disk"), "{err}");

        for (path, want) in [
            ("../x.txt", "outside the workspace"),
            (".git/HEAD", "inside .git"),
            ("a", "is a directory"),
        ] {
            let err = f
                .run(&tool, json!({"path": path, "content": "z"}))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(want), "{path}: {err}");
        }
    }
}
