//! `find_todos`: TODO, FIXME, HACK and XXX markers in comments, with who wrote them and how
//! long ago when git can say.
//!
//! In a language tree-sitter supports, only comment nodes are searched, so a marker in a
//! string or an identifier is not reported. Other text files are searched by a conservative
//! rule: the marker must be the first word after a comment leader (`//`, `#`, `/*`, `--`,
//! `<!--`) and the file's extension must be one of [`PLAIN_EXTENSIONS`]. In both cases the
//! marker is an upper-case word at the start of the comment text (`// TODO: x`,
//! `# FIXME(bob) x`), so a comment that merely mentions "TODO items" is not a finding.
//!
//! Blame is best effort. Lines are blamed as committed at HEAD. A diff of HEAD's file against
//! the work tree says which HEAD line each work tree line is, so lines that moved still get
//! their author, and a line that was edited or added gets none; untracked files and
//! workspaces outside a repository get no author or age. One file's blame is a single call
//! into git that cannot be interrupted, so the time limit and cancellation are checked
//! between files, and at most [`MAX_BLAMED_FILES`] files are blamed. A file whose HEAD copy is
//! over the scan size limit, or whose diff takes too long, is left unblamed and the output says so.

use crate::git::{Blamer, HeadContent, LineAuthor};
use crate::limits::{cap_output, format_age};
use crate::scan::{
    self, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS, check_budget, push_file_notes, push_timeout_note,
    read_each,
};
use crate::syntax::{self, LangSpec, is_comment, lang_for_path};
use crate::walk::{MAX_SCAN_FILE_BYTES, Target, WalkOpts, clamp_results, collect_files};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput, clip, plural};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tree_sitter::Node;

/// The markers searched for when none are given.
const DEFAULT_MARKERS: [&str; 4] = ["TODO", "FIXME", "HACK", "XXX"];
/// Longest comment text shown, in characters.
const TEXT_CHARS: usize = 100;
/// Most files blamed in one call; blame walks history, so it is the costly part.
const MAX_BLAMED_FILES: usize = 200;
/// The most time one file's diff against HEAD may take.
const DIFF_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);
/// Blame stops after this long and the rest is listed without authors.
const BLAME_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);
/// Files without a tree-sitter grammar that are still searched, by extension.
const PLAIN_EXTENSIONS: [&str; 34] = [
    "sh", "bash", "zsh", "fish", "toml", "yaml", "yml", "rb", "pl", "pm", "mk", "java", "kt",
    "kts", "swift", "cs", "php", "scala", "dart", "proto", "sql", "lua", "hs", "css", "scss",
    "html", "xml", "tf", "cmake", "gradle", "ini", "cfg", "conf", "zig",
];
/// File names without an extension that are still searched.
const PLAIN_NAMES: [&str; 3] = ["Makefile", "Dockerfile", "CMakeLists.txt"];
/// What starts a comment in the files searched by [`PLAIN_EXTENSIONS`].
const LEADERS: [&str; 5] = ["//", "#", "/*", "--", "<!--"];
/// Characters that decorate the start of a comment line: `///`, `/**`, ` * `, `# `, `<!--`.
const DECORATION: &[char] = &['/', '*', '#', '!', '-', '<', ' ', '\t'];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: Option<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    markers: Option<Vec<String>>,
    #[serde(default = "yes")]
    blame: bool,
    max_results: Option<usize>,
}

fn yes() -> bool {
    true
}

/// One marker found in a comment.
struct Item {
    path: String,
    line: usize,
    marker: String,
    /// What follows the marker in parentheses: `TODO(alice)`.
    tag: Option<String>,
    text: String,
    author: Option<LineAuthor>,
}

pub struct FindTodos;

#[async_trait]
impl Tool for FindTodos {
    fn name(&self) -> &str {
        "find_todos"
    }

    fn description(&self) -> &str {
        "List TODO, FIXME, HACK and XXX markers in comments. In Rust, Python, JavaScript, TypeScript, Go, \
         C and C++ only real comments are searched (tree-sitter), so strings and identifiers are not \
         reported; shell, TOML, YAML, SQL, Java, HTML and similar files are searched for a marker right \
         after a comment leader. The marker must be an upper-case word at the start of the comment text. \
         In a git repository each marker shows its author, date and age from git blame (as committed at \
         HEAD; untracked files and edited lines get none) and the list is sorted oldest first; otherwise \
         sorted by path. One line per marker: `path:line MARKER(tag): text  [author, date, age]`. \
         Respects .gitignore. Runs in-process."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File or directory to search, relative to the workspace root (default: the root)."},
                "include": {"type": "array", "items": {"type": "string"}, "description": "Only search files matching these globs, e.g. [\"*.rs\"]. Gitignore-style, relative to `path`."},
                "exclude": {"type": "array", "items": {"type": "string"}, "description": "Skip files matching these globs."},
                "markers": {"type": "array", "items": {"type": "string"}, "description": format!("Words to look for (default {}).", DEFAULT_MARKERS.join(", "))},
                "blame": {"type": "boolean", "description": "Add author and age from git blame when available (default true). Turn it off for a faster, path-sorted list."},
                "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_MAX_RESULTS, "description": format!("Maximum markers to list (default {DEFAULT_MAX_RESULTS}).")}
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        let markers = marker_regex(input.markers.as_deref().unwrap_or(&[]))?;
        let limit = clamp_results(input.max_results, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS);
        let Target { root, base, vis } = Target::resolve(ctx, input.path.as_deref())?;
        let ctx = ctx.clone();
        scan::blocking("todo search", move || {
            let files = collect_files(
                &base,
                WalkOpts::default(),
                &input.include,
                &input.exclude,
                &vis,
            )
            .map_err(ToolError::InvalidInput)?;
            let (searchable, other): (Vec<_>, Vec<_>) =
                files.into_iter().partition(|f| searchable(f));
            let searchable: Vec<_> = searchable.into_iter().map(|f| (f, ())).collect();
            check_budget(
                &searchable
                    .iter()
                    .map(|(f, _)| f.clone())
                    .collect::<Vec<_>>(),
            )?;
            let mut scan = Scan {
                other: other.len(),
                ..Scan::default()
            };
            let pass = read_each(&searchable, &root, &ctx.cancel, |path, (), source, _| {
                scan.files += 1;
                scan.items.extend(todos_in(path, source, &markers));
            })?;
            scan.unreadable = pass.unreadable;
            scan.timed_out = pass.timed_out;
            let blamed = if input.blame {
                annotate(&ctx, &mut scan)?
            } else {
                BlameOutcome::Off
            };
            sort(&mut scan.items);
            Ok(cap_output(
                render(&scan, &blamed, limit),
                "lower max_results or narrow path",
            ) + &vis.note())
        })
        .await
        .map(ToolOutput::text)
    }
}

/// `^\s*` decoration, then one of the markers as a word, an optional `(tag)`, an optional
/// colon and the text.
fn marker_regex(requested: &[String]) -> Result<Regex, ToolError> {
    let words: Vec<String> = if requested.is_empty() {
        DEFAULT_MARKERS.iter().map(|m| m.to_string()).collect()
    } else {
        requested.to_vec()
    };
    if let Some(bad) = words
        .iter()
        .find(|w| w.is_empty() || !w.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    {
        return Err(ToolError::InvalidInput(format!(
            "marker `{bad}` must be a word of letters, digits and underscores"
        )));
    }
    let alternatives: Vec<String> = words.iter().map(|w| regex::escape(w)).collect();
    Regex::new(&format!(
        r"^(?P<marker>{})\b(?:\((?P<tag>[^)]*)\))?\s*:?\s*(?P<text>.*)$",
        alternatives.join("|")
    ))
    .map_err(|e| ToolError::InvalidInput(format!("bad markers: {e}")))
}

/// Can `find_todos` say anything about this file?
fn searchable(path: &Path) -> bool {
    lang_for_path(path).is_some()
        || path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| PLAIN_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        || path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| PLAIN_NAMES.contains(&n))
}

/// Everything the search saw and found.
#[derive(Default)]
struct Scan {
    files: usize,
    /// Files that are neither supported nor plain-text source.
    other: usize,
    unreadable: usize,
    timed_out: bool,
    items: Vec<Item>,
}

/// The markers in one file's comments.
fn todos_in(path: &str, source: &[u8], markers: &Regex) -> Vec<Item> {
    let text = String::from_utf8_lossy(source);
    let lines: Vec<&str> = text.lines().collect();
    let comments = match lang_for_path(Path::new(path)) {
        Some(spec) => syntax_comments(spec, source),
        None => leader_comments(&lines),
    };
    let mut items = Vec::new();
    for (line, comment) in comments {
        let body = comment.trim_start_matches(DECORATION);
        let Some(caps) = markers.captures(body) else {
            continue;
        };
        items.push(Item {
            path: path.to_string(),
            line,
            marker: caps["marker"].to_string(),
            tag: caps
                .name("tag")
                .map(|t| t.as_str().trim().to_string())
                .filter(|t| !t.is_empty()),
            text: clip(without_closer(caps["text"].trim()), TEXT_CHARS),
            author: None,
        });
    }
    items
}

/// `text` without the `*/` or `-->` that closes a one-line block comment.
fn without_closer(text: &str) -> &str {
    ["*/", "-->"]
        .iter()
        .find_map(|c| text.strip_suffix(c))
        .unwrap_or(text)
        .trim_end()
}

/// `(1-based line, text of that line of the comment)` for every comment node in the tree.
fn syntax_comments(spec: &LangSpec, source: &[u8]) -> Vec<(usize, String)> {
    let Ok(tree) = syntax::parse(spec, source) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    // iterative: nesting depth comes from the file
    let mut stack: Vec<Node<'_>> = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if is_comment(node.kind()) {
            let text = String::from_utf8_lossy(&source[node.byte_range()]);
            let first = node.start_position().row + 1;
            found.extend(
                text.lines()
                    .enumerate()
                    .map(|(i, l)| (first + i, l.to_string())),
            );
        } else {
            stack.extend(syntax::children(node).into_iter().rev().map(|(c, _)| c));
        }
    }
    found.sort_by_key(|(line, _)| *line);
    found
}

/// The text after the first comment leader on each line.
fn leader_comments(lines: &[&str]) -> Vec<(usize, String)> {
    lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            let (at, leader) = LEADERS
                .iter()
                .filter_map(|d| l.find(d).map(|p| (p, d)))
                .min()?;
            Some((i + 1, l[at + leader.len()..].to_string()))
        })
        .collect()
}

/// What blame did.
enum BlameOutcome {
    /// Not asked for.
    Off,
    /// No repository with commits.
    Unavailable,
    Done {
        blamed: usize,
        /// Files left unblamed for the file or time limit.
        cut: bool,
        /// Files not blamed because HEAD's copy is too large or too slow to compare.
        skipped: usize,
    },
}

/// Which line of `old` each line of `new` is, for the lines the two share: both 1-based. Lines
/// are compared without surrounding whitespace, so a changed line ending does not hide a line.
///
/// `None` when the diff did not finish by `deadline`: its answer is then only partial.
fn map_to_old(old: &str, new: &str, deadline: Instant) -> Option<HashMap<usize, usize>> {
    let (old, new): (Vec<&str>, Vec<&str>) = (
        old.lines().map(str::trim).collect(),
        new.lines().map(str::trim).collect(),
    );
    let diff = similar::TextDiff::configure()
        .deadline(deadline)
        .diff_slices(&old, &new);
    if Instant::now() >= deadline {
        return None;
    }
    let mapped = diff
        .ops()
        .iter()
        .flat_map(|op| match *op {
            similar::DiffOp::Equal {
                old_index,
                new_index,
                len,
            } => (0..len)
                .map(|i| (new_index + i + 1, old_index + i + 1))
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    Some(mapped)
}

/// Attach authors to the items where git blame can say who wrote them.
fn annotate(ctx: &ToolContext, scan: &mut Scan) -> Result<BlameOutcome, ToolError> {
    let Some(mut blamer) = Blamer::open(ctx) else {
        return Ok(BlameOutcome::Unavailable);
    };
    let started = Instant::now();
    let mut by_file: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, item) in scan.items.iter().enumerate() {
        by_file.entry(item.path.clone()).or_default().push(i);
    }
    let (mut blamed, mut cut, mut skipped) = (0, false, 0);
    for (n, (path, indexes)) in by_file.iter().enumerate() {
        if ctx.cancel.is_cancelled() {
            return Err(scan::cancelled());
        }
        if n >= MAX_BLAMED_FILES || started.elapsed() > BLAME_BUDGET {
            cut = true;
            break;
        }
        let head = match blamer.head_content(path, MAX_SCAN_FILE_BYTES) {
            None => continue,
            Some(HeadContent::TooLarge) => {
                skipped += 1;
                continue;
            }
            Some(HeadContent::Data(head)) => head,
        };
        let Ok(current) = std::fs::read(ctx.workspace_root.join(path)) else {
            continue;
        };
        let Some(to_head) = map_to_old(
            &String::from_utf8_lossy(&head),
            &String::from_utf8_lossy(&current),
            Instant::now() + DIFF_BUDGET,
        ) else {
            skipped += 1;
            continue;
        };
        let at_head: Vec<Option<usize>> = indexes
            .iter()
            .map(|&i| to_head.get(&scan.items[i].line).copied())
            .collect();
        let Some((first, last)) = at_head
            .iter()
            .flatten()
            .fold(None, |r: Option<(usize, usize)>, &l| {
                Some(r.map_or((l, l), |(a, b)| (a.min(l), b.max(l))))
            })
        else {
            continue;
        };
        let (first, last) = (
            u32::try_from(first).unwrap_or(u32::MAX),
            u32::try_from(last).unwrap_or(u32::MAX),
        );
        let Some(file) = blamer.lines(path, first, last) else {
            continue;
        };
        for (&i, head_line) in indexes.iter().zip(&at_head) {
            if let Some(author) = head_line.and_then(|l| file.lines.get(&l)) {
                scan.items[i].author = Some(author.clone());
                blamed += 1;
            }
        }
    }
    Ok(BlameOutcome::Done {
        blamed,
        cut,
        skipped,
    })
}

/// Oldest first for the items with an author, then the others by path and line.
fn sort(items: &mut [Item]) {
    items.sort_by(|a, b| {
        let age = |i: &Item| i.author.as_ref().map(|x| x.seconds);
        match (age(a), age(b)) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
        .then_with(|| (&a.path, a.line).cmp(&(&b.path, b.line)))
    });
}

fn render(scan: &Scan, blame: &BlameOutcome, limit: usize) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let age = |seconds: i64| format_age(Duration::from_secs((now - seconds).max(0).unsigned_abs()));
    let total = scan.items.len();
    let mut out = format!(
        "searched {} file{}; {total} marker{} found\n",
        scan.files,
        plural(scan.files),
        plural(total)
    );
    match blame {
        BlameOutcome::Done {
            blamed,
            cut,
            skipped,
        } if total > 0 => {
            let _ = writeln!(
                out,
                "blame: {blamed} of {total} have an author; oldest first"
            );
            if *skipped > 0 {
                let _ = writeln!(
                    out,
                    "[{skipped} file{} not blamed: HEAD's copy is over {MAX_SCAN_FILE_BYTES} bytes or too slow to compare]",
                    plural(*skipped)
                );
            }
            if *cut {
                let _ = writeln!(
                    out,
                    "[blame stopped early (at most {MAX_BLAMED_FILES} files, {}s); narrow path]",
                    BLAME_BUDGET.as_secs()
                );
            }
        }
        BlameOutcome::Unavailable if total > 0 => {
            out.push_str(
                "blame: unavailable (not a git repository with commits); sorted by path\n",
            );
        }
        _ => {}
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for item in &scan.items {
        *counts.entry(&item.marker).or_default() += 1;
    }
    if total > 0 {
        let parts: Vec<String> = counts.iter().map(|(m, n)| format!("{m} {n}")).collect();
        let _ = writeln!(out, "by marker: {}", parts.join(", "));
    }
    for item in scan.items.iter().take(limit) {
        let tag = item
            .tag
            .as_ref()
            .map_or(String::new(), |t| format!("({t})"));
        let _ = write!(
            out,
            "{}:{} {}{tag}: {}",
            item.path, item.line, item.marker, item.text
        );
        if let Some(a) = &item.author {
            let _ = write!(out, "  [{}, {}, {}]", a.name, a.date, age(a.seconds));
        }
        out.push('\n');
    }
    if total > limit {
        let _ = writeln!(
            out,
            "[{} more not shown; raise max_results or narrow path]",
            total - limit
        );
    }
    push_file_notes(
        &mut out,
        &[
            (scan.other, "of other kinds not searched"),
            (scan.unreadable, "too large, binary or unreadable"),
        ],
    );
    push_timeout_note(&mut out, scan.timed_out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::TestRepo;
    use crate::testutil::Fixture;

    async fn run(f: &Fixture, input: Value) -> Result<String, ToolError> {
        f.run(&FindTodos, input).await
    }

    /// A comment with a marker in each language, plus lines that must not be reported.
    const CASES: &[(&str, &str, &[&str])] = &[
        (
            "a.rs",
            "// TODO: first\nfn f() {\n    let s = \"TODO: not a comment\";\n    // FIXME(bob) second\n    /* HACK third */\n    /// XXX fourth\n    // mentions TODO items\n    // todo: lower case\n}\n",
            &[
                "a.rs:1 TODO: first",
                "a.rs:4 FIXME(bob): second",
                "a.rs:5 HACK: third",
                "a.rs:6 XXX: fourth",
            ],
        ),
        (
            "a.py",
            "# TODO fix\nx = 'TODO: string'\n\"\"\"TODO: docstring\"\"\"\n",
            &["a.py:1 TODO: fix"],
        ),
        (
            "a.js",
            "// TODO: js\nconst t = 'FIXME';\n/*\n * FIXME: block\n */\n",
            &["a.js:1 TODO: js", "a.js:4 FIXME: block"],
        ),
        (
            "a.ts",
            "let a = 1; // HACK: trailing\n",
            &["a.ts:1 HACK: trailing"],
        ),
        (
            "a.tsx",
            "const a = <b/>; // TODO: tsx\n",
            &["a.tsx:1 TODO: tsx"],
        ),
        (
            "a.go",
            "package main\n// TODO: go\nvar s = \"TODO\"\n",
            &["a.go:2 TODO: go"],
        ),
        (
            "a.c",
            "/* FIXME: c */\nint x; // XXX: c line\n",
            &["a.c:1 FIXME: c", "a.c:2 XXX: c line"],
        ),
        ("a.cpp", "// TODO: cpp\n", &["a.cpp:1 TODO: cpp"]),
        (
            "a.sh",
            "echo hi # TODO: shell\necho 'TODO: no'\n# FIXME later\n",
            &["a.sh:1 TODO: shell", "a.sh:3 FIXME: later"],
        ),
        (
            "a.toml",
            "# TODO: toml\nname = \"TODO\"\n",
            &["a.toml:1 TODO: toml"],
        ),
        (
            "a.sql",
            "-- HACK: sql\nselect 'TODO';\n",
            &["a.sql:1 HACK: sql"],
        ),
        (
            "a.html",
            "<!-- TODO: html -->\n<p>TODO: text</p>\n",
            &["a.html:1 TODO: html"],
        ),
        ("Makefile", "# FIXME: make\n", &["Makefile:1 FIXME: make"]),
    ];

    #[tokio::test]
    async fn markers_are_found_only_in_comments_in_every_language() {
        for (path, source, want) in CASES {
            let f = Fixture::new(&[(path, source)]);
            let out = run(&f, json!({})).await.unwrap();
            let got: Vec<&str> = out.lines().filter(|l| l.starts_with(path)).collect();
            assert_eq!(got, *want, "{path}: {out}");
        }
    }

    #[tokio::test]
    async fn custom_markers_and_summary() {
        let f = Fixture::new(&[
            ("a.rs", "// TODO: a\n// NOTE: b\n// TODO: c\n"),
            ("notes.md", "TODO\n"),
            ("bin.rs", "// TODO\0"),
        ]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(
            out.starts_with("searched 1 file; 2 markers found\n"),
            "{out}"
        );
        assert!(out.contains("by marker: TODO 2\n"), "{out}");
        assert!(
            out.contains("files: 1 of other kinds not searched, 1 too large, binary or unreadable"),
            "{out}"
        );
        let out = run(&f, json!({"markers": ["NOTE"]})).await.unwrap();
        assert!(
            out.contains("1 marker found") && out.contains("a.rs:2 NOTE: b"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn blame_gives_author_and_age_and_sorts_oldest_first() {
        let mut t = TestRepo::new();
        t.commit(&[("b.rs", Some("// TODO: old\nfn b() {}\n"))], "first");
        t.commit(
            &[
                ("a.rs", Some("fn a() {}\n// FIXME(me): newer\n")),
                ("c.rs", Some("// HACK: edited\n")),
            ],
            "second",
        );
        t.fx.write("c.rs", b"// HACK: edited later\n");
        t.fx.write("d.rs", b"// TODO: untracked\n");
        t.fx.write("e.rs", b"// TODO: shifted\n");
        let out = run(&t.fx, json!({})).await.unwrap();
        let listed: Vec<&str> = out.lines().filter(|l| l.contains(".rs:")).collect();
        assert_eq!(listed.len(), 5, "{out}");
        assert!(
            listed[0].starts_with("b.rs:1 TODO: old  [Test Author, 2023-11-14, "),
            "{out}"
        );
        assert!(
            listed[1].starts_with("a.rs:2 FIXME(me): newer  [Test Author, 2023-11-14, "),
            "{out}"
        );
        // an edited line, an untracked file and a file outside HEAD have no author
        for l in &listed[2..] {
            assert!(!l.contains('['), "{out}");
        }
        assert!(
            out.contains("blame: 2 of 5 have an author; oldest first"),
            "{out}"
        );
        let out = run(&t.fx, json!({"blame": false})).await.unwrap();
        assert!(
            !out.contains("Test Author") && !out.contains("blame:"),
            "{out}"
        );
        assert!(
            out.find("a.rs:2").unwrap() < out.find("b.rs:1").unwrap(),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_file_whose_head_copy_is_too_large_is_not_blamed_and_says_so() {
        let mut t = TestRepo::new();
        let big = format!(
            "// TODO: old\n{}",
            "x\n".repeat(usize::try_from(MAX_SCAN_FILE_BYTES).unwrap())
        );
        t.commit(
            &[("big.rs", Some(&big)), ("ok.rs", Some("// TODO: fine\n"))],
            "first",
        );
        t.fx.write("big.rs", b"// TODO: old\n");
        let out = run(&t.fx, json!({})).await.unwrap();
        assert!(
            out.contains("blame: 1 of 2 have an author")
                && out.contains("1 file not blamed: HEAD's copy is over"),
            "{out}"
        );
        assert!(
            out.lines()
                .any(|l| l.starts_with("big.rs:1") && !l.contains('[')),
            "{out}"
        );
    }

    #[test]
    fn a_diff_past_its_deadline_maps_nothing() {
        let text: String = (0..2000).map(|i| format!("{i}\n")).collect();
        let other: String = (0..2000).map(|i| format!("{}\n", i * 7)).collect();
        assert!(map_to_old(&text, &other, Instant::now()).is_none());
    }

    #[test]
    fn work_tree_lines_map_to_the_head_lines_they_came_from() {
        // (head, work tree, [(work tree line, head line)])
        for (old, new, want) in [
            ("a\nb\n", "a\nb\n", vec![(1, 1), (2, 2)]),
            ("x\nx\na\n", "b\nx\nx\n", vec![(2, 1), (3, 2)]),
            ("a\nb\nc\n", "a\nB\nc\n", vec![(1, 1), (3, 3)]),
            ("a\r\nb\r\n", "a\nb\n", vec![(1, 1), (2, 2)]),
            ("a\n", "", vec![]),
        ] {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut got: Vec<(usize, usize)> = map_to_old(old, new, deadline)
                .unwrap()
                .into_iter()
                .collect();
            got.sort();
            assert_eq!(got, want, "{old:?} -> {new:?}");
        }
    }

    #[tokio::test]
    async fn identical_lines_are_not_blamed_on_each_other_when_lines_shifted() {
        let mut t = TestRepo::new();
        t.commit(&[("a.rs", Some("// TODO: fix\nfn a() {}\n"))], "first");
        t.commit(
            &[("a.rs", Some("// TODO: fix\n// TODO: fix\nfn a() {}\n"))],
            "second",
        );
        // a line goes in above: the second TODO now sits where a copy of it was at HEAD
        t.fx.write("a.rs", b"// new\n// TODO: fix\n// TODO: fix\nfn a() {}\n");
        let out = run(&t.fx, json!({})).await.unwrap();
        let listed: Vec<&str> = out.lines().filter(|l| l.contains(".rs:")).collect();
        assert_eq!(listed.len(), 2, "{out}");
        // both come from HEAD and have an author; the older one is listed first
        assert!(
            listed[0].starts_with("a.rs:2 ") && listed[0].contains("[Test Author"),
            "{out}"
        );
        assert!(
            listed[1].starts_with("a.rs:3 ") && listed[1].contains("[Test Author"),
            "{out}"
        );
        assert!(out.contains("blame: 2 of 2 have an author"), "{out}");
        // a line that is new, with the same text as an old one, gets no author
        t.fx.write(
            "a.rs",
            b"// TODO: fix\n// TODO: fix\nfn a() {}\n// TODO: fix\n",
        );
        let out = run(&t.fx, json!({})).await.unwrap();
        assert!(out.contains("blame: 2 of 3 have an author"), "{out}");
    }

    #[tokio::test]
    async fn a_repository_without_commits_has_no_blame() {
        let t = TestRepo::new();
        t.fx.write("a.rs", b"// TODO: x\n");
        let out = run(&t.fx, json!({})).await.unwrap();
        assert!(out.contains("blame: unavailable"), "{out}");
    }

    #[tokio::test]
    async fn empty_files_and_no_markers() {
        let f = Fixture::new(&[("a.rs", ""), ("b.py", "x = 1\n")]);
        let out = run(&f, json!({})).await.unwrap();
        assert_eq!(out, "searched 2 files; 0 markers found\n");
    }

    #[tokio::test]
    async fn without_a_repository_the_list_is_sorted_by_path_and_says_so() {
        let f = Fixture::new(&[
            ("b.rs", "// TODO: b\n"),
            ("a.rs", "// FIXME: a\n// TODO: a2\n"),
        ]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(
            out.contains("blame: unavailable (not a git repository with commits)"),
            "{out}"
        );
        let order: Vec<&str> = out.lines().filter(|l| l.contains(".rs:")).collect();
        assert_eq!(
            order,
            ["a.rs:1 FIXME: a", "a.rs:2 TODO: a2", "b.rs:1 TODO: b"]
        );
        let out = run(&f, json!({"blame": false})).await.unwrap();
        assert!(!out.contains("blame"), "{out}");
    }

    #[tokio::test]
    async fn truncation_path_globs_and_bad_input() {
        let many: String = (0..10).map(|i| format!("// TODO: n{i}\n")).collect();
        let f = Fixture::new(&[("a.rs", &many), ("b.py", "# TODO: py\n")]);
        let out = run(&f, json!({"max_results": 3, "blame": false}))
            .await
            .unwrap();
        assert_eq!(
            out.lines()
                .filter(|l| l.contains(": n") || l.contains("py"))
                .count(),
            3,
            "{out}"
        );
        assert!(
            out.contains("[8 more not shown; raise max_results or narrow path]"),
            "{out}"
        );
        let out = run(&f, json!({"path": "b.py"})).await.unwrap();
        assert!(out.contains("searched 1 file; 1 marker found"), "{out}");
        let out = run(&f, json!({"exclude": ["*.rs"]})).await.unwrap();
        assert!(out.contains("1 marker found"), "{out}");
        for (input, want) in [
            (json!({"markers": ["a b"]}), "must be a word"),
            (json!({"markers": [""]}), "must be a word"),
            (json!({"path": ".."}), "outside"),
            (json!({"bogus": 1}), "invalid input"),
        ] {
            let err = run(&f, input.clone()).await.unwrap_err().to_string();
            assert!(err.contains(want), "{input}: {err}");
        }
    }

    #[tokio::test]
    async fn denied_paths_are_hidden() {
        let mut f = Fixture::new(&[("a.rs", "// TODO: a\n"), ("secret/b.rs", "// TODO: b\n")]);
        f.deny(&["secret/**"]);
        let out = run(&f, json!({"blame": false})).await.unwrap();
        assert!(
            out.contains("1 marker found") && out.contains("hidden by permission rules"),
            "{out}"
        );
    }
}
