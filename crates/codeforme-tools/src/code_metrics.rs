//! `code_metrics`: per-function complexity measured on tree-sitter syntax trees.
//!
//! Metrics, per function:
//! - cyclomatic: 1, plus one for each `if`, `elif`, loop, `catch`, conditional expression,
//!   non-default `case`/match arm, each `&&`/`||` (`and`/`or`, `??`) operator, Rust
//!   `let ... else`, and each Python comprehension `if` and `case` guard.
//! - cognitive (Sonar style): each `if`, loop, `catch`, conditional expression and
//!   `switch`/`match` adds 1 plus its nesting level; each `else` and `else if` adds 1 with
//!   no nesting penalty; each run of the same boolean operator adds 1; `goto` and a
//!   `break`/`continue` that names a label add 1. `let ... else` and comprehension and guard
//!   `if`s count like an `if`. Closures add a nesting level but no increment. Recursion and
//!   plain `break`/`continue` are not counted.
//! - nesting: the deepest level of nested control structures (an `else if` chain does not
//!   get deeper).
//! - length: lines from the first to the last line of the function.
//! - params: declared parameters, not counting `self`/`cls` or a lone `void`.
//!
//! Anonymous functions (closures, lambdas, arrow functions) inside a function are part of
//! it: their branches count toward the enclosing function and they are not listed on their
//! own. An anonymous function outside any function (a JavaScript `const f = () => ...`) is
//! listed as a function, named after what it is directly assigned to (not `a || (() => {})`).
//! Named functions nested in a function are listed separately and are not counted in the
//! outer one. Rust methods are listed as `Type::method`.
//!
//! Limitations: the bodies of Rust macros are token trees and are not analysed; a C function
//! returning a function pointer is named after its innermost declarator, which can be odd;
//! comprehension `for` clauses and Rust `?` are not counted.

use crate::limits::cap_output;
use crate::syntax::{self, Func, LangSpec, Role, children, lang_for_path};
use crate::walk::{
    Target, Visibility, WalkOpts, check_budget, clamp_results, collect_files, is_scannable, shown,
};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput, plural};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tree_sitter::Node;

pub const DEFAULT_MAX_RESULTS: usize = 30;
pub const MAX_MAX_RESULTS: usize = 500;
/// Most files one call parses.
const MAX_FILES: usize = 5000;
/// Most bytes of source one call parses.
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// A call stops reading further files after this long and says so.
const TIME_BUDGET: Duration = Duration::from_secs(60);

/// A function is reported when a metric is strictly above its threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Thresholds {
    cyclomatic: usize,
    cognitive: usize,
    length: usize,
    nesting: usize,
    params: usize,
}

const DEFAULT_THRESHOLDS: Thresholds = Thresholds {
    cyclomatic: 10,
    cognitive: 15,
    length: 60,
    nesting: 4,
    params: 5,
};

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    /// Only functions above a threshold.
    #[default]
    Exceeding,
    All,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: Option<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    mode: Mode,
    max_cyclomatic: Option<usize>,
    max_cognitive: Option<usize>,
    max_length: Option<usize>,
    max_nesting: Option<usize>,
    max_params: Option<usize>,
    max_results: Option<usize>,
}

impl Input {
    fn thresholds(&self) -> Thresholds {
        let d = DEFAULT_THRESHOLDS;
        Thresholds {
            cyclomatic: self.max_cyclomatic.unwrap_or(d.cyclomatic),
            cognitive: self.max_cognitive.unwrap_or(d.cognitive),
            length: self.max_length.unwrap_or(d.length),
            nesting: self.max_nesting.unwrap_or(d.nesting),
            params: self.max_params.unwrap_or(d.params),
        }
    }
}

pub struct CodeMetrics;

#[async_trait]
impl Tool for CodeMetrics {
    fn name(&self) -> &str {
        "code_metrics"
    }

    fn description(&self) -> &str {
        "Measure function complexity with tree-sitter: cyclomatic and cognitive complexity, length in \
         lines, maximum nesting depth and parameter count. Supports Rust, Python, JavaScript, TypeScript \
         (and TSX), Go, C and C++ by file extension; other files are counted as skipped. By default \
         lists only functions above a threshold (cyclomatic > 10, cognitive > 15, length > 60, nesting > 4, \
         params > 5), worst first, one per line as `path:line name  cyc=.. cog=.. len=.. nest=.. params=..`. \
         Closures inside a function count toward it; named nested functions are listed on their own; \
         Rust methods are named Type::method. Code inside Rust macro calls is not analysed. Files with syntax errors are still measured and flagged. Respects .gitignore. Runs in-process."
    }

    fn input_schema(&self) -> Value {
        let d = DEFAULT_THRESHOLDS;
        let limit = |what: &str, default: usize| json!({"type": "integer", "minimum": 0, "description": format!("Report functions with {what} above this (default {default}).")});
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File or directory to measure, relative to the workspace root (default: the root)."},
                "include": {"type": "array", "items": {"type": "string"}, "description": "Only measure files matching these globs, e.g. [\"*.rs\"]. Gitignore-style, relative to `path`: a pattern with a `/` is anchored there, one without matches at any depth."},
                "exclude": {"type": "array", "items": {"type": "string"}, "description": "Skip files matching these globs, e.g. [\"tests/**\"] (the `tests` directory directly under `path`; use \"**/tests/**\" for any depth)."},
                "mode": {"type": "string", "enum": ["exceeding", "all"], "description": "`exceeding` (default) lists functions above a threshold; `all` lists every function."},
                "max_cyclomatic": limit("cyclomatic complexity", d.cyclomatic),
                "max_cognitive": limit("cognitive complexity", d.cognitive),
                "max_length": limit("length in lines", d.length),
                "max_nesting": limit("nesting depth", d.nesting),
                "max_params": limit("parameters", d.params),
                "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_MAX_RESULTS, "description": format!("Maximum functions to list (default {DEFAULT_MAX_RESULTS}).")}
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        let Target { root, base, vis } = Target::resolve(ctx, input.path.as_deref())?;
        tokio::task::spawn_blocking(move || {
            measure_tree(&root, &base, &input, &vis).map(|out| out + &vis.note())
        })
        .await
        .map_err(|e| ToolError::Failed(format!("metrics task failed: {e}")))?
        .map(ToolOutput::text)
    }
}

/// The metrics of one function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Metrics {
    cyclomatic: usize,
    cognitive: usize,
    nesting: usize,
    length: usize,
    params: usize,
}

/// One function with where it is and whether its tree had syntax errors.
#[derive(Debug)]
struct Measured {
    line: usize,
    name: String,
    metrics: Metrics,
    syntax_error: bool,
}

/// An item on the work stack.
struct Frame<'t> {
    node: Node<'t>,
    /// The nesting level it sits at.
    level: usize,
    /// For an `if`, the cognitive increment to use instead of `1 + level` (`else if`).
    fixed: Option<usize>,
    /// The boolean operator of its parent, so a run of one operator counts once.
    parent_op: Option<&'t str>,
    /// The role of its parent, so an `else` knows what it belongs to.
    parent_role: Option<Role>,
}

/// How often the clock is read while walking a function.
const DEADLINE_CHECK_EVERY: usize = 1024;

/// The state of one function's walk.
struct Walker<'a, 't> {
    spec: &'a LangSpec,
    source: &'a [u8],
    m: Metrics,
    stack: Vec<Frame<'t>>,
    /// What the children of the node being handled inherit.
    op: Option<&'t str>,
    role: Option<Role>,
}

impl<'t> Walker<'_, 't> {
    fn push(&mut self, node: Node<'t>, level: usize, fixed: Option<usize>) {
        self.stack.push(Frame {
            node,
            level,
            fixed,
            parent_op: self.op,
            parent_role: self.role,
        });
    }

    fn push_all(&mut self, kids: &[(Node<'t>, Option<&'t str>)], level: usize) {
        for (child, _) in kids {
            self.push(*child, level, None);
        }
    }

    /// A structure that costs `1 + level` and nests what is inside it.
    fn branch(&mut self, kids: &[(Node<'t>, Option<&'t str>)], level: usize, decision: bool) {
        self.m.cognitive += 1 + level;
        self.m.cyclomatic += usize::from(decision);
        self.m.nesting = self.m.nesting.max(level + 1);
        self.push_all(kids, level + 1);
    }

    fn handle(&mut self, frame: Frame<'t>) {
        let Frame {
            node,
            level,
            fixed,
            parent_op,
            parent_role,
        } = frame;
        self.op = self.spec.bool_op(node);
        if let Some(op) = self.op {
            self.m.cyclomatic += 1;
            // `a && b && c` is one run; `a && b || c` is two
            if parent_op != Some(op) {
                self.m.cognitive += 1;
            }
        }
        self.role = self.spec.role(node.kind());
        let kids = children(node);
        match self.role {
            // a named function nested here is measured on its own
            Some(Role::Function) => {}
            Some(Role::Closure) => self.push_all(&kids, level + 1),
            Some(Role::If) => self.if_node(&kids, level, fixed),
            Some(Role::Elif) => self.elif_node(&kids, level),
            Some(Role::Else) if matches!(parent_role, Some(Role::If | Role::Elif)) => {
                self.else_node(&kids, level);
            }
            Some(Role::Loop | Role::Catch | Role::Ternary) => self.branch(&kids, level, true),
            Some(Role::Switch) => self.branch(&kids, level, false),
            _ => self.plain(node, &kids, level),
        }
    }

    /// Nodes that cost nothing, or only when something about them says so.
    fn plain(&mut self, node: Node<'t>, kids: &[(Node<'t>, Option<&'t str>)], level: usize) {
        match self.role {
            Some(Role::LetElse) if node.child_by_field_name("alternative").is_some() => {
                self.branch(kids, level, true);
                return;
            }
            Some(Role::Arm) if !is_default_arm(self.spec, node, self.source) => {
                self.m.cyclomatic += 1;
            }
            Some(Role::Jump) => {
                self.m.cognitive += 1;
                return;
            }
            Some(Role::LabeledJump) if has_label(kids) => {
                self.m.cognitive += 1;
                return;
            }
            _ => {}
        }
        self.push_all(kids, level);
    }

    fn elif_node(&mut self, kids: &[(Node<'t>, Option<&'t str>)], level: usize) {
        self.m.cognitive += 1;
        self.m.cyclomatic += 1;
        self.m.nesting = self.m.nesting.max(level + 1);
        self.push_all(kids, level + 1);
    }

    fn if_node(
        &mut self,
        kids: &[(Node<'t>, Option<&'t str>)],
        level: usize,
        fixed: Option<usize>,
    ) {
        self.m.cognitive += fixed.unwrap_or(1 + level);
        self.m.cyclomatic += 1;
        self.m.nesting = self.m.nesting.max(level + 1);
        for &(child, field) in kids {
            if field != Some("alternative") {
                self.push(child, level + 1, None);
                continue;
            }
            // the alternative continues this `if`, at its own level
            match self.spec.role(child.kind()) {
                Some(Role::Else | Role::Elif) => self.push(child, level, None),
                // `else if` written without an `else` node (Go)
                Some(Role::If) => self.push(child, level, Some(1)),
                // a bare `else` block (Go)
                _ => {
                    self.m.cognitive += 1;
                    self.push(child, level + 1, None);
                }
            }
        }
    }

    fn else_node(&mut self, kids: &[(Node<'t>, Option<&'t str>)], level: usize) {
        self.m.cognitive += 1;
        for &(child, _) in kids {
            if self.spec.role(child.kind()) == Some(Role::If) {
                // `else if`: the `else` was just counted, the `if` adds nothing more
                self.push(child, level, Some(0));
            } else {
                self.push(child, level + 1, None);
            }
        }
    }
}

/// Does a `break`/`continue` name a label?
fn has_label(kids: &[(Node<'_>, Option<&str>)]) -> bool {
    kids.iter()
        .any(|(c, f)| *f == Some("label") || matches!(c.kind(), "label" | "label_name"))
}

/// Measure `func`; fails when `deadline` passes first.
fn measure(
    spec: &LangSpec,
    func: &Func<'_>,
    source: &[u8],
    deadline: Instant,
) -> Result<Metrics, String> {
    let mut w = Walker {
        spec,
        source,
        m: Metrics {
            cyclomatic: 1,
            cognitive: 0,
            nesting: 0,
            length: func.end_line - func.line + 1,
            params: func.params,
        },
        stack: Vec::new(),
        op: None,
        role: None,
    };
    let kids = children(func.node);
    w.push_all(&kids, 0);
    // iterative: nesting depth comes from the file
    let mut steps = 0usize;
    while let Some(frame) = w.stack.pop() {
        steps += 1;
        if steps.is_multiple_of(DEADLINE_CHECK_EVERY) && Instant::now() > deadline {
            return Err("measuring took too long".into());
        }
        w.handle(frame);
    }
    Ok(w.m)
}

/// `default:` in C-like languages, `_ =>` in Rust, `case _:` in Python.
fn is_default_arm(spec: &LangSpec, node: Node<'_>, source: &[u8]) -> bool {
    if node.child(0).is_some_and(|c| c.kind() == "default") {
        return true;
    }
    spec.wildcard_default
        && node
            .named_child(0)
            .is_some_and(|c| &source[c.start_byte()..c.end_byte()] == b"_")
}

/// Metrics of every function in `source`, plus whether the file has syntax errors.
fn analyze(
    spec: &LangSpec,
    source: &[u8],
    deadline: Instant,
) -> Result<(Vec<Measured>, bool), String> {
    let tree = syntax::parse(spec, source)?;
    let funcs = syntax::functions(&tree, spec, source);
    let measured = funcs
        .iter()
        .map(|f| {
            Ok(Measured {
                line: f.line,
                name: f.name.clone(),
                metrics: measure(spec, f, source, deadline)?,
                syntax_error: f.node.has_error(),
            })
        })
        .collect::<Result<_, String>>()?;
    Ok((measured, tree.root_node().has_error()))
}

/// A function in the report.
struct Entry {
    path: String,
    func: Measured,
    /// Short names of the metrics above their threshold.
    over: Vec<&'static str>,
    /// Worst metric relative to its threshold, for sorting.
    score: f64,
}

fn exceeded(m: &Metrics, t: &Thresholds) -> Vec<&'static str> {
    [
        (m.cyclomatic > t.cyclomatic, "cyc"),
        (m.cognitive > t.cognitive, "cog"),
        (m.length > t.length, "len"),
        (m.nesting > t.nesting, "nest"),
        (m.params > t.params, "params"),
    ]
    .into_iter()
    .filter_map(|(over, name)| over.then_some(name))
    .collect()
}

fn score(m: &Metrics, t: &Thresholds) -> f64 {
    let ratio = |v: usize, limit: usize| v as f64 / limit.max(1) as f64;
    [
        ratio(m.cyclomatic, t.cyclomatic),
        ratio(m.cognitive, t.cognitive),
        ratio(m.length, t.length),
        ratio(m.nesting, t.nesting),
        ratio(m.params, t.params),
    ]
    .into_iter()
    .fold(0.0, f64::max)
}

/// What a run saw, for the summary line.
#[derive(Default)]
struct Totals {
    files: usize,
    functions: usize,
    unsupported: usize,
    unreadable: usize,
    failed: usize,
    syntax_errors: usize,
    timed_out: bool,
}

fn measure_tree(
    root: &Path,
    base: &Path,
    input: &Input,
    vis: &Visibility,
) -> Result<String, ToolError> {
    let limits = input.thresholds();
    let limit = clamp_results(input.max_results, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS);
    let mut totals = Totals::default();
    let (paths, specs) = supported_files(base, input, vis, &mut totals)?;
    check_budget(&paths, MAX_FILES, MAX_TOTAL_BYTES)?;

    let started = Instant::now();
    let deadline = started + TIME_BUDGET;
    let mut entries = Vec::new();
    for (file, spec) in paths.iter().zip(specs) {
        if started.elapsed() > TIME_BUDGET {
            totals.timed_out = true;
            break;
        }
        let Ok(source) = std::fs::read(file) else {
            totals.unreadable += 1;
            continue;
        };
        let Ok((funcs, syntax_error)) = analyze(spec, &source, deadline) else {
            totals.failed += 1;
            continue;
        };
        totals.files += 1;
        totals.syntax_errors += usize::from(syntax_error);
        totals.functions += funcs.len();
        let path = shown(root, file);
        let listed = |func: &Measured| {
            input.mode == Mode::All || !exceeded(&func.metrics, &limits).is_empty()
        };
        for func in funcs.into_iter().filter(listed) {
            entries.push(Entry {
                path: path.clone(),
                score: score(&func.metrics, &limits),
                over: exceeded(&func.metrics, &limits),
                func,
            });
        }
    }
    entries.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.func.line.cmp(&b.func.line))
    });
    Ok(cap_output(
        render(&entries, &totals, &limits, input.mode, limit),
        "lower max_results or narrow path",
    ))
}

/// The files under `base` in a supported language, with their languages; the others are
/// counted in `totals`.
fn supported_files<'a>(
    base: &Path,
    input: &Input,
    vis: &Visibility,
    totals: &mut Totals,
) -> Result<(Vec<PathBuf>, Vec<&'a LangSpec>), ToolError> {
    let files = collect_files(
        base,
        WalkOpts::default(),
        &input.include,
        &input.exclude,
        vis,
    )
    .map_err(ToolError::InvalidInput)?;
    let mut supported = Vec::new();
    for file in files {
        match lang_for_path(&file) {
            None => totals.unsupported += 1,
            Some(_) if !is_scannable(&file) => totals.unreadable += 1,
            Some(spec) => supported.push((file, spec)),
        }
    }
    Ok(supported.into_iter().unzip())
}

fn summary_line(totals: &Totals, over: usize, limits: &Thresholds) -> String {
    let mut out = format!(
        "analyzed {} file{}, {} function{}; {over} over thresholds (cyc>{} cog>{} len>{} nest>{} params>{})\n",
        totals.files,
        plural(totals.files),
        totals.functions,
        plural(totals.functions),
        limits.cyclomatic,
        limits.cognitive,
        limits.length,
        limits.nesting,
        limits.params,
    );
    let notes = [
        (totals.unsupported, "unsupported language"),
        (totals.unreadable, "too large, binary or unreadable"),
        (totals.failed, "not parsed or measured in time"),
        (totals.syntax_errors, "with syntax errors, measured anyway"),
    ];
    let notes: Vec<String> = notes
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
    if !notes.is_empty() {
        out.push_str(&format!("files: {}\n", notes.join(", ")));
    }
    if totals.timed_out {
        out.push_str(&format!(
            "[stopped after {}s; narrow path or use include/exclude]\n",
            TIME_BUDGET.as_secs()
        ));
    }
    out
}

fn entry_line(e: &Entry, mode: Mode) -> String {
    let m = &e.func.metrics;
    let mut out = format!(
        "{}:{} {}  cyc={} cog={} len={} nest={} params={}",
        e.path, e.func.line, e.func.name, m.cyclomatic, m.cognitive, m.length, m.nesting, m.params
    );
    if mode == Mode::All && !e.over.is_empty() {
        out.push_str(&format!("  over: {}", e.over.join(",")));
    }
    if e.func.syntax_error {
        out.push_str("  [syntax error]");
    }
    out.push('\n');
    out
}

fn render(
    entries: &[Entry],
    totals: &Totals,
    limits: &Thresholds,
    mode: Mode,
    limit: usize,
) -> String {
    let over = entries.iter().filter(|e| !e.over.is_empty()).count();
    let mut out = summary_line(totals, over, limits);
    for e in entries.iter().take(limit) {
        out.push_str(&entry_line(e, mode));
    }
    if entries.len() > limit {
        out.push_str(&format!(
            "[{} more functions not shown; raise max_results or narrow path]\n",
            entries.len() - limit
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;

    /// name, cyclomatic, cognitive, nesting, params, length
    type Expect = (&'static str, usize, usize, usize, usize, usize);

    struct Case {
        label: &'static str,
        ext: &'static str,
        source: &'static str,
        expect: &'static [Expect],
    }

    // Expected values are counted by hand; the comments say how.
    const CASES: &[Case] = &[
        Case {
            label: "rust: straight line code",
            ext: "rs",
            source: "fn plain(a: i32) -> i32 {\n    a + 1\n}\n",
            expect: &[("plain", 1, 0, 0, 1, 3)],
        },
        Case {
            // cyc 1 +if +&& +else-if = 4; cog if 1, && 1, else 1, else 1 (the inner `if`
            // of `else if` adds nothing) = 4; `self` is not a parameter
            label: "rust: else-if chain and &&",
            ext: "rs",
            source: "fn branches(&self, a: i32, b: i32) -> i32 {
    if a > 0 && b > 0 {
        1
    } else if a < 0 {
        2
    } else {
        3
    }
}
",
            expect: &[("branches", 4, 4, 1, 2, 9)],
        },
        Case {
            // cyc 1 +for +2 arms (not `_`) +if +closure's if = 6
            // cog for 1, match 1+1, if 1+2, closure if 1+1 and its else 1 = 9
            // nesting for 1, match 2, if 3; the early return costs nothing
            label: "rust: loop, match arms, early return, closure",
            ext: "rs",
            source: "fn mixed(items: &[i32]) -> i32 {
    let mut n = 0;
    for x in items {
        match x {
            1 => n += 1,
            2 | 3 => {
                if *x > 2 {
                    return n;
                }
            }
            _ => {}
        }
    }
    let f = |v: i32| if v > 0 { v } else { 0 };
    n
}
",
            expect: &[("mixed", 6, 9, 3, 1, 16)],
        },
        Case {
            // the closure is part of its function; the nested fn is listed on its own
            // and not counted in the outer one
            label: "rust: nested fn is separate",
            ext: "rs",
            source: "fn outer(a: bool) {
    fn inner(b: bool, c: bool) {
        if b {}
    }
    if a {}
}
",
            expect: &[("outer", 2, 1, 1, 1, 6), ("inner", 2, 1, 1, 2, 3)],
        },
        Case {
            // cyc 1 + 3 operators; cog: `||` 1, left `&&` 1, right `&&` 1
            label: "rust: mixed boolean operators",
            ext: "rs",
            source: "fn bools(a: bool, b: bool, c: bool, d: bool) -> bool {\n    a && b || c && d\n}\n",
            expect: &[("bools", 4, 3, 0, 4, 3)],
        },
        Case {
            // one run of `&&` is one cognitive step, but two decision points
            label: "rust: operator run",
            ext: "rs",
            source: "fn run(a: bool, b: bool, c: bool) -> bool {\n    a && b && c\n}\n",
            expect: &[("run", 3, 1, 0, 3, 3)],
        },
        Case {
            // while-let +1, loop +1, if let +1; cog 1 + (loop at 1: 2) + (if at 2: 3) = 6
            label: "rust: while let, loop, if let",
            ext: "rs",
            source: "fn loops(x: Option<i32>) {
    while let Some(_) = x {
        loop {
            if let Some(_) = x {
                break;
            }
        }
    }
}
",
            expect: &[("loops", 4, 6, 3, 1, 9)],
        },
        Case {
            // cyc 1 +if +and +or +elif +for +inner if +except +case = 9
            // cog if 1, and/or 2, elif 1, else 1, for 1, inner if 2, except 1, match 1 = 10
            // `self` skipped, the for-else is not an `else` of an `if`
            label: "python: if/elif/else, for/else, try, match",
            ext: "py",
            source: "def f(self, a, b=1, *args):
    if a and b or c:
        pass
    elif x:
        pass
    else:
        pass
    for i in x:
        if i:
            pass
    else:
        pass
    try:
        pass
    except E:
        pass
    match a:
        case 1:
            pass
        case _:
            pass
    return 1
",
            expect: &[("f", 9, 10, 2, 3, 22)],
        },
        Case {
            // the lambda's conditional expression nests one level: cog 1+1, nesting 2
            label: "python: lambda counts toward its function",
            ext: "py",
            source: "def g(x):\n    h = lambda q: q if q else 0\n    return h(x)\n",
            expect: &[("g", 2, 2, 2, 1, 3)],
        },
        Case {
            label: "python: decorated method and nested def",
            ext: "py",
            source: "class A:
    @property
    def m(self, a, /, b):
        def inner(c):
            if c:
                pass
        return inner
",
            expect: &[("m", 1, 0, 0, 2, 5), ("inner", 2, 1, 1, 1, 3)],
        },
        Case {
            // cyc 1 +if +&& +?? +else-if +2 cases +ternary = 8; `default` is free
            // cog if 1, `??` 1, `&&` 1, else 1, else 1, switch 1, ternary 1+1 = 8
            label: "javascript: chains, switch, arrow function",
            ext: "js",
            source: "function f(a, b = 1, ...rest) {
  if (a && b ?? c) {
    a();
  } else if (x) {
    b();
  } else {
    c();
  }
  switch (a) {
    case 1: break;
    case 2: break;
    default: break;
  }
  const g = (q) => q ? 1 : 2;
  return g(1);
}
",
            expect: &[("f", 8, 8, 2, 3, 16)],
        },
        Case {
            // an arrow function outside any function is a function; so is a method
            label: "javascript: top-level arrow and class method",
            ext: "js",
            source: "const h = (x) => {
  if (x) { return 1; }
  return 0;
};
class A {
  m(a, b) {
    for (;;) {}
  }
}
",
            expect: &[("h", 2, 1, 1, 1, 4), ("m", 2, 1, 1, 2, 3)],
        },
        Case {
            label: "typescript: typed parameters",
            ext: "ts",
            source: "function f(a: number, b?: string): void {\n  if (a) {}\n}\n",
            expect: &[("f", 2, 1, 1, 2, 3)],
        },
        Case {
            label: "tsx: component with a conditional",
            ext: "tsx",
            source: "const C = (p: { a: number }) => <div>{p.a ? 1 : 2}</div>;\n",
            expect: &[("C", 2, 1, 1, 1, 1)],
        },
        Case {
            // cyc 1 +if +&& +else-if +2 cases +for +closure's if = 8
            // cog if 1, && 1, else-if 1, else 1, switch 1, for 1, closure if 1+1 = 8
            // `a, b int` is two parameters, the receiver is not one
            label: "go: else-if without else node, switch, closure",
            ext: "go",
            source: "func (r T) f(a, b int, c ...string) int {
	if a > 0 && b > 0 {
		return 1
	} else if len(c) > 0 {
		return 2
	} else {
		return 3
	}
	switch a {
	case 1:
	case 2:
	default:
	}
	for i := 0; i < 3; i++ {
	}
	g := func(q int) { if q > 0 {} }
	g(1)
	return 0
}
",
            expect: &[("f", 8, 8, 2, 3, 19)],
        },
        Case {
            // cyc 1 +let-else +if = 3; cog let-else 1, if 1, else 1 = 3
            label: "rust: let-else is a branch",
            ext: "rs",
            source: "fn le(x: Option<i32>) -> i32 {
    let Some(v) = x else { return 0 };
    if v > 0 { 1 } else { 2 }
}
",
            expect: &[("le", 3, 3, 1, 1, 4)],
        },
        Case {
            // methods are named after the type of their impl (generics and `&` dropped,
            // trait impls too) or their trait; `self` is not a parameter; the plain fn is bare
            label: "rust: methods are qualified with their type",
            ext: "rs",
            source: "struct S;
impl<T> S<T> {
    fn a(&self) {}
}
impl Tr for &S {
    fn b(&self, x: i32) { if x > 0 {} }
}
trait Q {
    fn c(&self) {}
}
fn free() {}
",
            expect: &[
                ("S::a", 1, 0, 0, 0, 1),
                ("S::b", 2, 1, 1, 1, 1),
                ("Q::c", 1, 0, 0, 0, 1),
                ("free", 1, 0, 0, 0, 1),
            ],
        },
        Case {
            // cyc 1 +2 for +2 if = 5
            // cog for 1, inner for 2, if 3, labeled break 1, second if 3, plain break 0 = 10
            label: "rust: labeled break costs one, plain break nothing",
            ext: "rs",
            source: "fn lb(n: i32) {
    'outer: for i in 0..n {
        for j in 0..n {
            if i == j { break 'outer; }
            if j > 3 { break; }
        }
    }
}
",
            expect: &[("lb", 5, 10, 3, 1, 8)],
        },
        Case {
            // cyc 1 +2 filters +case 1 +guard = 5; a lone `case _` is the default
            // cog filters 1+1, match 1, guard at level 1: 2 = 5
            label: "python: comprehension filters and case guards",
            ext: "py",
            source: "def pc(xs, a):
    ys = [x for x in xs if x if a]
    match a:
        case 1 if ys:
            pass
        case _:
            pass
",
            expect: &[("pc", 5, 5, 2, 2, 7)],
        },
        Case {
            // `_` is a name in JavaScript: cyc 1 +`case _` +`case 1` = 3, `default` is free
            label: "javascript: underscore is not a default case",
            ext: "js",
            source: "function d(x) { switch (x) { case _: break; case 1: break; default: break; } }\n",
            expect: &[("d", 3, 1, 1, 1, 1)],
        },
        Case {
            // cyc 1 +2 for = 3; cog for 1, inner for 2, labeled break 1 = 4
            label: "javascript: labeled break",
            ext: "js",
            source: "function jl(n) { outer: for (;;) { for (;;) { break outer; } } }\n",
            expect: &[("jl", 3, 4, 2, 1, 1)],
        },
        Case {
            // class fields take their names; `a || function () {}` is nobody's value
            label: "javascript: class field functions are named, operands are not",
            ext: "js",
            source: "class A {
  handler = (e) => { if (e) {} };
  other = function () {};
}
a = b || function () {};
",
            expect: &[
                ("handler", 2, 1, 1, 1, 1),
                ("other", 1, 0, 0, 0, 1),
                ("<anonymous>", 1, 0, 0, 0, 1),
            ],
        },
        Case {
            // `_` is an ordinary name in C: cyc 1 +`case _`; `default` is free
            label: "c: underscore is not a default case",
            ext: "c",
            source: "int e(int x) { switch (x) { case _: break; default: break; } return 0; }\n",
            expect: &[("e", 2, 1, 1, 1, 1)],
        },
        Case {
            // cyc 1 +if = 2; cog if 1 + goto 1 = 2
            label: "c: goto",
            ext: "c",
            source: "int g2(int a) {
    if (a) {
        goto out;
    }
out:
    return 0;
}
",
            expect: &[("g2", 2, 2, 1, 1, 7)],
        },
        Case {
            // cyc 1 +2 for +if = 4
            // cog for 1, inner for 2, if 3, `continue L` 1, goto 1, plain break 0 = 8
            label: "go: goto and labeled continue",
            ext: "go",
            source: "func lg(n int) {
L:
	for i := 0; i < n; i++ {
		for {
			if i > 0 {
				continue L
			}
			break
		}
		goto L
	}
}
",
            expect: &[("lg", 4, 8, 3, 1, 12)],
        },
        Case {
            // select counts like a switch, its cases like arms: cyc 1 +2, cog 1
            label: "go: select",
            ext: "go",
            source: "func s(c, d chan int) {
	select {
	case <-c:
	case <-d:
	}
}
",
            expect: &[("s", 3, 1, 1, 2, 6)],
        },
        Case {
            // cyc 1 +if +else-if +2 cases +for +while +do +ternary = 9
            // cog if 1, else 1, else 1, switch 1, for 1, while 1+1, do 1, ternary 1 = 9
            label: "c: loops, switch, ternary, pointer return",
            ext: "c",
            source: "int *f(int a, char *b) {
  if (a) { return 0; } else if (b) { return 0; } else { return 0; }
  switch (a) { case 1: break; case 2: break; default: break; }
  for (int i = 0; i < a; i++) { while (b) { } }
  do { } while (a);
  return a ? 0 : 0;
}
",
            expect: &[("f", 9, 9, 2, 2, 7)],
        },
        Case {
            label: "c: void parameter list",
            ext: "c",
            source: "int g(void) { return 0; }\n",
            expect: &[("g", 1, 0, 0, 0, 1)],
        },
        Case {
            // cyc 1 +catch +range-for +lambda's if = 4
            // cog catch 1, for 1, lambda if 1+1 = 4; `...` is not a parameter
            label: "c++: qualified name, catch, range for, lambda",
            ext: "cpp",
            source: "int A::f(int a, int b = 1, ...) {
  try { } catch (E& e) { }
  for (auto x : y) { }
  auto l = [&](int q) { if (q) { } };
  return 0;
}
",
            expect: &[("A::f", 4, 4, 2, 2, 6)],
        },
        Case {
            label: "c++: inline method in a class",
            ext: "hpp",
            source: "class C {\n  void m(int a) { if (a) {} }\n};\n",
            expect: &[("m", 2, 1, 1, 1, 1)],
        },
    ];

    fn far() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    fn analyze_str(ext: &str, source: &str) -> Vec<Measured> {
        let spec = lang_for_path(Path::new(&format!("x.{ext}"))).unwrap();
        analyze(spec, source.as_bytes(), far()).unwrap().0
    }

    #[test]
    fn metrics_match_hand_counts() {
        for case in CASES {
            let got: Vec<_> = analyze_str(case.ext, case.source)
                .into_iter()
                .map(|m| {
                    let x = m.metrics;
                    (
                        m.name,
                        x.cyclomatic,
                        x.cognitive,
                        x.nesting,
                        x.params,
                        x.length,
                    )
                })
                .collect();
            let want: Vec<_> = case
                .expect
                .iter()
                .map(|(n, a, b, c, d, e)| (n.to_string(), *a, *b, *c, *d, *e))
                .collect();
            assert_eq!(got, want, "{}", case.label);
        }
    }

    #[test]
    fn every_language_has_a_case() {
        for lang in syntax::LANGS {
            assert!(
                CASES.iter().any(|c| lang.extensions.contains(&c.ext)),
                "{} has no metrics case",
                lang.name
            );
        }
    }

    #[test]
    fn syntax_errors_are_measured_and_flagged() {
        // a garbled statement; tree-sitter recovers the function around it
        let source = "fn broken(a: i32) -> i32 {\n    if a > 0 { 1 } else { 2 }\n    let = ;\n}\n";
        let spec = lang_for_path(Path::new("x.rs")).unwrap();
        let (funcs, file_error) = analyze(spec, source.as_bytes(), far()).unwrap();
        assert!(file_error);
        assert_eq!(funcs.len(), 1);
        assert_eq!(funcs[0].name, "broken");
        assert!(funcs[0].syntax_error);
        assert_eq!(funcs[0].metrics.cyclomatic, 2);
        let (_, clean) = analyze(spec, b"fn fine() {}\n", far()).unwrap();
        assert!(!clean);
    }

    #[test]
    fn deeply_nested_code_does_not_overflow_the_stack() {
        let depth = 5000;
        let source = format!(
            "fn deep() {{ {}{} }}\n",
            "if true { ".repeat(depth),
            "}".repeat(depth)
        );
        let funcs = analyze_str("rs", &source);
        assert_eq!(funcs.len(), 1);
        assert_eq!(funcs[0].metrics.cyclomatic, depth + 1);
    }

    #[test]
    fn a_long_boolean_chain_is_measured_quickly() {
        let n = 50_000;
        let source = format!(
            "fn chain(a: bool) -> bool {{ {} }}\n",
            vec!["a"; n].join(" || ")
        );
        let started = Instant::now();
        let funcs = analyze_str("rs", &source);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        // n operands, n - 1 operators; one run costs one
        assert_eq!(funcs[0].metrics.cyclomatic, n);
        assert_eq!(funcs[0].metrics.cognitive, 1);
    }

    #[test]
    fn measuring_stops_at_the_deadline() {
        let source = format!("fn big() {{ {} }}\n", "if true {} ".repeat(5000));
        let spec = lang_for_path(Path::new("x.rs")).unwrap();
        let past = Instant::now() - Duration::from_secs(1);
        let err = analyze(spec, source.as_bytes(), past).unwrap_err();
        assert!(err.contains("too long"), "{err}");
        // a small function is done before the clock is read
        assert!(analyze(spec, b"fn small() {}\n", past).is_ok());
    }

    const BUSY: &str = "fn busy(a: i32, b: i32, c: i32, d: i32, e: i32, f: i32) {
    if a > 0 { if b > 0 { if c > 0 { if d > 0 { if e > 0 { if f > 0 {} } } } } }
}
fn calm() {}
fn branchy(a: i32) -> i32 {
    match a { 1 => 1, 2 => 2, 3 => 3, 4 => 4, 5 => 5, 6 => 6, 7 => 7, 8 => 8, 9 => 9, 10 => 10, _ => 0 }
}
";

    fn fixture() -> Fixture {
        Fixture::new(&[
            ("src/busy.rs", BUSY),
            ("src/util.py", "def easy(x):\n    return x\n"),
            ("README.md", "# readme\n"),
            ("notes.txt", "text\n"),
        ])
    }

    async fn run(f: &Fixture, input: Value) -> Result<String, ToolError> {
        f.run(&CodeMetrics, input).await
    }

    #[tokio::test]
    async fn lists_functions_over_thresholds_worst_first() {
        let out = run(&fixture(), json!({})).await.unwrap();
        assert!(
            out.starts_with("analyzed 2 files, 4 functions; 2 over thresholds"),
            "{out}"
        );
        assert!(out.contains("files: 2 unsupported language"), "{out}");
        let busy = out.find("src/busy.rs:1 busy").expect(&out);
        let branchy = out.find("src/busy.rs:5 branchy").expect(&out);
        // nesting 6 / 4 and params 6 / 5 beat cyclomatic 11 / 10
        assert!(busy < branchy, "{out}");
        assert!(out.contains("nest=6 params=6"), "{out}");
        assert!(!out.contains("calm") && !out.contains("easy"), "{out}");
    }

    #[tokio::test]
    async fn mode_all_lists_everything_and_marks_the_offenders() {
        let out = run(&fixture(), json!({"mode": "all"})).await.unwrap();
        assert!(
            out.contains("src/busy.rs:4 calm  cyc=1 cog=0 len=1 nest=0 params=0\n"),
            "{out}"
        );
        assert!(out.contains("src/util.py:1 easy"), "{out}");
        assert!(out.contains("over: cog,nest,params"), "{out}");
        assert!(out.contains("over: cyc"), "{out}");
    }

    #[tokio::test]
    async fn thresholds_can_be_changed() {
        let f = fixture();
        let out = run(&f, json!({"max_cyclomatic": 20, "max_nesting": 20, "max_params": 20, "max_cognitive": 99, "max_length": 99}))
            .await
            .unwrap();
        assert!(
            out.contains("0 over thresholds (cyc>20 cog>99 len>99 nest>20 params>20)"),
            "{out}"
        );
        assert!(!out.contains("busy"), "{out}");
        let out = run(&f, json!({"max_cyclomatic": 0, "max_cognitive": 0, "max_nesting": 0, "max_length": 0, "max_params": 0}))
            .await
            .unwrap();
        // `calm` has nothing to measure above zero except its length of one line
        assert!(out.contains("calm"), "{out}");
        assert!(out.contains("easy"), "{out}");
    }

    #[tokio::test]
    async fn path_include_exclude_and_max_results_narrow_the_output() {
        let f = fixture();
        let out = run(&f, json!({"path": "src/util.py", "mode": "all"}))
            .await
            .unwrap();
        assert!(out.starts_with("analyzed 1 file, 1 function;"), "{out}");
        let out = run(&f, json!({"include": ["*.py"], "mode": "all"}))
            .await
            .unwrap();
        assert!(
            out.contains("analyzed 1 file,") && !out.contains("busy"),
            "{out}"
        );
        let out = run(&f, json!({"exclude": ["src/**"], "mode": "all"}))
            .await
            .unwrap();
        assert!(out.starts_with("analyzed 0 files, 0 functions;"), "{out}");
        let out = run(&f, json!({"max_results": 1})).await.unwrap();
        assert!(out.contains("1 more functions not shown"), "{out}");
    }

    #[tokio::test]
    async fn syntax_errors_are_flagged_in_the_listing() {
        let f = Fixture::new(&[(
            "bad.rs",
            "fn broken(a: i32) -> i32 {\n    if a > 0 { 1 } else { 2 }\n    let = ;\n}\n",
        )]);
        let out = run(&f, json!({"mode": "all"})).await.unwrap();
        assert!(out.contains("bad.rs:1 broken"), "{out}");
        assert!(out.contains("[syntax error]"), "{out}");
        assert!(
            out.contains("1 with syntax errors, measured anyway"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn binary_large_and_ignored_files_are_skipped() {
        let f = fixture();
        f.write(".gitignore", b"ignored.rs\n");
        f.write("ignored.rs", BUSY.as_bytes());
        f.write("blob.rs", b"fn a() {}\0\0");
        let out = run(&f, json!({"mode": "all"})).await.unwrap();
        assert!(!out.contains("ignored.rs"), "{out}");
        assert!(out.contains("1 too large, binary or unreadable"), "{out}");
    }

    #[tokio::test]
    async fn bad_input_and_paths_are_refused() {
        let f = fixture();
        for (input, want) in [
            (json!({"path": ".."}), "outside"),
            (json!({"bogus": 1}), "invalid input"),
            (json!({"mode": "some"}), "invalid input"),
            (json!({"include": ["[bad"]}), "invalid glob"),
        ] {
            let err = run(&f, input).await.unwrap_err().to_string();
            assert!(err.contains(want), "{err}");
        }
    }

    #[tokio::test]
    async fn denied_paths_are_hidden() {
        let mut f = fixture();
        f.deny(&["src/busy.rs"]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(out.contains("0 over thresholds"), "{out}");
        assert!(out.contains("hidden by permission rules"), "{out}");
    }

    #[tokio::test]
    async fn empty_workspace_has_nothing_to_measure() {
        let out = run(&Fixture::new(&[]), json!({})).await.unwrap();
        assert!(out.starts_with("analyzed 0 files, 0 functions;"), "{out}");
    }
}
