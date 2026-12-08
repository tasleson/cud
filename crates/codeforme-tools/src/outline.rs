//! `outline`: the definitions in a file, nested, from its tree-sitter syntax tree. A map of
//! a file to read before reading it, so a long file does not have to be read to find its
//! parts.

use crate::limits::cap_output;
use crate::syntax::{self, Definition, LANGS, lang_for_path};
use crate::walk::{Target, clamp_results, is_scannable, shown};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput, plural};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt::Write as _;

pub const DEFAULT_MAX_RESULTS: usize = 500;
pub const MAX_MAX_RESULTS: usize = 5000;
/// Most files one call outlines.
const MAX_PATHS: usize = 20;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    max_results: Option<usize>,
}

impl Input {
    /// `path` and `paths` together, in the order given.
    fn requested(&self) -> Result<Vec<&str>, ToolError> {
        let all: Vec<&str> = self
            .path
            .iter()
            .chain(&self.paths)
            .map(String::as_str)
            .collect();
        if all.is_empty() {
            return Err(ToolError::InvalidInput(
                "give `path` or `paths` (the files to outline)".into(),
            ));
        }
        if all.len() > MAX_PATHS {
            return Err(ToolError::InvalidInput(format!(
                "at most {MAX_PATHS} files per call, got {}",
                all.len()
            )));
        }
        Ok(all)
    }
}

pub struct Outline;

#[async_trait]
impl Tool for Outline {
    fn name(&self) -> &str {
        "outline"
    }

    fn description(&self) -> &str {
        "Show the structure of source files with tree-sitter: functions, methods, structs, classes, \
         enums, traits, interfaces, impls, modules, constants, type aliases and macros, nested the way \
         they are in the file. One line per definition, indented by nesting: `start-end kind signature`, \
         where the signature is the declaration up to its body. Use it to find your way around a file \
         before reading it, then read_file with offset and limit. Supports Rust, Python, JavaScript, \
         TypeScript (and TSX), Go, C and C++ by file extension; other files are reported as unsupported. \
         Takes one `path` or several in `paths` (at most 20); a directory is refused, use find_symbol \
         or list_dir. Locals (constants and function-valued variables inside a function) and closures \
         are left out. Runs in-process."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File to outline, relative to the workspace root."},
                "paths": {"type": "array", "items": {"type": "string"}, "maxItems": MAX_PATHS, "description": "More files to outline."},
                "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_MAX_RESULTS, "description": format!("Maximum definitions to list over all files (default {DEFAULT_MAX_RESULTS}).")}
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        let requested: Vec<String> = input.requested()?.into_iter().map(String::from).collect();
        let limit = clamp_results(input.max_results, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS);
        let ctx = ctx.clone();
        tokio::task::spawn_blocking(move || outline_files(&ctx, &requested, limit))
            .await
            .map_err(|e| ToolError::Failed(format!("outline task failed: {e}")))?
            .map(ToolOutput::text)
    }
}

fn outline_files(
    ctx: &ToolContext,
    requested: &[String],
    limit: usize,
) -> Result<String, ToolError> {
    let mut out = String::new();
    let mut left = limit;
    let (mut outlined, mut unsupported) = (0, Vec::new());
    for request in requested {
        if ctx.cancel.is_cancelled() {
            return Err(crate::scan::cancelled());
        }
        let Target { root, base, .. } = Target::resolve(ctx, Some(request))?;
        let name = shown(&root, &base);
        if base.is_dir() {
            return Err(ToolError::InvalidInput(format!(
                "`{request}` is a directory; outline takes files (use find_symbol or list_dir)"
            )));
        }
        let Some(spec) = lang_for_path(&base) else {
            unsupported.push(name.clone());
            let _ = writeln!(out, "{name}: unsupported language");
            continue;
        };
        if !is_scannable(&base) {
            return Err(ToolError::Failed(format!(
                "`{request}` is binary, too large or unreadable"
            )));
        }
        let source = std::fs::read(&base)
            .map_err(|e| ToolError::Failed(format!("cannot read `{request}`: {e}")))?;
        let tree = syntax::parse(spec, &source)
            .map_err(|e| ToolError::Failed(format!("cannot parse `{request}`: {e}")))?;
        let defs = syntax::definitions(&tree, spec, &source);
        outlined += 1;
        let lines = String::from_utf8_lossy(&source).lines().count();
        let _ = write!(out, "{name} ({}, {lines} line{}", spec.name, plural(lines));
        let _ = write!(out, ", {} definition{}", defs.len(), plural(defs.len()));
        out.push_str(if tree.root_node().has_error() {
            "; syntax errors, the outline may be incomplete)\n"
        } else {
            ")\n"
        });
        let listed = defs.len().min(left);
        for d in &defs[..listed] {
            out.push_str(&definition_line(d));
        }
        left -= listed;
        if listed < defs.len() {
            let _ = writeln!(
                out,
                "[{} more definitions in {name} not shown; raise max_results]",
                defs.len() - listed
            );
        }
    }
    if outlined == 0 && !unsupported.is_empty() {
        return Err(ToolError::InvalidInput(format!(
            "unsupported language for {}; outline supports {}",
            unsupported.join(", "),
            supported_extensions()
        )));
    }
    Ok(cap_output(out, "outline fewer files or lower max_results"))
}

fn definition_line(d: &Definition) -> String {
    format!(
        "{}{}-{} {} {}\n",
        "  ".repeat(d.depth),
        d.line,
        d.end_line,
        d.kind.label(),
        d.signature
    )
}

/// `Rust (.rs), Python (.py, .pyi), ...` for messages.
pub(crate) fn supported_extensions() -> String {
    LANGS
        .iter()
        .map(|l| {
            let exts: Vec<String> = l.extensions.iter().map(|e| format!(".{e}")).collect();
            format!("{} ({})", l.name, exts.join(", "))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;

    async fn run(f: &Fixture, input: Value) -> Result<String, ToolError> {
        f.run(&Outline, input).await
    }

    /// One small file per language and a line every outline of it must contain.
    const FILES: &[(&str, &str, &str)] = &[
        (
            "a.rs",
            "pub struct A;\nimpl A {\n    pub fn go(&self) {}\n}\n",
            "  3-3 method pub fn go(&self)",
        ),
        (
            "a.py",
            "class A:\n    def go(self):\n        pass\n",
            "  2-3 method def go(self):",
        ),
        ("a.js", "class A {\n  go() {}\n}\n", "  2-2 method go()"),
        (
            "a.ts",
            "interface A {\n  go(): void;\n}\n",
            "  2-2 method go(): void",
        ),
        (
            "a.tsx",
            "const A = () => <b/>;\n",
            "1-1 function const A = () =>",
        ),
        (
            "a.go",
            "type A struct{}\nfunc (a A) Go() {}\n",
            "2-2 method func (a A) Go()",
        ),
        (
            "a.c",
            "int go(void) { return 0; }\n",
            "1-1 function int go(void)",
        ),
        (
            "a.cpp",
            "class A {\n  void go() {}\n};\n",
            "  2-2 method void go()",
        ),
    ];

    #[tokio::test]
    async fn every_language_is_outlined_with_nesting() {
        let owned: Vec<(&str, &str)> = FILES.iter().map(|(p, c, _)| (*p, *c)).collect();
        let f = Fixture::new(&owned);
        for (path, _, want) in FILES {
            let out = run(&f, json!({"path": path})).await.unwrap();
            assert!(out.contains(want), "{path}: {out}");
            assert!(out.starts_with(&format!("{path} (")), "{path}: {out}");
        }
    }

    #[tokio::test]
    async fn several_paths_and_header_counts() {
        let f = Fixture::new(&[("a.rs", "fn a() {}\n"), ("b.py", "def b():\n    pass\n")]);
        let out = run(&f, json!({"paths": ["a.rs", "b.py"]})).await.unwrap();
        assert!(
            out.contains("a.rs (Rust, 1 line, 1 definition)\n1-1 function fn a()\n"),
            "{out}"
        );
        assert!(
            out.contains("b.py (Python, 2 lines, 1 definition)\n1-2 function def b():\n"),
            "{out}"
        );
        let out = run(&f, json!({"path": "a.rs", "paths": ["b.py"]}))
            .await
            .unwrap();
        assert!(out.contains("a.rs") && out.contains("b.py"), "{out}");
    }

    #[tokio::test]
    async fn empty_and_unparsable_files() {
        let f = Fixture::new(&[("empty.rs", ""), ("bad.rs", "fn ok() {}\nfn broken( {\n")]);
        let out = run(&f, json!({"path": "empty.rs"})).await.unwrap();
        assert_eq!(out, "empty.rs (Rust, 0 lines, 0 definitions)\n");
        let out = run(&f, json!({"path": "bad.rs"})).await.unwrap();
        assert!(
            out.contains("syntax errors, the outline may be incomplete"),
            "{out}"
        );
        assert!(out.contains("1-1 function fn ok()"), "{out}");
    }

    #[tokio::test]
    async fn unsupported_binary_and_bad_requests_are_refused_clearly() {
        let f = Fixture::new(&[
            ("notes.md", "# hi\n"),
            ("a.rs", "fn a() {}\n"),
            ("src/x.rs", ""),
        ]);
        f.write("blob.rs", b"fn a() {}\0\0");
        for (input, want) in [
            (
                json!({"path": "notes.md"}),
                "unsupported language for notes.md; outline supports Rust (.rs)",
            ),
            (
                json!({"path": "blob.rs"}),
                "binary, too large or unreadable",
            ),
            (json!({"path": "src"}), "is a directory"),
            (json!({"path": "nope.rs"}), "no such file"),
            (json!({"path": ".."}), "outside"),
            (json!({}), "give `path` or `paths`"),
            (
                json!({"paths": (0..21).map(|i| format!("{i}.rs")).collect::<Vec<_>>()}),
                "at most 20 files",
            ),
            (json!({"bogus": 1}), "invalid input"),
        ] {
            let err = run(&f, input.clone()).await.unwrap_err().to_string();
            assert!(err.contains(want), "{input}: {err}");
        }
        // an unsupported file next to a supported one is noted, not an error
        let out = run(&f, json!({"paths": ["notes.md", "a.rs"]}))
            .await
            .unwrap();
        assert!(out.starts_with("notes.md: unsupported language\n"), "{out}");
        assert!(out.contains("1-1 function fn a()"), "{out}");
    }

    #[tokio::test]
    async fn max_results_truncates_with_a_note() {
        let many: String = (0..10).map(|i| format!("fn f{i}() {{}}\n")).collect();
        let f = Fixture::new(&[("m.rs", &many)]);
        let out = run(&f, json!({"path": "m.rs", "max_results": 3}))
            .await
            .unwrap();
        assert_eq!(out.matches("function fn").count(), 3, "{out}");
        assert!(
            out.contains("[7 more definitions in m.rs not shown; raise max_results]"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn huge_output_is_capped() {
        let many: String = (0..6000)
            .map(|i| format!("fn function_with_a_long_name_{i}(argument: u64) {{}}\n"))
            .collect();
        let f = Fixture::new(&[("m.rs", &many)]);
        let out = run(&f, json!({"path": "m.rs", "max_results": 5000}))
            .await
            .unwrap();
        assert!(out.contains("[truncated at"), "{}", &out[out.len() - 200..]);
    }

    #[tokio::test]
    async fn denied_paths_are_refused() {
        let mut f = Fixture::new(&[("secret/a.rs", "fn a() {}\n")]);
        f.deny(&["secret/**"]);
        let err = run(&f, json!({"path": "secret/a.rs"})).await.unwrap_err();
        assert!(err.to_string().contains("denied"), "{err}");
    }
}
