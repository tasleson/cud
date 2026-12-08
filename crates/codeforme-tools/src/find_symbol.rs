//! `find_symbol`: where something is defined, by name, across the workspace. The definitions
//! come from the same tree-sitter pass as `outline`; there is no index, every call walks the
//! files and parses those that mention the name.

use crate::limits::cap_output;
use crate::syntax::sources::{TIME_BUDGET, collect_sources};
use crate::syntax::{self, DefKind, Definition};
use crate::walk::{Target, clamp_results};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput, plural};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt::Write as _;

pub const DEFAULT_MAX_RESULTS: usize = 50;
pub const MAX_MAX_RESULTS: usize = 500;

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum MatchMode {
    /// The whole name.
    #[default]
    Exact,
    /// Anywhere in the name.
    Substring,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    name: String,
    #[serde(rename = "match", default)]
    mode: MatchMode,
    ignore_case: Option<bool>,
    kind: Option<String>,
    path: Option<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    max_results: Option<usize>,
}

/// A request with its defaults filled in and its name made ready for comparing.
struct Query {
    /// Lower case when `ignore_case`.
    name: String,
    mode: MatchMode,
    ignore_case: bool,
    kind: Option<DefKind>,
}

impl Query {
    fn new(input: &Input) -> Result<Query, ToolError> {
        let name = input.name.trim();
        if name.is_empty() {
            return Err(ToolError::InvalidInput("name must not be empty".into()));
        }
        let kind = input
            .kind
            .as_deref()
            .map(|k| {
                DefKind::from_label(k).ok_or_else(|| {
                    ToolError::InvalidInput(format!(
                        "unknown kind `{k}`; use one of {}",
                        kind_labels()
                    ))
                })
            })
            .transpose()?;
        // a substring search is for guessing, so it forgives case unless told not to
        let ignore_case = input
            .ignore_case
            .unwrap_or(input.mode == MatchMode::Substring);
        Ok(Query {
            name: fold(name, ignore_case),
            mode: input.mode,
            ignore_case,
            kind,
        })
    }

    /// How well `def` matches: 0 is the best; `None` is no match.
    fn rank(&self, def: &Definition) -> Option<u8> {
        if self.kind.is_some_and(|k| k != def.kind) {
            return None;
        }
        let name = fold(&def.name, self.ignore_case);
        match self.mode {
            MatchMode::Exact => (name == self.name).then_some(0),
            MatchMode::Substring if name == self.name => Some(0),
            MatchMode::Substring if name.starts_with(&self.name) => Some(1),
            MatchMode::Substring => name.contains(&self.name).then_some(2),
        }
    }

    /// Can `source` possibly define something that matches? Spares parsing the rest.
    fn mentioned_in(&self, source: &[u8]) -> bool {
        let text = String::from_utf8_lossy(source);
        if self.ignore_case {
            text.to_lowercase().contains(&self.name)
        } else {
            text.contains(&self.name)
        }
    }
}

fn fold(s: &str, ignore_case: bool) -> String {
    if ignore_case {
        s.to_lowercase()
    } else {
        s.to_string()
    }
}

fn kind_labels() -> String {
    DefKind::ALL.map(DefKind::label).join(", ")
}

/// A definition that matched, with where it is.
struct Hit {
    rank: u8,
    path: String,
    def: Definition,
}

pub struct FindSymbol;

#[async_trait]
impl Tool for FindSymbol {
    fn name(&self) -> &str {
        "find_symbol"
    }

    fn description(&self) -> &str {
        "Find where a function, method, type, constant or module is defined, by name, across the \
         workspace, using tree-sitter (no index, every call parses the files that mention the name). \
         Matches definitions only, not uses: use grep for those. `match` is `exact` (default, the whole \
         name, case-sensitive) or `substring` (anywhere in the name, case-insensitive); `ignore_case` \
         overrides the case rule. `kind` narrows to one of function, method, struct, class, enum, trait, \
         interface, impl, module, const, type, macro. Output is one line per definition, best match \
         first: `path:line kind name (in scope) signature`. Supports Rust, Python, JavaScript, \
         TypeScript (and TSX), Go, C and C++ by file extension. Respects .gitignore. Runs in-process."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "The name to look for."},
                "match": {"type": "string", "enum": ["exact", "substring"], "description": "`exact` (default) or `substring`."},
                "ignore_case": {"type": "boolean", "description": "Compare case-insensitively (default: false for exact, true for substring)."},
                "kind": {"type": "string", "enum": DefKind::ALL.map(DefKind::label), "description": "Only definitions of this kind."},
                "path": {"type": "string", "description": "File or directory to search, relative to the workspace root (default: the root)."},
                "include": {"type": "array", "items": {"type": "string"}, "description": "Only search files matching these globs, e.g. [\"*.rs\"]. Gitignore-style, relative to `path`."},
                "exclude": {"type": "array", "items": {"type": "string"}, "description": "Skip files matching these globs, e.g. [\"**/tests/**\"]."},
                "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_MAX_RESULTS, "description": format!("Maximum definitions to list (default {DEFAULT_MAX_RESULTS}).")}
            },
            "required": ["name"],
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        let query = Query::new(&input)?;
        let limit = clamp_results(input.max_results, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS);
        let Target { root, base, vis } = Target::resolve(ctx, input.path.as_deref())?;
        tokio::task::spawn_blocking(move || {
            let sources = collect_sources(&base, &input.include, &input.exclude, &vis)?;
            sources.check_budget()?;
            let mut hits = Vec::new();
            let pass = sources.for_each(&root, |path, spec, source, _| {
                if !query.mentioned_in(source) {
                    return;
                }
                let Ok(tree) = syntax::parse(spec, source) else {
                    return;
                };
                for def in syntax::definitions(&tree, spec, source) {
                    if let Some(rank) = query.rank(&def) {
                        hits.push(Hit {
                            rank,
                            path: path.to_string(),
                            def,
                        });
                    }
                }
            });
            hits.sort_by(|a, b| (a.rank, &a.path, a.def.line).cmp(&(b.rank, &b.path, b.def.line)));
            let mut out = render(&hits, sources.files.len(), limit);
            if sources.unsupported > 0 {
                let _ = writeln!(
                    out,
                    "({} file{} in other languages not searched)",
                    sources.unsupported,
                    plural(sources.unsupported)
                );
            }
            if pass.timed_out {
                let _ = writeln!(
                    out,
                    "[stopped after {}s; narrow path or use include/exclude]",
                    TIME_BUDGET.as_secs()
                );
            }
            Ok(cap_output(out, "lower max_results or narrow path") + &vis.note())
        })
        .await
        .map_err(|e| ToolError::Failed(format!("symbol search task failed: {e}")))?
        .map(ToolOutput::text)
    }
}

fn render(hits: &[Hit], files: usize, limit: usize) -> String {
    let mut out = format!(
        "searched {files} file{}; {} definition{} found\n",
        plural(files),
        hits.len(),
        plural(hits.len())
    );
    for h in hits.iter().take(limit) {
        let d = &h.def;
        let scope = d
            .scope
            .as_ref()
            .map_or(String::new(), |s| format!(" (in {s})"));
        let _ = writeln!(
            out,
            "{}:{} {} {}{scope} {}",
            h.path,
            d.line,
            d.kind.label(),
            d.name,
            d.signature
        );
    }
    if hits.len() > limit {
        let _ = writeln!(
            out,
            "[{} more not shown; raise max_results or narrow path]",
            hits.len() - limit
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;

    async fn run(f: &Fixture, input: Value) -> Result<String, ToolError> {
        f.run(&FindSymbol, input).await
    }

    /// The same name defined in every supported language, and the line that must be found.
    const LANGUAGES: &[(&str, &str, &str)] = &[
        (
            "a.rs",
            "pub fn target(a: u8) {}\n",
            "a.rs:1 function target pub fn target(a: u8)",
        ),
        (
            "a.py",
            "class K:\n    def target(self): pass\n",
            "a.py:2 method target (in K) def target(self):",
        ),
        (
            "a.js",
            "const target = () => 1;\n",
            "a.js:1 function target const target = () =>",
        ),
        (
            "a.ts",
            "interface target {}\n",
            "a.ts:1 interface target interface target",
        ),
        (
            "a.tsx",
            "function target() { return <a/>; }\n",
            "a.tsx:1 function target function target()",
        ),
        (
            "a.go",
            "func (s S) target() {}\n",
            "a.go:1 method target (in S) func (s S) target()",
        ),
        (
            "a.c",
            "int target(void) { return 1; }\n",
            "a.c:1 function target int target(void)",
        ),
        (
            "a.cpp",
            "namespace n { struct target { int a; }; }\n",
            "a.cpp:1 struct target (in n) struct target",
        ),
    ];

    #[tokio::test]
    async fn finds_definitions_in_every_language() {
        let owned: Vec<(&str, &str)> = LANGUAGES.iter().map(|(p, c, _)| (*p, *c)).collect();
        let f = Fixture::new(&owned);
        let out = run(&f, json!({"name": "target"})).await.unwrap();
        assert!(
            out.starts_with("searched 8 files; 8 definitions found\n"),
            "{out}"
        );
        for (_, _, want) in LANGUAGES {
            assert!(out.contains(want), "{want}: {out}");
        }
    }

    fn fixture() -> Fixture {
        Fixture::new(&[
            (
                "src/a.rs",
                "fn parse() {}\nfn parse_all() {}\nfn Parser() {}\nstruct Reparse;\nfn unrelated() { parse(); }\n",
            ),
            ("src/b.py", "def parse(): pass\nclass Parse: pass\n"),
            ("notes.txt", "parse\n"),
            (".gitignore", "ignored/\n"),
            ("ignored/c.rs", "fn parse() {}\n"),
        ])
    }

    #[tokio::test]
    async fn exact_is_case_sensitive_and_ignores_uses_and_ignored_files() {
        let out = run(&fixture(), json!({"name": "parse"})).await.unwrap();
        assert!(out.contains("2 definitions found"), "{out}");
        assert!(
            out.contains("src/a.rs:1 function parse fn parse()"),
            "{out}"
        );
        assert!(
            out.contains("src/b.py:1 function parse def parse():"),
            "{out}"
        );
        assert!(
            !out.contains("ignored/") && !out.contains("Parse "),
            "{out}"
        );
        assert!(
            out.contains("(1 file in other languages not searched)"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn substring_ranks_exact_then_prefix_then_inside() {
        let out = run(&fixture(), json!({"name": "parse", "match": "substring"}))
            .await
            .unwrap();
        let order: Vec<&str> = out
            .lines()
            .skip(1)
            .filter(|l| l.contains(':'))
            .map(|l| l.split_whitespace().nth(2).unwrap())
            .collect();
        assert_eq!(
            order,
            ["parse", "parse", "Parse", "parse_all", "Parser", "Reparse"]
        );
    }

    #[tokio::test]
    async fn case_rule_can_be_overridden() {
        let f = fixture();
        let out = run(&f, json!({"name": "PARSE", "ignore_case": true}))
            .await
            .unwrap();
        assert!(
            out.contains("function parse") && out.contains("class Parse"),
            "{out}"
        );
        let out = run(
            &f,
            json!({"name": "parse", "match": "substring", "ignore_case": false}),
        )
        .await
        .unwrap();
        assert!(!out.contains("Parser") && out.contains("Reparse"), "{out}");
    }

    #[tokio::test]
    async fn kind_path_and_globs_narrow_the_search() {
        let f = fixture();
        let out = run(
            &f,
            json!({"name": "parse", "match": "substring", "kind": "class"}),
        )
        .await
        .unwrap();
        assert!(
            out.contains("1 definition found") && out.contains("class Parse"),
            "{out}"
        );
        let out = run(&f, json!({"name": "parse", "path": "src/b.py"}))
            .await
            .unwrap();
        assert!(out.contains("searched 1 file; 1 definition found"), "{out}");
        let out = run(&f, json!({"name": "parse", "include": ["*.rs"]}))
            .await
            .unwrap();
        assert!(
            out.contains("1 definition found") && out.contains("a.rs"),
            "{out}"
        );
        let out = run(&f, json!({"name": "parse", "exclude": ["*.rs"]}))
            .await
            .unwrap();
        assert!(
            out.contains("1 definition found") && out.contains("b.py"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn nothing_found_and_truncation() {
        let f = fixture();
        let out = run(&f, json!({"name": "zzz"})).await.unwrap();
        assert!(
            out.starts_with("searched 2 files; 0 definitions found"),
            "{out}"
        );
        let out = run(
            &f,
            json!({"name": "a", "match": "substring", "max_results": 2}),
        )
        .await
        .unwrap();
        assert_eq!(
            out.lines().filter(|l| l.contains("src/")).count(),
            2,
            "{out}"
        );
        assert!(out.contains("more not shown; raise max_results"), "{out}");
    }

    #[tokio::test]
    async fn bad_input_is_refused() {
        let f = fixture();
        for (input, want) in [
            (json!({"name": "  "}), "name must not be empty"),
            (
                json!({"name": "x", "kind": "widget"}),
                "unknown kind `widget`; use one of function",
            ),
            (json!({"name": "x", "match": "regex"}), "invalid input"),
            (json!({"name": "x", "path": ".."}), "outside"),
            (json!({"name": "x", "path": "nope"}), "no such file"),
            (json!({}), "invalid input"),
        ] {
            let err = run(&f, input.clone()).await.unwrap_err().to_string();
            assert!(err.contains(want), "{input}: {err}");
        }
    }

    #[tokio::test]
    async fn denied_paths_are_hidden() {
        let mut f = fixture();
        f.deny(&["src/b.py"]);
        let out = run(&f, json!({"name": "parse"})).await.unwrap();
        assert!(
            out.contains("1 definition found") && !out.contains("b.py:"),
            "{out}"
        );
        assert!(out.contains("hidden by permission rules"), "{out}");
    }

    #[tokio::test]
    async fn binary_and_empty_files_are_skipped() {
        let f = Fixture::new(&[("empty.rs", ""), ("ok.rs", "fn x() {}\n")]);
        f.write("bin.rs", b"fn x() {}\0");
        let out = run(&f, json!({"name": "x"})).await.unwrap();
        assert!(
            out.contains("1 definition found") && out.contains("ok.rs:1"),
            "{out}"
        );
    }
}
