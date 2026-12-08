//! Helpers shared by the tool tests.

use codeforme_core::{PathFilter, Tool, ToolContext, ToolError};
use globset::{Glob, GlobMatcher};
use serde_json::Value;
use std::sync::Arc;

/// Hides every path matching one of the globs, as the permission layer's deny rules do.
#[derive(Debug)]
pub struct GlobFilter(Vec<GlobMatcher>);

impl PathFilter for GlobFilter {
    fn is_denied(&self, rel: &str) -> bool {
        self.0.iter().any(|m| m.is_match(rel))
    }
}

/// A temp dir whose `ws` subdirectory is the workspace, filled with `files`.
pub struct Fixture {
    pub dir: tempfile::TempDir,
    deny: Vec<String>,
}

impl Fixture {
    pub fn new(files: &[(&str, &str)]) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        let f = Fixture {
            dir,
            deny: Vec::new(),
        };
        for (p, c) in files {
            f.write(p, c.as_bytes());
        }
        f
    }

    pub fn root(&self) -> std::path::PathBuf {
        self.dir.path().join("ws")
    }

    pub fn ctx(&self) -> ToolContext {
        let matchers = self
            .deny
            .iter()
            .map(|p| Glob::new(p).unwrap().compile_matcher())
            .collect();
        ToolContext::new(self.root()).with_path_filter(Arc::new(GlobFilter(matchers)))
    }

    /// From now on the tools run with these deny globs, like `deny` rules for them.
    pub fn deny(&mut self, patterns: &[&str]) {
        self.deny = patterns.iter().map(|p| p.to_string()).collect();
    }

    pub fn symlink(&self, target: &str, link: &str) {
        let link = self.root().join(link);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(self.root().join(target), link).unwrap();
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
