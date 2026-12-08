//! `glob`: find files by name pattern.

use crate::path::resolve_in_workspace;
use crate::walk::{Visibility, WalkOpts, builder};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput};
use globset::GlobBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;
use std::time::SystemTime;

pub const DEFAULT_MAX_RESULTS: usize = 500;
pub const MAX_MAX_RESULTS: usize = 10_000;

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Sort {
    #[default]
    Path,
    Mtime,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    pattern: String,
    path: Option<String>,
    #[serde(default)]
    sort: Sort,
    max_results: Option<usize>,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    no_ignore: bool,
}

pub struct Glob;

#[async_trait]
impl Tool for Glob {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        "Find files by glob pattern, e.g. `**/*.rs` or `src/**/mod.rs`. A pattern without `/` matches \
         file names at any depth. Respects .gitignore. Returns workspace-relative paths, sorted by path \
         or newest first. Prefer this over running find in a shell."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Glob matched against paths relative to `path`."},
                "path": {"type": "string", "description": "Directory to search, relative to the workspace root (default: the root)."},
                "sort": {"type": "string", "enum": ["path", "mtime"], "description": "path (default) or mtime (most recently modified first)."},
                "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_MAX_RESULTS, "description": "Maximum files to return (default 500)."},
                "hidden": {"type": "boolean", "description": "Also match hidden files and directories."},
                "no_ignore": {"type": "boolean", "description": "Do not honour .gitignore and .ignore files."}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        let root = ctx
            .workspace_root
            .canonicalize()
            .map_err(|e| ToolError::Failed(format!("workspace root unavailable: {e}")))?;
        let requested = input.path.as_deref().unwrap_or(".");
        let base = resolve_in_workspace(&root, requested)?;
        let vis = Visibility::new(&root, ctx);
        vis.check_request(requested, &base)?;
        if !base.is_dir() {
            return Err(ToolError::Failed(format!(
                "{} is not a directory; use read_file or grep for files",
                input.path.as_deref().unwrap_or(".")
            )));
        }
        tokio::task::spawn_blocking(move || {
            find(&root, &base, &input, &vis).map(|out| out + &vis.note())
        })
        .await
        .map_err(|e| ToolError::Failed(format!("glob task failed: {e}")))?
        .map(ToolOutput::text)
    }
}

fn find(root: &Path, base: &Path, input: &Input, vis: &Visibility) -> Result<String, ToolError> {
    let pattern = if input.pattern.contains('/') {
        input.pattern.trim_start_matches("./").to_string()
    } else {
        format!("**/{}", input.pattern)
    };
    let matcher = GlobBuilder::new(&pattern)
        .literal_separator(true)
        .build()
        .map_err(|e| ToolError::InvalidInput(format!("invalid glob: {e}")))?
        .compile_matcher();
    let walker = builder(
        base,
        WalkOpts {
            hidden: input.hidden,
            no_ignore: input.no_ignore,
        },
        &[],
        vis,
    )
    .map_err(ToolError::InvalidInput)?
    .build();

    let mut found: Vec<(String, SystemTime)> = Vec::new();
    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let Ok(rel_to_base) = entry.path().strip_prefix(base) else {
            continue;
        };
        if !matcher.is_match(rel_to_base) {
            continue;
        }
        let shown = entry
            .path()
            .strip_prefix(root)
            .unwrap_or(entry.path())
            .display()
            .to_string();
        let mtime = if input.sort == Sort::Mtime {
            entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH)
        } else {
            SystemTime::UNIX_EPOCH
        };
        found.push((shown, mtime));
    }
    match input.sort {
        Sort::Path => found.sort_by(|a, b| a.0.cmp(&b.0)),
        Sort::Mtime => found.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0))),
    }
    if found.is_empty() {
        return Ok("no files matched\n".into());
    }
    let limit = input
        .max_results
        .unwrap_or(DEFAULT_MAX_RESULTS)
        .clamp(1, MAX_MAX_RESULTS);
    let total = found.len();
    let mut out: String = found
        .into_iter()
        .take(limit)
        .map(|(p, _)| p + "\n")
        .collect();
    if total > limit {
        out.push_str(&format!(
            "[truncated: showing {limit} of {total} files; use a more specific pattern or path]\n"
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;
    use std::time::Duration;

    fn fixture() -> Fixture {
        Fixture::new(&[
            ("a.rs", ""),
            ("src/b.rs", ""),
            ("src/deep/c.rs", ""),
            ("src/d.txt", ""),
            ("Cargo.toml", ""),
            (".gitignore", "target/\n"),
            ("target/x.rs", ""),
            (".hidden/h.rs", ""),
        ])
    }

    #[tokio::test]
    async fn pattern_table() {
        let f = fixture();
        let cases: Vec<(Value, &str)> = vec![
            (
                json!({"pattern": "*.rs"}),
                "a.rs\nsrc/b.rs\nsrc/deep/c.rs\n",
            ),
            (
                json!({"pattern": "**/*.rs"}),
                "a.rs\nsrc/b.rs\nsrc/deep/c.rs\n",
            ),
            (json!({"pattern": "src/*.rs"}), "src/b.rs\n"),
            (
                json!({"pattern": "src/**/*.rs"}),
                "src/b.rs\nsrc/deep/c.rs\n",
            ),
            (
                json!({"pattern": "*.rs", "path": "src"}),
                "src/b.rs\nsrc/deep/c.rs\n",
            ),
            (json!({"pattern": "Cargo.*"}), "Cargo.toml\n"),
            (
                json!({"pattern": "*.rs", "no_ignore": true}),
                "a.rs\nsrc/b.rs\nsrc/deep/c.rs\ntarget/x.rs\n",
            ),
            (
                json!({"pattern": "*.rs", "hidden": true}),
                ".hidden/h.rs\na.rs\nsrc/b.rs\nsrc/deep/c.rs\n",
            ),
            (json!({"pattern": "*.nope"}), "no files matched\n"),
        ];
        for (input, want) in cases {
            assert_eq!(f.run(&Glob, input.clone()).await.unwrap(), want, "{input}");
        }
    }

    #[tokio::test]
    async fn sort_by_mtime_and_truncation() {
        let f = fixture();
        let now = SystemTime::now();
        for (rel, age) in [("a.rs", 300), ("src/b.rs", 100), ("src/deep/c.rs", 200)] {
            let file = std::fs::File::options()
                .write(true)
                .open(f.root().join(rel))
                .unwrap();
            file.set_modified(now - Duration::from_secs(age)).unwrap();
        }
        let out = f
            .run(&Glob, json!({"pattern": "*.rs", "sort": "mtime"}))
            .await
            .unwrap();
        assert_eq!(out, "src/b.rs\nsrc/deep/c.rs\na.rs\n");
        let out = f
            .run(&Glob, json!({"pattern": "*.rs", "max_results": 2}))
            .await
            .unwrap();
        assert_eq!(
            out,
            "a.rs\nsrc/b.rs\n[truncated: showing 2 of 3 files; use a more specific pattern or path]\n"
        );
    }

    #[tokio::test]
    async fn errors() {
        let f = fixture();
        for (input, want) in [
            (json!({"pattern": "["}), "invalid glob"),
            (json!({"pattern": "*", "path": "a.rs"}), "not a directory"),
            (
                json!({"pattern": "*", "path": ".."}),
                "outside the workspace",
            ),
        ] {
            let err = f.run(&Glob, input.clone()).await.unwrap_err().to_string();
            assert!(err.contains(want), "{input}: {err}");
        }
    }

    #[tokio::test]
    async fn atomic_write_temp_files_are_never_listed() {
        let f = Fixture::new(&[
            ("real.rs", ""),
            (".codeforme-tmp-abc123", ""),
            ("src/.codeforme-tmp-xyz", ""),
            ("src/keep.rs", ""),
        ]);
        let out = f
            .run(
                &Glob,
                json!({"pattern": "**/*", "hidden": true, "no_ignore": true}),
            )
            .await
            .unwrap();
        assert_eq!(out, "real.rs\nsrc/keep.rs\n");
    }

    #[tokio::test]
    async fn deny_rules_hide_paths_from_the_walk() {
        let mut f = Fixture::new(&[
            ("src/a.rs", ""),
            ("secrets/k.rs", ""),
            ("secrets/deep/k2.rs", ""),
            ("keys/one.pem", ""),
            ("keys/two.pem", ""),
        ]);
        f.symlink("secrets", "src/x");
        f.deny(&["secrets/**", "**/*.pem"]);
        // (path, expected output; None = refused)
        let cases = [
            (
                None,
                Some("src/a.rs\n(3 paths hidden by permission rules)\n"),
            ),
            (Some("src"), Some("src/a.rs\n")),
            (Some("secrets"), None),
            (Some("secrets/deep"), None),
            (Some("src/x"), None),
        ];
        for (path, want) in cases {
            let mut input = json!({"pattern": "**/*.rs"});
            if let Some(p) = path {
                input["path"] = json!(p);
            }
            match (f.run(&Glob, input).await, want) {
                (Ok(got), Some(want)) => assert_eq!(got, want, "{path:?}"),
                (Err(ToolError::Denied(m)), None) => {
                    assert!(m.contains("permissions rule"), "{path:?}: {m}")
                }
                (got, want) => panic!("{path:?}: {got:?} vs {want:?}"),
            }
        }
    }
}
