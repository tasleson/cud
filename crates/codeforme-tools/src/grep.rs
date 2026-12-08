//! `grep`: gitignore-aware regex search, built on the ripgrep library crates.

use crate::limits::MAX_OUTPUT_BYTES;
use crate::path::resolve_in_workspace;
use crate::walk::{Visibility, WalkOpts, builder};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput};
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{
    BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkFinish, SinkMatch,
};
use ignore::WalkState;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

pub const DEFAULT_MAX_RESULTS: usize = 200;
pub const MAX_MAX_RESULTS: usize = 5000;
pub const MAX_LINE_CHARS: usize = 500;
pub const MAX_CONTEXT: usize = 20;
/// Safety valve: stop collecting once this many match records are held, so a pattern like
/// `.` over a huge tree cannot exhaust memory. Results are then only a best effort.
const COLLECT_LIMIT: usize = 100_000;

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    #[default]
    Content,
    FilesWithMatches,
    Count,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    pattern: String,
    path: Option<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    case_insensitive: bool,
    #[serde(default)]
    fixed_strings: bool,
    #[serde(default)]
    multiline: bool,
    context: Option<usize>,
    before_context: Option<usize>,
    after_context: Option<usize>,
    #[serde(default)]
    output_mode: Mode,
    max_results: Option<usize>,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    no_ignore: bool,
}

#[derive(Debug)]
enum Item {
    Match(usize, String),
    Context(usize, String),
    Break,
}

#[derive(Debug, Default)]
struct FileResult {
    path: String,
    items: Vec<Item>,
    /// Matching lines (or multi-line blocks).
    matches: usize,
}

pub struct Grep;

#[async_trait]
impl Tool for Grep {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search file contents with a regular expression (Rust regex syntax) across the workspace. \
         Respects .gitignore, skips binary files and .git. Prefer this over running grep in a shell. \
         Output modes: content (path:line:text, context lines use `-`), files_with_matches, count. \
         Results are sorted by path and capped; truncation is reported."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Regular expression to search for."},
                "path": {"type": "string", "description": "File or directory to search, relative to the workspace root (default: the root)."},
                "include": {"type": "array", "items": {"type": "string"}, "description": "Only search files matching these globs, e.g. [\"*.rs\", \"src/**\"]."},
                "exclude": {"type": "array", "items": {"type": "string"}, "description": "Skip files matching these globs."},
                "case_insensitive": {"type": "boolean", "description": "Ignore case (default false)."},
                "fixed_strings": {"type": "boolean", "description": "Treat the pattern as a literal string."},
                "multiline": {"type": "boolean", "description": "Let the pattern match across lines; `.` also matches newlines."},
                "context": {"type": "integer", "minimum": 0, "maximum": MAX_CONTEXT, "description": "Lines of context before and after each match (like -C)."},
                "before_context": {"type": "integer", "minimum": 0, "maximum": MAX_CONTEXT, "description": "Lines of context before each match (-B); overrides context."},
                "after_context": {"type": "integer", "minimum": 0, "maximum": MAX_CONTEXT, "description": "Lines of context after each match (-A); overrides context."},
                "output_mode": {"type": "string", "enum": ["content", "files_with_matches", "count"], "description": "What to return (default content)."},
                "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_MAX_RESULTS, "description": "Maximum matches (content) or files (other modes); default 200."},
                "hidden": {"type": "boolean", "description": "Also search hidden files and directories."},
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
        tokio::task::spawn_blocking(move || {
            search(&root, &base, &input, &vis).map(|out| out + &vis.note())
        })
        .await
        .map_err(|e| ToolError::Failed(format!("search task failed: {e}")))?
        .map(ToolOutput::text)
    }
}

fn build_matcher(input: &Input) -> Result<RegexMatcher, ToolError> {
    RegexMatcherBuilder::new()
        .case_insensitive(input.case_insensitive)
        .multi_line(true)
        .dot_matches_new_line(input.multiline)
        .fixed_strings(input.fixed_strings)
        .build(&input.pattern)
        .map_err(|e| ToolError::InvalidInput(format!("invalid pattern: {e}")))
}

fn build_searcher(input: &Input, mode: Mode) -> Searcher {
    let mut b = SearcherBuilder::new();
    b.line_number(true)
        .multi_line(input.multiline)
        .binary_detection(BinaryDetection::quit(b'\0'));
    if mode == Mode::Content {
        let c = input.context.unwrap_or(0).min(MAX_CONTEXT);
        b.before_context(input.before_context.unwrap_or(c).min(MAX_CONTEXT));
        b.after_context(input.after_context.unwrap_or(c).min(MAX_CONTEXT));
    }
    b.build()
}

struct FileSink<'a> {
    mode: Mode,
    result: &'a mut FileResult,
    limit: usize,
    binary: bool,
}

fn clip(line: &[u8]) -> String {
    let text = String::from_utf8_lossy(line);
    let text = text.trim_end_matches(['\n', '\r']);
    match text.char_indices().nth(MAX_LINE_CHARS) {
        Some((i, _)) => format!("{} [line truncated]", &text[..i]),
        None => text.to_string(),
    }
}

impl Sink for FileSink<'_> {
    type Error = std::io::Error;

    fn matched(&mut self, _s: &Searcher, m: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        self.result.matches += 1;
        match self.mode {
            Mode::FilesWithMatches => return Ok(false),
            Mode::Count => return Ok(true),
            Mode::Content => {}
        }
        let first = m.line_number().unwrap_or(0) as usize;
        for (i, line) in m.lines().enumerate() {
            self.result.items.push(Item::Match(first + i, clip(line)));
        }
        Ok(self.result.matches < self.limit)
    }

    fn context(&mut self, _s: &Searcher, c: &SinkContext<'_>) -> Result<bool, Self::Error> {
        let n = c.line_number().unwrap_or(0) as usize;
        self.result.items.push(Item::Context(n, clip(c.bytes())));
        Ok(true)
    }

    fn context_break(&mut self, _s: &Searcher) -> Result<bool, Self::Error> {
        self.result.items.push(Item::Break);
        Ok(true)
    }

    fn finish(&mut self, _s: &Searcher, fin: &SinkFinish) -> Result<(), Self::Error> {
        self.binary = fin.binary_byte_offset().is_some();
        Ok(())
    }
}

fn search_file(
    searcher: &mut Searcher,
    matcher: &RegexMatcher,
    mode: Mode,
    limit: usize,
    path: &Path,
    shown: String,
) -> Option<FileResult> {
    let mut result = FileResult {
        path: shown,
        ..Default::default()
    };
    let mut sink = FileSink {
        mode,
        result: &mut result,
        limit,
        binary: false,
    };
    // Unreadable files (permissions, races) are skipped like ripgrep does.
    searcher.search_path(matcher, path, &mut sink).ok()?;
    let binary = sink.binary;
    (!binary && result.matches > 0).then_some(result)
}

fn search(root: &Path, base: &Path, input: &Input, vis: &Visibility) -> Result<String, ToolError> {
    let mode = input.output_mode;
    let limit = input
        .max_results
        .unwrap_or(DEFAULT_MAX_RESULTS)
        .clamp(1, MAX_MAX_RESULTS);
    let matcher = build_matcher(input)?;
    let mut globs: Vec<String> = input.include.clone();
    globs.extend(input.exclude.iter().map(|g| format!("!{g}")));
    let walker = builder(
        base,
        WalkOpts {
            hidden: input.hidden,
            no_ignore: input.no_ignore,
        },
        &globs,
        vis,
    )
    .map_err(ToolError::InvalidInput)?
    .build_parallel();

    let results: Mutex<Vec<FileResult>> = Mutex::new(Vec::new());
    let collected = AtomicUsize::new(0);
    walker.run(|| {
        let mut searcher = build_searcher(input, mode);
        let (matcher, results, collected) = (&matcher, &results, &collected);
        Box::new(move |entry| {
            let Ok(entry) = entry else {
                return WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                return WalkState::Continue;
            }
            let shown = entry
                .path()
                .strip_prefix(root)
                .unwrap_or(entry.path())
                .display()
                .to_string();
            if let Some(r) = search_file(&mut searcher, matcher, mode, limit, entry.path(), shown) {
                let n = collected.fetch_add(r.items.len().max(1), Ordering::Relaxed);
                results.lock().unwrap().push(r);
                if n > COLLECT_LIMIT {
                    return WalkState::Quit;
                }
            }
            WalkState::Continue
        })
    });

    let mut results = results.into_inner().unwrap();
    results.sort_by(|a, b| a.path.cmp(&b.path));
    let early_stop = collected.load(Ordering::Relaxed) > COLLECT_LIMIT;
    Ok(render(
        results,
        mode,
        limit,
        early_stop,
        input.context.is_some() || input.before_context.is_some() || input.after_context.is_some(),
    ))
}

fn render(
    results: Vec<FileResult>,
    mode: Mode,
    limit: usize,
    early_stop: bool,
    with_context: bool,
) -> String {
    if results.is_empty() {
        return "no matches\n".into();
    }
    let files = results.len();
    let total_matches: usize = results.iter().map(|r| r.matches).sum();
    let mut out = String::new();
    let mut shown_units = 0usize; // matches (content) or files (other modes)
    let mut truncated_by = None;
    'files: for (fi, r) in results.iter().enumerate() {
        match mode {
            Mode::FilesWithMatches | Mode::Count => {
                if shown_units >= limit {
                    truncated_by = Some("max_results");
                    break;
                }
                let line = if mode == Mode::Count {
                    format!("{}:{}\n", r.path, r.matches)
                } else {
                    format!("{}\n", r.path)
                };
                if out.len() + line.len() > MAX_OUTPUT_BYTES {
                    truncated_by = Some("output size");
                    break;
                }
                out.push_str(&line);
                shown_units += 1;
            }
            Mode::Content => {
                if fi > 0 && with_context {
                    out.push_str("--\n");
                }
                for item in &r.items {
                    let is_match = matches!(item, Item::Match(..));
                    if is_match && shown_units >= limit {
                        truncated_by = Some("max_results");
                        break 'files;
                    }
                    let line = match item {
                        Item::Match(n, t) => format!("{}:{n}:{t}\n", r.path),
                        Item::Context(n, t) => format!("{}-{n}-{t}\n", r.path),
                        Item::Break => "--\n".to_string(),
                    };
                    if out.len() + line.len() > MAX_OUTPUT_BYTES {
                        truncated_by = Some("output size");
                        break 'files;
                    }
                    out.push_str(&line);
                    if is_match {
                        shown_units += 1;
                    }
                }
            }
        }
    }
    if let Some(why) = truncated_by {
        out.push_str(&format!(
            "[truncated at {why}: {total_matches}+ matches in {files} files; narrow the search with path, include or a more specific pattern]\n"
        ));
    } else if early_stop {
        out.push_str("[search stopped early: too many matches; results are incomplete]\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;

    fn fixture() -> Fixture {
        let f = Fixture::new(&[
            ("a.rs", "fn alpha() {}\nfn beta() {}\n// TODO alpha\n"),
            (
                "src/b.rs",
                "line1\nneedle one\nline3\nline4\nneedle two\nline6\n",
            ),
            ("src/c.txt", "NEEDLE upper\nplain\n"),
            (".gitignore", "ignored/\n*.log\n"),
            ("ignored/x.rs", "needle ignored\n"),
            ("debug.log", "needle log\n"),
            (".hidden/h.txt", "needle hidden\n"),
            ("multi.txt", "start\nmiddle\nend\n"),
        ]);
        f.write("bin.dat", b"needle\0binary\n");
        f
    }

    async fn grep(f: &Fixture, input: Value) -> Result<String, ToolError> {
        f.run(&Grep, input).await
    }

    #[tokio::test]
    async fn modes_and_options_table() {
        let f = fixture();
        // (input, exact expected output)
        let cases: Vec<(Value, &str)> = vec![
            (
                json!({"pattern": "needle"}),
                "src/b.rs:2:needle one\nsrc/b.rs:5:needle two\n",
            ),
            (
                json!({"pattern": "needle", "case_insensitive": true}),
                "src/b.rs:2:needle one\nsrc/b.rs:5:needle two\nsrc/c.txt:1:NEEDLE upper\n",
            ),
            (
                json!({"pattern": "needle", "output_mode": "files_with_matches", "no_ignore": true, "hidden": true}),
                ".hidden/h.txt\ndebug.log\nignored/x.rs\nsrc/b.rs\n",
            ),
            (
                json!({"pattern": "needle", "output_mode": "count", "case_insensitive": true}),
                "src/b.rs:2\nsrc/c.txt:1\n",
            ),
            (
                json!({"pattern": "needle", "include": ["*.txt"], "case_insensitive": true}),
                "src/c.txt:1:NEEDLE upper\n",
            ),
            (
                json!({"pattern": "needle", "exclude": ["*.rs"], "case_insensitive": true}),
                "src/c.txt:1:NEEDLE upper\n",
            ),
            (
                json!({"pattern": "alpha|beta", "path": "a.rs", "output_mode": "count"}),
                "a.rs:3\n",
            ),
            (
                json!({"pattern": "fn (\\w+)\\(\\)", "path": "a.rs"}),
                "a.rs:1:fn alpha() {}\na.rs:2:fn beta() {}\n",
            ),
            (
                json!({"pattern": "a.b", "fixed_strings": true}),
                "no matches\n",
            ),
            (
                json!({"pattern": "start\\nmiddle", "multiline": true, "path": "multi.txt"}),
                "multi.txt:1:start\nmulti.txt:2:middle\n",
            ),
            (json!({"pattern": "nothing-like-this"}), "no matches\n"),
        ];
        for (input, want) in cases {
            assert_eq!(grep(&f, input.clone()).await.unwrap(), want, "{input}");
        }
    }

    #[tokio::test]
    async fn context_lines() {
        let f = fixture();
        let out = grep(
            &f,
            json!({"pattern": "needle", "path": "src/b.rs", "context": 1}),
        )
        .await
        .unwrap();
        assert_eq!(
            out,
            "src/b.rs-1-line1\nsrc/b.rs:2:needle one\nsrc/b.rs-3-line3\nsrc/b.rs-4-line4\nsrc/b.rs:5:needle two\nsrc/b.rs-6-line6\n"
        );
        f.write("gap.txt", b"m\n.\n.\n.\n.\nm\n");
        let out = grep(&f, json!({"pattern": "m", "path": "gap.txt", "context": 1}))
            .await
            .unwrap();
        assert_eq!(
            out,
            "gap.txt:1:m\ngap.txt-2-.\n--\ngap.txt-5-.\ngap.txt:6:m\n"
        );
        let out = grep(
            &f,
            json!({"pattern": "needle two", "path": "src/b.rs", "before_context": 2, "after_context": 0}),
        )
        .await
        .unwrap();
        assert_eq!(
            out,
            "src/b.rs-3-line3\nsrc/b.rs-4-line4\nsrc/b.rs:5:needle two\n"
        );
    }

    #[tokio::test]
    async fn binary_files_are_skipped_even_when_named() {
        let f = fixture();
        for input in [
            json!({"pattern": "needle", "path": "bin.dat"}),
            json!({"pattern": "binary", "no_ignore": true}),
        ] {
            let out = grep(&f, input.clone()).await.unwrap();
            assert!(!out.contains("bin.dat"), "{input}: {out}");
        }
    }

    #[tokio::test]
    async fn caps_and_truncation_are_reported() {
        let many: String = (0..300).map(|i| format!("hit {i}\n")).collect();
        let f = Fixture::new(&[("many.txt", &many), ("z.txt", "hit z\n")]);
        let out = grep(&f, json!({"pattern": "hit", "max_results": 5}))
            .await
            .unwrap();
        assert_eq!(
            out.lines().filter(|l| l.contains(":hit")).count(),
            5,
            "{out}"
        );
        assert!(out.contains("[truncated at max_results"), "{out}");
        // default cap is 200
        let out = grep(&f, json!({"pattern": "hit"})).await.unwrap();
        assert_eq!(
            out.lines().filter(|l| l.contains(":hit")).count(),
            DEFAULT_MAX_RESULTS
        );
        // byte cap
        let wide = format!("{}\n", "x".repeat(400));
        let big: String = wide.repeat(1000);
        let f = Fixture::new(&[("big.txt", &big)]);
        let out = grep(&f, json!({"pattern": "x", "max_results": 5000}))
            .await
            .unwrap();
        assert!(out.len() <= MAX_OUTPUT_BYTES + 300, "{}", out.len());
        assert!(
            out.contains("[truncated at output size"),
            "tail: {}",
            &out[out.len() - 200..]
        );
        // long lines are clipped
        let f = Fixture::new(&[("w.txt", &"y".repeat(5000))]);
        let out = grep(&f, json!({"pattern": "y"})).await.unwrap();
        assert!(out.contains("[line truncated]") && out.len() < 700);
    }

    #[tokio::test]
    async fn output_is_deterministic_and_sorted() {
        let files: Vec<(String, String)> = (0..40)
            .rev()
            .map(|i| (format!("d{}/f{:02}.txt", i % 5, i), "needle\n".to_string()))
            .collect();
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let f = Fixture::new(&refs);
        let first = grep(
            &f,
            json!({"pattern": "needle", "output_mode": "files_with_matches"}),
        )
        .await
        .unwrap();
        let mut sorted: Vec<&str> = first.lines().collect();
        let unsorted = sorted.clone();
        sorted.sort();
        assert_eq!(sorted, unsorted);
        assert_eq!(unsorted.len(), 40);
        for _ in 0..5 {
            let again = grep(
                &f,
                json!({"pattern": "needle", "output_mode": "files_with_matches"}),
            )
            .await
            .unwrap();
            assert_eq!(again, first);
        }
    }

    #[tokio::test]
    async fn bad_input_and_confinement() {
        let f = fixture();
        for (input, want) in [
            (json!({"pattern": "("}), "invalid pattern"),
            (json!({}), "invalid input"),
            (json!({"pattern": "x", "bogus": 1}), "invalid input"),
            (
                json!({"pattern": "x", "path": ".."}),
                "outside the workspace",
            ),
            (
                json!({"pattern": "x", "path": "/etc"}),
                "outside the workspace",
            ),
            (json!({"pattern": "x", "include": ["["]}), "invalid glob"),
        ] {
            let err = grep(&f, input.clone()).await.unwrap_err().to_string();
            assert!(err.contains(want), "{input}: {err}");
        }
    }

    #[tokio::test]
    async fn atomic_write_temp_files_are_never_searched() {
        let f = Fixture::new(&[
            ("real.txt", "half written?\n"),
            (".codeforme-tmp-abc123", "half written?\n"),
            ("sub/.codeforme-tmp-xyz", "half written?\n"),
        ]);
        let out = f
            .run(
                &Grep,
                json!({"pattern": "half", "hidden": true, "no_ignore": true, "output_mode": "files_with_matches"}),
            )
            .await
            .unwrap();
        assert_eq!(out.trim(), "real.txt", "{out}");
    }

    /// A deny rule `secrets/**` must hold for the walk, not just for `read_file`.
    #[tokio::test]
    async fn deny_rules_hide_paths_from_the_walk() {
        let mut f = Fixture::new(&[
            ("src/a.rs", "needle a\n"),
            ("secrets/k", "needle key\n"),
            ("secrets/deep/k2", "needle k2\n"),
        ]);
        f.symlink("secrets", "src/x");
        f.deny(&["secrets/**"]);
        let hidden = "(1 path hidden by permission rules)\n";
        // (path, expected output; None = refused)
        let cases = [
            (None, Some(format!("src/a.rs:1:needle a\n{hidden}"))),
            (Some("."), Some(format!("src/a.rs:1:needle a\n{hidden}"))),
            (Some("src"), Some("src/a.rs:1:needle a\n".to_string())),
            (Some("secrets"), None),
            (Some("secrets/deep"), None),
            (Some("secrets/k"), None),
            (Some("src/../secrets"), None),
            (Some("src/x"), None),
            (Some("src/x/deep/k2"), None),
        ];
        for (path, want) in cases {
            let mut input = json!({"pattern": "needle"});
            if let Some(p) = path {
                input["path"] = json!(p);
            }
            match (grep(&f, input).await, want) {
                (Ok(got), Some(want)) => assert_eq!(got, want, "{path:?}"),
                (Err(ToolError::Denied(m)), None) => {
                    assert!(m.contains("permissions rule"), "{path:?}: {m}")
                }
                (got, want) => panic!("{path:?}: {got:?} vs {want:?}"),
            }
        }
        // nothing left to find still says what was hidden
        let out = grep(&f, json!({"pattern": "key"})).await.unwrap();
        assert_eq!(out, format!("no matches\n{hidden}"));
    }
}
