//! `find_duplicates`: repeated blocks of lines within and across files, found by the
//! `duplihere` library. Files come from the shared gitignore-aware walker.

use crate::limits::cap_output;
use crate::walk::{
    Target, Visibility, WalkOpts, clamp_results, collect_files, is_scannable, shown,
};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput, plural};
use duplihere::{Config, DEFAULT_MIN_LINES, Duplicate, Report};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub const DEFAULT_MAX_RESULTS: usize = 20;
pub const MAX_MAX_RESULTS: usize = 200;
/// Lines of the first occurrence shown under each group.
const SNIPPET_LINES: usize = 6;
/// Longest snippet line shown, in characters.
const SNIPPET_LINE_CHARS: usize = 120;
/// Most files one scan takes; `duplihere` holds every line in memory.
const MAX_FILES: usize = 5000;
/// Most bytes of text one scan takes.
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// Locations listed per group before the rest is summarized.
const MAX_LOCATIONS: usize = 8;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: Option<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    min_lines: Option<usize>,
    max_results: Option<usize>,
    #[serde(default)]
    snippets: bool,
}

pub struct FindDuplicates;

#[async_trait]
impl Tool for FindDuplicates {
    fn name(&self) -> &str {
        "find_duplicates"
    }

    fn description(&self) -> &str {
        "Find duplicated blocks of lines within and across files (copy-paste detection), to support \
         DRY refactoring. Whitespace-only differences are ignored. Respects .gitignore and skips binary \
         files. Output lists each duplicate group with its line count and locations (path:start-end), \
         most duplicated lines first, plus summary counts. Runs in-process."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File or directory to scan, relative to the workspace root (default: the root)."},
                "include": {"type": "array", "items": {"type": "string"}, "description": "Only scan files matching these globs, e.g. [\"*.rs\"]. Gitignore-style, relative to `path`: a pattern with a `/` is anchored there, one without matches at any depth."},
                "exclude": {"type": "array", "items": {"type": "string"}, "description": "Skip files matching these globs, e.g. [\"tests/**\"] (the `tests` directory directly under `path`; use \"**/tests/**\" for any depth)."},
                "min_lines": {"type": "integer", "minimum": 1, "description": format!("Shortest duplicate to report, in lines (default {DEFAULT_MIN_LINES}).")},
                "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_MAX_RESULTS, "description": format!("Maximum duplicate groups to list (default {DEFAULT_MAX_RESULTS}).")},
                "snippets": {"type": "boolean", "description": "Show the first lines of the first occurrence of each group. The code is printed verbatim, so it may include secrets; leave it off unless you need to see the code."}
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        let Target { root, base, vis } = Target::resolve(ctx, input.path.as_deref())?;
        tokio::task::spawn_blocking(move || {
            scan(&root, &base, &input, &vis).map(|out| out + &vis.note())
        })
        .await
        .map_err(|e| ToolError::Failed(format!("duplicate scan task failed: {e}")))?
        .map(ToolOutput::text)
    }
}

fn scan(root: &Path, base: &Path, input: &Input, vis: &Visibility) -> Result<String, ToolError> {
    let mut cfg = Config::default();
    if let Some(n) = input.min_lines {
        if n == 0 {
            return Err(ToolError::InvalidInput(
                "min_lines must be at least 1".into(),
            ));
        }
        cfg.min_lines = n;
    }
    let limit = clamp_results(input.max_results, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS);
    let files: Vec<_> = collect_files(
        base,
        WalkOpts::default(),
        &input.include,
        &input.exclude,
        vis,
    )
    .map_err(ToolError::InvalidInput)?
    .into_iter()
    .filter(|p| is_scannable(p))
    .collect();
    if files.is_empty() {
        return Ok("no files to scan\n".into());
    }
    check_budget(&files, MAX_FILES, MAX_TOTAL_BYTES)?;
    let report = duplihere::find_duplicates(files, &cfg)
        .map_err(|e| ToolError::Failed(format!("duplicate scan failed: {e}")))?;
    Ok(cap_output(
        render(&report, root, limit, input.snippets),
        "lower max_results or narrow path",
    ))
}

/// Refuse a scan too big to hold in memory, with advice to narrow it.
fn check_budget(files: &[PathBuf], max_files: usize, max_bytes: u64) -> Result<(), ToolError> {
    let bytes: u64 = files
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum();
    if files.len() > max_files || bytes > max_bytes {
        return Err(ToolError::InvalidInput(format!(
            "{} files, {} MiB of text is too much to compare at once (limit {max_files} files, {} MiB); \
             narrow the path or use include/exclude",
            files.len(),
            bytes >> 20,
            max_bytes >> 20,
        )));
    }
    Ok(())
}

/// Lines that would disappear if every group were reduced to one copy.
fn removable_lines(d: &Duplicate) -> usize {
    d.num_lines * (d.locations.len().saturating_sub(1))
}

fn render(report: &Report, root: &Path, limit: usize, snippets: bool) -> String {
    let mut groups: Vec<&Duplicate> = report.reported().collect();
    groups.sort_by(|a, b| {
        removable_lines(b)
            .cmp(&removable_lines(a))
            .then_with(|| b.num_lines.cmp(&a.num_lines))
    });
    let mut out = format!(
        "scanned {} file{}, {} lines; {} duplicate group{} covering {} duplicated lines\n",
        report.num_files,
        plural(report.num_files),
        report.num_lines_scanned,
        groups.len(),
        plural(groups.len()),
        report.num_duplicate_lines,
    );
    if !report.skipped.is_empty() {
        out.push_str(&format!(
            "({} file{} could not be read)\n",
            report.skipped.len(),
            plural(report.skipped.len())
        ));
    }
    for (i, d) in groups.iter().take(limit).enumerate() {
        out.push_str(&format!(
            "\n#{} {} lines x {} locations\n",
            i + 1,
            d.num_lines,
            d.locations.len()
        ));
        for loc in d.locations.iter().take(MAX_LOCATIONS) {
            out.push_str(&format!(
                "  {}:{}-{}\n",
                shown(root, &loc.path),
                loc.start_line,
                loc.end_line
            ));
        }
        if d.locations.len() > MAX_LOCATIONS {
            out.push_str(&format!(
                "  ... and {} more\n",
                d.locations.len() - MAX_LOCATIONS
            ));
        }
        if snippets {
            out.push_str(&snippet(d));
        }
    }
    if groups.len() > limit {
        out.push_str(&format!(
            "\n[{} more groups not shown; raise max_results or narrow path]\n",
            groups.len() - limit
        ));
    }
    out
}

fn snippet(d: &Duplicate) -> String {
    let Some(first) = d.locations.first() else {
        return String::new();
    };
    let count = d.num_lines.min(SNIPPET_LINES);
    let Ok(text) = duplihere::read_lines(&first.path, first.start_line, count) else {
        return String::new();
    };
    let mut out = String::new();
    for line in text.lines() {
        let clipped: String = line.chars().take(SNIPPET_LINE_CHARS).collect();
        out.push_str(&format!("    | {clipped}\n"));
    }
    if d.num_lines > count {
        out.push_str("    | ...\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;

    fn block(tag: &str, lines: usize) -> String {
        (0..lines)
            .map(|i| format!("let value_{i} = compute({i}); // shared\n"))
            .collect::<String>()
            + &format!("unique_{tag}();\n")
    }

    fn fixture() -> Fixture {
        Fixture::new(&[
            ("a.rs", &block("a", 8)),
            ("b.rs", &block("b", 8)),
            ("sub/c.txt", "nothing in common\n"),
        ])
    }

    async fn run(f: &Fixture, input: Value) -> Result<String, ToolError> {
        f.run(&FindDuplicates, input).await
    }

    #[tokio::test]
    async fn reports_groups_with_locations_and_summary() {
        let out = run(&fixture(), json!({})).await.unwrap();
        assert!(out.contains("scanned 3 files"), "{out}");
        assert!(out.contains("1 duplicate group"), "{out}");
        assert!(out.contains("8 lines x 2 locations"), "{out}");
        assert!(out.contains("a.rs:1-8"), "{out}");
        assert!(out.contains("b.rs:1-8"), "{out}");
        assert!(!out.contains("| "), "no snippets unless asked: {out}");
    }

    #[tokio::test]
    async fn snippets_show_the_first_occurrence() {
        let out = run(&fixture(), json!({"snippets": true})).await.unwrap();
        assert!(out.contains("| let value_0 = compute(0);"), "{out}");
        assert!(out.contains("| ..."), "{out}");
    }

    #[tokio::test]
    async fn min_lines_filters_short_duplicates() {
        let out = run(&fixture(), json!({"min_lines": 9})).await.unwrap();
        assert!(out.contains("0 duplicate groups"), "{out}");
    }

    #[tokio::test]
    async fn path_include_and_exclude_narrow_the_scan() {
        let f = fixture();
        let out = run(&f, json!({"exclude": ["b.rs"]})).await.unwrap();
        assert!(out.contains("0 duplicate groups"), "{out}");
        let out = run(&f, json!({"include": ["*.rs"]})).await.unwrap();
        assert!(out.contains("scanned 2 files"), "{out}");
        let out = run(&f, json!({"path": "a.rs"})).await.unwrap();
        assert!(out.contains("scanned 1 file,"), "{out}");
    }

    #[tokio::test]
    async fn globs_are_relative_to_path_and_anchored_when_they_contain_a_slash() {
        let f = Fixture::new(&[
            ("tests/a.rs", &block("a", 8)),
            ("src/b.rs", &block("b", 8)),
            ("src/tests/c.rs", &block("c", 8)),
        ]);
        // `tests/**` is the top-level directory only
        let out = run(&f, json!({"exclude": ["tests/**"]})).await.unwrap();
        assert!(out.contains("scanned 2 files"), "{out}");
        assert!(!out.contains("tests/a.rs"), "{out}");
        assert!(out.contains("src/tests/c.rs"), "{out}");
        // relative to `path`, not to the workspace root
        let out = run(&f, json!({"path": "src", "exclude": ["tests/**"]}))
            .await
            .unwrap();
        assert!(out.contains("scanned 1 file,"), "{out}");
        let out = run(&f, json!({"exclude": ["**/tests/**"]})).await.unwrap();
        assert!(out.contains("scanned 1 file,"), "{out}");
    }

    #[test]
    fn oversized_scans_are_refused_with_advice() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<PathBuf> = (0..3)
            .map(|i| {
                let p = dir.path().join(format!("{i}.txt"));
                std::fs::write(&p, "x".repeat(2 << 20)).unwrap();
                p
            })
            .collect();
        assert!(check_budget(&files, 3, 6 << 20).is_ok());
        for (max_files, max_bytes) in [(2, u64::MAX), (3, 5 << 20)] {
            let err = check_budget(&files, max_files, max_bytes).unwrap_err();
            assert!(err.to_string().contains("narrow the path"), "{err}");
        }
    }

    #[tokio::test]
    async fn binary_and_ignored_files_are_skipped() {
        let f = fixture();
        f.write(".gitignore", b"ignored.rs\n");
        f.write("ignored.rs", block("i", 8).as_bytes());
        let mut bin = block("z", 8).into_bytes();
        bin.push(0);
        f.write("blob.bin", &bin);
        let out = run(&f, json!({})).await.unwrap();
        assert!(!out.contains("ignored.rs"), "{out}");
        assert!(!out.contains("blob.bin"), "{out}");
    }

    #[tokio::test]
    async fn max_results_truncates_with_a_note() {
        let mut files = Vec::new();
        for g in 0..3 {
            let text: String = (0..7).map(|i| format!("group{g}_line{i}\n")).collect();
            files.push((format!("g{g}a.txt"), text.clone()));
            files.push((format!("g{g}b.txt"), text));
        }
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let out = run(&Fixture::new(&refs), json!({"max_results": 1}))
            .await
            .unwrap();
        assert!(out.contains("3 duplicate groups"), "{out}");
        assert!(out.contains("#1 "), "{out}");
        assert!(!out.contains("#2 "), "{out}");
        assert!(out.contains("2 more groups not shown"), "{out}");
    }

    #[tokio::test]
    async fn bad_input_and_paths_are_refused() {
        let f = fixture();
        for (input, want) in [
            (json!({"min_lines": 0}), "min_lines"),
            (json!({"path": ".."}), "outside"),
            (json!({"bogus": 1}), "invalid input"),
            (json!({"include": ["[bad"]}), "invalid glob"),
        ] {
            let err = run(&f, input).await.unwrap_err().to_string();
            assert!(err.contains(want), "{err}");
        }
    }

    #[tokio::test]
    async fn empty_workspace_has_nothing_to_scan() {
        let out = run(&Fixture::new(&[]), json!({})).await.unwrap();
        assert_eq!(out, "no files to scan\n");
    }

    #[tokio::test]
    async fn denied_paths_are_hidden() {
        let mut f = fixture();
        f.deny(&["b.rs"]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(out.contains("0 duplicate groups"), "{out}");
        assert!(out.contains("hidden by permission rules"), "{out}");
    }
}
