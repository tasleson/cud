//! Helpers shared by the tool tests.

use codeforme_core::{Tool, ToolContext, ToolError};
use serde_json::Value;

/// A temp dir whose `ws` subdirectory is the workspace, filled with `files`.
pub struct Fixture {
    pub dir: tempfile::TempDir,
}

impl Fixture {
    pub fn new(files: &[(&str, &str)]) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        let f = Fixture { dir };
        for (p, c) in files {
            f.write(p, c.as_bytes());
        }
        f
    }

    pub fn root(&self) -> std::path::PathBuf {
        self.dir.path().join("ws")
    }

    pub fn ctx(&self) -> ToolContext {
        ToolContext::new(self.root())
    }

    pub fn write(&self, rel: &str, bytes: &[u8]) {
        let p = self.root().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    pub fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root().join(rel)).unwrap()
    }

    pub fn exists(&self, rel: &str) -> bool {
        self.root().join(rel).exists()
    }

    pub async fn run(&self, tool: &dyn Tool, input: Value) -> Result<String, ToolError> {
        tool.call(input, &self.ctx()).await.map(|o| o.content)
    }
}
