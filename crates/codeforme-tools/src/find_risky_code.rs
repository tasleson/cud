//! `find_risky_code`: an inventory of constructs that deserve a second look, found with
//! tree-sitter queries (the patterns are per-language data in `syntax::langs`).
//!
//! Rust: `unsafe` blocks, functions (also in traits), impls and traits, `unwrap_unchecked`;
//! `.unwrap()`, `.unwrap_err()`, `.expect(..)` and `.expect_err(..)`, also called as
//! `Option::unwrap(x)`; `panic!`, `todo!`, `unimplemented!` and `unreachable!`, also as
//! `std::panic!` or `core::panic!`. Python: bare `except:`, `eval`, `exec`, `os.system`,
//! `pickle.load(s)`, `subprocess` calls with `shell=True`. JavaScript and TypeScript: `eval`,
//! `new Function`, assignments to `innerHTML` or `outerHTML`, `document.write`, and in
//! JavaScript and TSX `dangerouslySetInnerHTML`. Go: `panic` and anything from the
//! `unsafe` package, as a call or a type, when the file imports it and no local name hides
//! it. C and C++: calls to `gets`, `strcpy`, `strcat`, `sprintf` and `vsprintf`.
//!
//! Test code is left out unless `include_tests` is set. Rust modules marked `#[cfg(test)]`
//! and functions marked `#[test]` (or `#[tokio::test]` and the like) are recognised in the
//! tree; for every language a file is a test file by its path (a `tests` or `test`
//! directory, `*_test.go`, `test_*.py`, `*.test.ts`, `*.spec.js`, ...).
//!
//! Limitations: the bodies of Rust macros are token trees, so an `unwrap()` inside
//! `println!(...)` is not seen; a call through another path (`my::unwrap(x)`) or a renamed
//! import is not matched, and `unsafe` imported under another name in Go is not seen.

use crate::limits::cap_output;
use crate::scan::{self, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS, push_timeout_note};
use crate::syntax::sources::collect_sources;
use crate::syntax::{self, LangSpec, risk_kinds};
use crate::walk::{Target, clamp_results};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput, clip, plural};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use tree_sitter::{Node, Query, QueryCursor, StreamingIterator};

/// Longest source line shown, in characters.
const LINE_CHARS: usize = 120;
/// The capture every risk pattern names the node to report with.
const CAPTURE: &str = "risk";
/// Directories whose files are tests.
const TEST_DIRS: [&str; 3] = ["tests", "test", "__tests__"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: Option<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    kinds: Vec<String>,
    #[serde(default)]
    include_tests: bool,
    max_results: Option<usize>,
}

/// One risky construct.
struct Finding {
    kind: &'static str,
    line: usize,
    column: usize,
    text: String,
}

#[derive(Default)]
struct Totals {
    files: usize,
    failed: usize,
    test_files: usize,
    test_findings: usize,
    syntax_errors: usize,
}

pub struct FindRiskyCode;

#[async_trait]
impl Tool for FindRiskyCode {
    fn name(&self) -> &str {
        "find_risky_code"
    }

    fn description(&self) -> &str {
        "Inventory risky constructs with tree-sitter queries. Rust: unsafe blocks, functions (also in traits), \
         impls and traits, unwrap_unchecked, .unwrap(), .unwrap_err(), .expect(..), .expect_err(..) (also as \
         Option::unwrap(x)), panic!, todo!, unimplemented!, unreachable! (also as std::panic!). Python: bare \
         `except:`, eval, exec, os.system, pickle.load/loads, subprocess with shell=True. JavaScript and \
         TypeScript: eval, new Function, innerHTML/outerHTML assignment, document.write (and \
         dangerouslySetInnerHTML in JavaScript and TSX). Go: panic and the unsafe package. C and C++: gets, strcpy, strcat, sprintf, vsprintf. \
         Test code is skipped (Rust #[cfg(test)] modules and #[test] functions, and any file under a \
         tests/test/__tests__ directory or named like *_test.go, test_*.py, *.test.ts, *.spec.js) unless \
         include_tests is set. Output starts with totals per kind, then per file (most findings first) its \
         counts and each location as `line:col kind source line`. Counts are complete; max_results bounds \
         the locations. Rust macro bodies are not analysed. Respects .gitignore. Runs in-process."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File or directory to scan, relative to the workspace root (default: the root)."},
                "include": {"type": "array", "items": {"type": "string"}, "description": "Only scan files matching these globs, e.g. [\"*.rs\"]. Gitignore-style, relative to `path`."},
                "exclude": {"type": "array", "items": {"type": "string"}, "description": "Skip files matching these globs."},
                "kinds": {"type": "array", "items": {"type": "string", "enum": risk_kinds()}, "description": "Only report these kinds (default: all)."},
                "include_tests": {"type": "boolean", "description": "Also report test code (default false)."},
                "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_MAX_RESULTS, "description": format!("Maximum locations to list (default {DEFAULT_MAX_RESULTS}); counts are always complete.")}
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        let known = risk_kinds();
        if let Some(bad) = input.kinds.iter().find(|k| !known.contains(&k.as_str())) {
            return Err(ToolError::InvalidInput(format!(
                "unknown kind `{bad}`; use one of {}",
                known.join(", ")
            )));
        }
        let limit = clamp_results(input.max_results, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS);
        let Target { root, base, vis } = Target::resolve(ctx, input.path.as_deref())?;
        let cancel = ctx.cancel.clone();
        scan::blocking("risk scan", move || {
            let sources = collect_sources(&base, &input.include, &input.exclude, &vis)?;
            sources.check_budget()?;
            let mut totals = Totals::default();
            let mut queries: BTreeMap<&str, Option<(Query, Vec<&'static str>)>> = BTreeMap::new();
            let mut by_file: BTreeMap<String, Vec<Finding>> = BTreeMap::new();
            let pass = sources.for_each(&root, &cancel, |path, spec, source, _| {
                if !input.include_tests && is_test_path(path) {
                    totals.test_files += 1;
                    return;
                }
                let query = queries
                    .entry(spec.name)
                    .or_insert_with(|| spec.risk_query().ok());
                let Some((query, kinds)) = query else {
                    totals.failed += 1;
                    return;
                };
                let Ok(tree) = syntax::parse(spec, source) else {
                    totals.failed += 1;
                    return;
                };
                totals.files += 1;
                totals.syntax_errors += usize::from(tree.root_node().has_error());
                let mut found = find(
                    spec,
                    query,
                    kinds,
                    &tree.root_node(),
                    source,
                    &input,
                    &mut totals,
                );
                found.sort_by_key(|f| (f.line, f.column));
                if !found.is_empty() {
                    by_file.insert(path.to_string(), found);
                }
            })?;
            let mut out = render(&by_file, &totals, input.include_tests, limit);
            push_timeout_note(&mut out, pass.timed_out);
            Ok(cap_output(out, "lower max_results or narrow path") + &vis.note())
        })
        .await
        .map(ToolOutput::text)
    }
}

/// The risky constructs of one parsed file; those in test code only counted in `totals`
/// unless `input` asks for them.
fn find(
    spec: &LangSpec,
    query: &Query,
    kinds: &[&'static str],
    root: &Node<'_>,
    source: &[u8],
    input: &Input,
    totals: &mut Totals,
) -> Vec<Finding> {
    let capture = query.capture_index_for_name(CAPTURE);
    let go_unsafe = spec.name == "Go" && imports_unsafe(root, source);
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, *root, source);
    let mut found = Vec::new();
    while let Some(m) = matches.next() {
        let kind = kinds[m.pattern_index];
        if !input.kinds.is_empty() && !input.kinds.iter().any(|k| k == kind) {
            continue;
        }
        let Some(node) = capture.and_then(|c| m.nodes_for_capture_index(c).next()) else {
            continue;
        };
        // the name `unsafe` is the package only when the file imports it and no local
        // declaration takes the name
        if spec.name == "Go" && kind == "unsafe" && !(go_unsafe && !declares_unsafe(node, source)) {
            continue;
        }
        if !input.include_tests && in_test_code(spec, node, source) {
            totals.test_findings += 1;
            continue;
        }
        let pos = node.start_position();
        found.push(Finding {
            kind,
            line: pos.row + 1,
            column: pos.column + 1,
            text: source_line(source, node.start_byte()),
        });
    }
    found
}

/// Does the Go file import the package `unsafe` under its own name?
fn imports_unsafe(root: &Node<'_>, source: &[u8]) -> bool {
    let mut stack = vec![*root];
    while let Some(node) = stack.pop() {
        if node.kind() == "import_spec" {
            let plain = node.child_by_field_name("name").is_none();
            let path = node
                .child_by_field_name("path")
                .map(|p| &source[p.byte_range()]);
            if plain && path == Some(b"\"unsafe\"") {
                return true;
            }
        } else {
            stack.extend(syntax::children(node).into_iter().map(|(c, _)| c));
        }
    }
    false
}

/// Does the Go function around `node` declare a variable, constant or parameter named
/// `unsafe`, so that the name there is not the package?
///
/// Known limitation: this is a syntactic approximation, not Go scope analysis. It looks
/// anywhere in the enclosing function, so a declaration that comes after the use, or in a
/// nested block the use is not in, still hides a real `unsafe.Pointer` use. A shadowing name
/// declared outside the function (package level, or a closure's outer function) is not seen,
/// so a use of that variable can be reported as the package.
fn declares_unsafe(node: Node<'_>, source: &[u8]) -> bool {
    let Some(function) = std::iter::successors(Some(node), |n| n.parent()).find(|n| {
        matches!(
            n.kind(),
            "function_declaration" | "method_declaration" | "func_literal"
        )
    }) else {
        return false;
    };
    let mut stack = vec![function];
    while let Some(n) = stack.pop() {
        if n.kind() == "identifier" && &source[n.byte_range()] == b"unsafe" {
            let list = n.parent().filter(|p| p.kind() == "expression_list");
            let owner = list.unwrap_or(n).parent();
            let declares = owner.is_some_and(|o| match o.kind() {
                "short_var_declaration" | "range_clause" => {
                    o.child_by_field_name("left").map(|l| l.id()) == Some(list.unwrap_or(n).id())
                }
                "var_spec"
                | "const_spec"
                | "parameter_declaration"
                | "variadic_parameter_declaration" => n.parent().is_some_and(|p| p.id() == o.id()),
                _ => false,
            });
            if declares {
                return true;
            }
        }
        stack.extend(syntax::children(n).into_iter().map(|(c, _)| c));
    }
    false
}

/// The trimmed text of the line holding `byte`.
fn source_line(source: &[u8], byte: usize) -> String {
    let start = source[..byte]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    let end = source[byte..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(source.len(), |i| byte + i);
    clip(
        String::from_utf8_lossy(&source[start..end]).trim(),
        LINE_CHARS,
    )
}

/// Is a workspace-relative path a test file?
fn is_test_path(path: &str) -> bool {
    let mut parts: Vec<&str> = path.split('/').collect();
    let file = parts.pop().unwrap_or("");
    if parts.iter().any(|p| TEST_DIRS.contains(p)) {
        return true;
    }
    let (stem, ext) = file.rsplit_once('.').unwrap_or((file, ""));
    stem.ends_with("_test")
        || (stem.starts_with("test_") && ext == "py")
        || stem == "conftest"
        || stem.ends_with(".test")
        || stem.ends_with(".spec")
}

/// Is `node` inside Rust code marked as a test? Other languages are judged by path only.
fn in_test_code(spec: &LangSpec, node: Node<'_>, source: &[u8]) -> bool {
    if spec.name != "Rust" {
        return false;
    }
    std::iter::successors(Some(node), |n| n.parent())
        .any(|n| matches!(n.kind(), "function_item" | "mod_item") && has_test_attribute(n, source))
}

/// Do the attributes directly above `item` mark it as test code?
fn has_test_attribute(item: Node<'_>, source: &[u8]) -> bool {
    let mut prev = item.prev_sibling();
    while let Some(p) = prev {
        match p.kind() {
            "attribute_item"
                if is_test_attribute(&String::from_utf8_lossy(&source[p.byte_range()])) =>
            {
                return true;
            }
            "attribute_item" | "line_comment" | "block_comment" => {}
            _ => return false,
        }
        prev = p.prev_sibling();
    }
    false
}

/// `#[test]`, `#[tokio::test(..)]`, `#[bench]`, `#[cfg(test)]`, `#[cfg(all(test, ..))]`, but
/// not `#[cfg(not(test))]`.
fn is_test_attribute(attr: &str) -> bool {
    let inner = attr
        .trim()
        .trim_start_matches("#!")
        .trim_start_matches('#')
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim();
    let head = inner.split('(').next().unwrap_or("").trim();
    if head == "test" || head == "bench" || head.ends_with("::test") {
        return true;
    }
    let words: Vec<&str> = inner
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .collect();
    head == "cfg" && words.contains(&"test") && !words.contains(&"not")
}

fn render(
    by_file: &BTreeMap<String, Vec<Finding>>,
    totals: &Totals,
    tests_included: bool,
    limit: usize,
) -> String {
    let count = |kind: &str, fs: &[Finding]| fs.iter().filter(|f| f.kind == kind).count();
    let all: usize = by_file.values().map(Vec::len).sum();
    let mut out = format!(
        "scanned {} file{}; {all} risky construct{} found\n",
        totals.files,
        plural(totals.files),
        plural(all),
    );
    let mut skipped = Vec::new();
    if totals.test_files > 0 {
        skipped.push(format!(
            "{} test file{}",
            totals.test_files,
            plural(totals.test_files)
        ));
    }
    if totals.test_findings > 0 {
        skipped.push(format!(
            "{} construct{} in test code",
            totals.test_findings,
            plural(totals.test_findings)
        ));
    }
    if !skipped.is_empty() && !tests_included {
        let _ = writeln!(
            out,
            "skipped: {} (set include_tests to see them)",
            skipped.join(", ")
        );
    }
    if totals.failed > 0 {
        let _ = writeln!(out, "files: {} not parsed in time", totals.failed);
    }
    if totals.syntax_errors > 0 {
        let _ = writeln!(
            out,
            "files: {} with syntax errors, scanned anyway",
            totals.syntax_errors
        );
    }
    if all == 0 {
        return out;
    }
    let kinds: Vec<String> = risk_kinds()
        .into_iter()
        .map(|k| (k, by_file.values().map(|fs| count(k, fs)).sum::<usize>()))
        .filter(|(_, n)| *n > 0)
        .map(|(k, n)| format!("{k} {n}"))
        .collect();
    let _ = writeln!(out, "by kind: {}", kinds.join(", "));
    let mut files: Vec<(&String, &Vec<Finding>)> = by_file.iter().collect();
    files.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(b.0)));
    let mut left = limit;
    for (path, findings) in files {
        if left == 0 {
            break;
        }
        let per_kind: Vec<String> = risk_kinds()
            .into_iter()
            .map(|k| (k, count(k, findings)))
            .filter(|(_, n)| *n > 0)
            .map(|(k, n)| format!("{k} {n}"))
            .collect();
        let _ = writeln!(out, "{path} ({}: {})", findings.len(), per_kind.join(", "));
        for f in findings.iter().take(left) {
            let _ = writeln!(out, "  {}:{} {} {}", f.line, f.column, f.kind, f.text);
        }
        left = left.saturating_sub(findings.len());
    }
    if all > limit {
        let _ = writeln!(
            out,
            "[{} more locations not shown; raise max_results or narrow path]",
            all - limit
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::LANGS;
    use crate::testutil::Fixture;

    async fn run(f: &Fixture, input: Value) -> Result<String, ToolError> {
        f.run(&FindRiskyCode, input).await
    }

    #[test]
    fn every_risk_query_compiles_and_names_its_capture() {
        for spec in LANGS {
            let (query, kinds) = spec.risk_query().unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(kinds.len(), query.pattern_count(), "{}", spec.name);
            assert!(
                query.capture_index_for_name(CAPTURE).is_some(),
                "{}",
                spec.name
            );
        }
    }

    /// Source in each language and the `line:col kind` entries it must produce.
    const CASES: &[(&str, &str, &[&str])] = &[
        (
            "a.rs",
            "unsafe fn f() {}\nstruct S;\nunsafe impl Send for S {}\nunsafe trait T {}\nfn g(o: Option<u8>) {\n    unsafe { f() };\n    o.unwrap();\n    o.expect(\"x\");\n    o.unwrap_or(1);\n    panic!(\"p\");\n    todo!();\n    unimplemented!();\n    unreachable!();\n}\n",
            &[
                "1:1 unsafe",
                "3:1 unsafe",
                "4:1 unsafe",
                "6:5 unsafe",
                "7:7 unwrap",
                "8:7 expect",
                "10:5 panic",
                "11:5 todo",
                "12:5 unimplemented",
                "13:5 unreachable",
            ],
        ),
        (
            "more.rs",
            "trait T {\n    unsafe fn raw(&self);\n    fn ok(&self);\n}\nfn g(o: Option<u8>, r: Result<u8, u8>) {\n    unsafe { o.unwrap_unchecked() };\n    r.unwrap_err();\n    r.expect_err(\"x\");\n    Option::unwrap(o);\n    Result::expect(r, \"x\");\n    Option::unwrap_unchecked(o);\n    Vec::unwrap(o);\n    std::panic!(\"p\");\n    core::todo!();\n    std::unimplemented!();\n    core::unreachable!();\n    other::panic!();\n}\n",
            &[
                "2:5 unsafe",
                "6:5 unsafe",
                "6:16 unsafe",
                "7:7 unwrap",
                "8:7 expect",
                "9:13 unwrap",
                "10:13 expect",
                "11:13 unsafe",
                "13:10 panic",
                "14:11 todo",
                "15:10 unimplemented",
                "16:11 unreachable",
            ],
        ),
        (
            "more.py",
            "import os, subprocess, pickle\nos.system(\"ls\")\npickle.loads(b\"\")\npickle.load(f)\nsubprocess.run(\"ls\", shell=True)\nsubprocess.Popen(c, shell=True)\nsubprocess.run([\"ls\"], shell=False)\nsubprocess.run([\"ls\"])\nother.system(\"x\")\njson.loads(\"1\")\n",
            &[
                "2:4 os-system",
                "3:8 pickle",
                "4:8 pickle",
                "5:1 shell-true",
                "6:1 shell-true",
            ],
        ),
        (
            "more.js",
            "document.write(\"x\");\ndocument.writeln(y);\nwindow.write(1);\nconst a = <div dangerouslySetInnerHTML={h} />;\nconst b = <div className=\"c\" />;\n",
            &[
                "1:10 document-write",
                "2:10 document-write",
                "4:16 inner-html",
            ],
        ),
        (
            "more.tsx",
            "const a = <div dangerouslySetInnerHTML={h} />;\ndocument.write(1);\n",
            &["1:16 inner-html", "2:10 document-write"],
        ),
        ("more.ts", "document.write(1);\n", &["1:10 document-write"]),
        (
            "more.go",
            "package main\nimport \"unsafe\"\nfunc f(p unsafe.Pointer) unsafe.Pointer {\n\tvar q unsafe.Pointer\n\treturn unsafe.Pointer(uintptr(q))\n}\nfunc g() {\n\tunsafe := cfg()\n\t_ = unsafe.Field\n}\nfunc h(unsafe int) int { return unsafe.x }\nfunc k() {\n\tfor unsafe := range xs {\n\t\t_ = unsafe.y\n\t}\n}\n",
            &["3:10 unsafe", "3:26 unsafe", "4:8 unsafe", "5:9 unsafe"],
        ),
        (
            "local.go",
            "package main\nfunc g() {\n\tunsafe := cfg()\n\t_ = unsafe.Field\n}\n",
            &[],
        ),
        (
            "a.py",
            "try:\n    pass\nexcept:\n    pass\ntry:\n    pass\nexcept ValueError:\n    pass\neval(\"1\")\nexec(\"x\")\n",
            &["3:1 bare-except", "9:1 eval", "10:1 exec"],
        ),
        (
            "a.js",
            "eval(\"1\");\nconst f = new Function(\"a\", \"return a\");\nel.innerHTML = x;\nel.textContent = x;\n",
            &["1:1 eval", "2:15 new-function", "3:4 inner-html"],
        ),
        ("a.ts", "eval(code);\n", &["1:1 eval"]),
        ("a.tsx", "const x = eval(code);\n", &["1:11 eval"]),
        (
            "a.go",
            "package main\nimport \"unsafe\"\nfunc f() {\n\tpanic(\"x\")\n\t_ = unsafe.Pointer(nil)\n}\n",
            &["4:2 panic", "5:6 unsafe"],
        ),
        (
            "a.c",
            "void f(char *d, char *s) {\n  strcpy(d, s);\n  gets(d);\n  strncpy(d, s, 1);\n}\n",
            &["2:3 unsafe-call", "3:3 unsafe-call"],
        ),
        (
            "a.cpp",
            "void f(char *d) { sprintf(d, \"x\"); }\n",
            &["1:19 unsafe-call"],
        ),
    ];

    #[tokio::test]
    async fn finds_the_documented_constructs_in_every_language() {
        for (path, source, want) in CASES {
            let f = Fixture::new(&[(path, source)]);
            let out = run(&f, json!({})).await.unwrap();
            let got: Vec<String> = out
                .lines()
                .filter(|l| l.starts_with("  "))
                .map(|l| l.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
                .collect();
            assert_eq!(got, *want, "{path}: {out}");
        }
    }

    #[tokio::test]
    async fn summary_counts_per_kind_and_per_file() {
        let f = Fixture::new(&[
            (
                "src/a.rs",
                "fn a(o: Option<u8>) { o.unwrap(); o.unwrap(); panic!(); }\n",
            ),
            ("src/b.rs", "fn b(o: Option<u8>) { o.expect(\"x\"); }\n"),
            ("src/c.rs", "fn c() {}\n"),
        ]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(
            out.starts_with("scanned 3 files; 4 risky constructs found\n"),
            "{out}"
        );
        assert!(
            out.contains("by kind: unwrap 2, expect 1, panic 1\n"),
            "{out}"
        );
        assert!(out.contains("src/a.rs (3: unwrap 2, panic 1)\n"), "{out}");
        assert!(
            out.find("src/a.rs").unwrap() < out.find("src/b.rs").unwrap(),
            "{out}"
        );
        let out = run(&f, json!({"kinds": ["expect"]})).await.unwrap();
        assert!(
            out.contains("1 risky construct found") && !out.contains("src/a.rs"),
            "{out}"
        );
    }

    const WITH_TESTS: &str = "fn lib(o: Option<u8>) { o.unwrap(); }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { Some(1).unwrap(); }\n    fn helper() { None::<u8>.unwrap(); }\n}\n#[test]\nfn top_level() { Some(1).unwrap(); }\n#[tokio::test(flavor = \"x\")]\n/// doc\nasync fn a() { Some(1).unwrap(); }\n#[cfg(not(test))]\nfn real() { Some(1).unwrap(); }\n";

    #[tokio::test]
    async fn test_code_is_skipped_unless_asked_for() {
        let f = Fixture::new(&[
            ("src/lib.rs", WITH_TESTS),
            ("tests/it.rs", "fn x() { Some(1).unwrap(); }\n"),
            ("web/a.test.ts", "eval(1);\n"),
            ("test_a.py", "eval(1)\n"),
        ]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(
            out.contains("scanned 1 file; 2 risky constructs found"),
            "{out}"
        );
        assert!(
            out.contains("  1:27 unwrap") && out.contains("  14:21 unwrap"),
            "{out}"
        );
        assert!(
            out.contains("skipped: 3 test files, 4 constructs in test code (set include_tests"),
            "{out}"
        );
        let out = run(&f, json!({"include_tests": true})).await.unwrap();
        assert!(
            out.contains("scanned 4 files; 9 risky constructs found"),
            "{out}"
        );
        assert!(!out.contains("skipped:"), "{out}");
    }

    #[test]
    fn test_paths_and_attributes_are_recognised() {
        for (path, want) in [
            ("tests/a.rs", true),
            ("crates/x/tests/a/b.rs", true),
            ("src/test/a.java", true),
            ("src/__tests__/a.js", true),
            ("pkg/a_test.go", true),
            ("test_a.py", true),
            ("pkg/conftest.py", true),
            ("a.test.ts", true),
            ("a.spec.js", true),
            ("src/lib.rs", false),
            ("src/testing.rs", false),
            ("src/contest.py", false),
            ("src/latest.rs", false),
        ] {
            assert_eq!(is_test_path(path), want, "{path}");
        }
        for (attr, want) in [
            ("#[test]", true),
            ("#[tokio::test]", true),
            ("#[tokio::test(flavor = \"multi_thread\")]", true),
            ("#[bench]", true),
            ("#[cfg(test)]", true),
            ("#[cfg(all(test, unix))]", true),
            ("#[cfg(not(test))]", false),
            ("#[cfg(unix)]", false),
            ("#[derive(Debug)]", false),
            ("#[inline]", false),
        ] {
            assert_eq!(is_test_attribute(attr), want, "{attr}");
        }
    }

    #[tokio::test]
    async fn clean_empty_unsupported_and_binary_files() {
        let f = Fixture::new(&[
            ("a.rs", ""),
            ("b.rs", "fn ok() {}\n"),
            ("notes.md", "unwrap()\n"),
        ]);
        f.write("bin.rs", b"fn a() { x.unwrap() }\0");
        let out = run(&f, json!({})).await.unwrap();
        assert_eq!(out, "scanned 2 files; 0 risky constructs found\n");
    }

    #[tokio::test]
    async fn locations_are_bounded_but_counts_are_not() {
        let many: String = (0..30)
            .map(|_| "fn f(o: Option<u8>) { o.unwrap(); }\n".to_string())
            .collect();
        let f = Fixture::new(&[("a.rs", &many)]);
        let out = run(&f, json!({"max_results": 5})).await.unwrap();
        assert!(
            out.contains("30 risky constructs found") && out.contains("a.rs (30: unwrap 30)"),
            "{out}"
        );
        assert_eq!(
            out.lines().filter(|l| l.starts_with("  ")).count(),
            5,
            "{out}"
        );
        assert!(out.contains("[25 more locations not shown"), "{out}");
    }

    #[tokio::test]
    async fn bad_input_and_denied_paths() {
        let mut f = Fixture::new(&[
            ("a.rs", "fn f(o: Option<u8>) { o.unwrap(); }\n"),
            ("secret/b.rs", "fn f(o: Option<u8>) { o.unwrap(); }\n"),
        ]);
        for (input, want) in [
            (
                json!({"kinds": ["nope"]}),
                "unknown kind `nope`; use one of unsafe",
            ),
            (json!({"path": ".."}), "outside"),
            (json!({"bogus": 1}), "invalid input"),
        ] {
            let err = run(&f, input.clone()).await.unwrap_err().to_string();
            assert!(err.contains(want), "{input}: {err}");
        }
        f.deny(&["secret/**"]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(
            out.contains("1 risky construct found") && out.contains("hidden by permission rules"),
            "{out}"
        );
    }
}
