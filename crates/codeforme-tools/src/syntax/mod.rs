//! Tree-sitter parsing shared by the code analysis tools (`code_metrics`, `outline` and the
//! symbol and risk searches). It lives here, in the tools crate, because those tools are its
//! only users and it needs no types of its own beyond the language table, so a separate
//! crate would only add a layer.
//!
//! [`LANGS`] describes each supported language as data: file extensions, the grammar, the
//! node kinds that play a [`Role`] and those that declare a [`DefKind`]. [`parse`] gives a
//! syntax tree, [`functions`] lists the functions in it with their name, parameter count and
//! line range and [`definitions`] everything an outline lists.

mod defs;
mod langs;
pub(crate) mod sources;

pub(crate) use defs::{Definition, definitions};
pub(crate) use langs::LANGS;

/// Is a node of this kind a comment, in any supported language?
pub(crate) fn is_comment(kind: &str) -> bool {
    langs::COMMENTS.contains(&kind)
}

use std::ops::ControlFlow;
use std::path::Path;
use std::time::{Duration, Instant};
use tree_sitter::{Language, Node, Parser, Query, Tree};

/// Longest a single file may take to parse; tree-sitter checks it while parsing.
const PARSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest name shown for a function, in characters.
const NAME_CHARS: usize = 60;
/// Where an anonymous function takes its name from: `(field naming the target, field
/// holding the function)` of the node it is the direct value of. `a = b || (() => {})` or
/// `a || function () {}` therefore name nothing: the function is not the assigned value.
const ASSIGNED_TO_FIELDS: [(&str, &str); 6] = [
    ("name", "value"),
    ("left", "right"),
    ("key", "value"),
    ("declarator", "value"),
    ("pattern", "value"),
    // JavaScript class fields: `handler = () => {}`
    ("property", "value"),
];

/// What a node kind means for analysis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// A named function or method.
    Function,
    /// An anonymous function: closure, lambda, arrow function, function literal.
    Closure,
    If,
    /// `elif` (a clause that tests a condition of its own).
    Elif,
    /// `else` clause; counts only below an `if` or `elif`.
    Else,
    /// `for`, `while`, `loop`, `do`.
    Loop,
    /// `catch` or `except`.
    Catch,
    /// Conditional expression `a ? b : c`.
    Ternary,
    /// `switch` or `match`: one decision made of several [`Role::Arm`]s.
    Switch,
    /// One `case` or match arm; the default arm does not add a path.
    Arm,
    /// `goto`: one more step in the reading, whatever the nesting.
    Jump,
    /// `break`/`continue`; a jump only when it names a label.
    LabeledJump,
    /// Rust `let ... else { ... }`; a branch only when it has the `else` block.
    LetElse,
}

/// Everything the analysis needs to know about one language.
pub(crate) struct LangSpec {
    pub name: &'static str,
    /// File extensions, lower case, without the dot.
    pub extensions: &'static [&'static str],
    pub language: fn() -> Language,
    /// Node kinds by role; several sets so a dialect can extend its parent's.
    pub roles: &'static [&'static [(&'static str, Role)]],
    /// Node kinds of binary expressions, whose `operator` field is checked against `bool_ops`.
    pub binary_kinds: &'static [&'static str],
    /// Short-circuit boolean operators.
    pub bool_ops: &'static [&'static str],
    /// Children of a parameter list that are not parameters.
    pub ignored_params: &'static [&'static str],
    /// A leading parameter with one of these names is not counted (`self`, `cls`).
    pub receiver_names: &'static [&'static str],
    /// A match arm or `case` whose pattern is a lone `_` is the default one (Rust, Python;
    /// in C or JavaScript `_` is an ordinary name).
    pub wildcard_default: bool,
    /// Node kinds that declare something worth listing in an outline, by kind of
    /// definition; several sets so a dialect can extend its parent's.
    pub defs: &'static [&'static [(&'static str, DefKind)]],
    /// What joins the names of the enclosing definitions in a scope (`Type::method`).
    pub scope_sep: &'static str,
    /// Tree-sitter queries for risky constructs as `(kind, pattern)`; every pattern
    /// captures the node to report as `@risk`.
    pub risks: &'static [&'static [(&'static str, &'static str)]],
}

/// What a definition declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DefKind {
    Function,
    Method,
    Struct,
    Class,
    Enum,
    Trait,
    Interface,
    Impl,
    Module,
    Const,
    TypeAlias,
    Macro,
}

impl LangSpec {
    pub(crate) fn def_kind(&self, kind: &str) -> Option<DefKind> {
        self.defs
            .iter()
            .flat_map(|set| set.iter())
            .find_map(|(k, d)| (*k == kind).then_some(*d))
    }

    /// One query holding every risk pattern, and the kind of each pattern by its index.
    pub(crate) fn risk_query(&self) -> Result<(Query, Vec<&'static str>), String> {
        let patterns: Vec<&(&str, &str)> = self.risks.iter().flat_map(|set| set.iter()).collect();
        let source: String = patterns.iter().map(|(_, p)| format!("{p}\n")).collect();
        let query = Query::new(&(self.language)(), &source)
            .map_err(|e| format!("{} risk query unusable: {e}", self.name))?;
        Ok((query, patterns.iter().map(|(k, _)| *k).collect()))
    }

    pub(crate) fn role(&self, kind: &str) -> Option<Role> {
        self.roles
            .iter()
            .flat_map(|set| set.iter())
            .find_map(|(k, r)| (*k == kind).then_some(*r))
    }

    /// Is `node` a `&&`-style expression, and which operator?
    pub(crate) fn bool_op<'t>(&self, node: Node<'t>) -> Option<&'t str> {
        if !self.binary_kinds.contains(&node.kind()) {
            return None;
        }
        let op = node.child_by_field_name("operator")?.kind();
        self.bool_ops.contains(&op).then_some(op)
    }
}

/// Every kind of risk some language reports, in table order without repeats.
pub(crate) fn risk_kinds() -> Vec<&'static str> {
    let mut kinds: Vec<&'static str> = Vec::new();
    for (kind, _) in LANGS
        .iter()
        .flat_map(|l| l.risks.iter())
        .flat_map(|set| set.iter())
    {
        if !kinds.contains(kind) {
            kinds.push(kind);
        }
    }
    kinds
}

/// The language for a file, by extension.
pub(crate) fn lang_for_path(path: &Path) -> Option<&'static LangSpec> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    LANGS.iter().find(|l| l.extensions.contains(&ext.as_str()))
}

/// Parse `source`. Syntax errors do not fail the parse: the tree has error nodes and
/// `root_node().has_error()` is true. Fails only on a timeout or an unusable grammar.
pub(crate) fn parse(spec: &LangSpec, source: &[u8]) -> Result<Tree, String> {
    let mut parser = Parser::new();
    parser
        .set_language(&(spec.language)())
        .map_err(|e| format!("{} grammar unusable: {e}", spec.name))?;
    let deadline = Instant::now() + PARSE_TIMEOUT;
    let mut stop = |_: &tree_sitter::ParseState| {
        if Instant::now() > deadline {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let options = tree_sitter::ParseOptions::new().progress_callback(&mut stop);
    parser
        .parse_with_options(
            &mut |at, _| &source[at.min(source.len())..],
            None,
            Some(options),
        )
        .ok_or_else(|| format!("parsing took longer than {}s", PARSE_TIMEOUT.as_secs()))
}

/// A function found in a tree.
#[derive(Debug, Clone)]
pub(crate) struct Func<'t> {
    pub node: Node<'t>,
    pub name: String,
    pub params: usize,
    /// 1-based first and last line.
    pub line: usize,
    pub end_line: usize,
}

/// Children of `node` with the field each one fills.
pub(crate) fn children<'t>(node: Node<'t>) -> Vec<(Node<'t>, Option<&'t str>)> {
    let mut cursor = node.walk();
    let mut out = Vec::with_capacity(node.child_count() as usize);
    if cursor.goto_first_child() {
        loop {
            out.push((cursor.node(), cursor.field_name()));
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    out
}

/// Every function in the tree, in source order: named functions and methods (nested ones
/// too) and anonymous functions that are not inside another function. An anonymous
/// function inside a function belongs to it.
pub(crate) fn functions<'t>(tree: &'t Tree, spec: &LangSpec, source: &[u8]) -> Vec<Func<'t>> {
    let mut found = Vec::new();
    // iterative: source nesting depth is untrusted and the stack small
    let mut stack = vec![(tree.root_node(), false)];
    while let Some((node, inside)) = stack.pop() {
        let mut inside_now = inside;
        match spec.role(node.kind()) {
            Some(Role::Function) => {
                found.push(describe(node, spec, source));
                inside_now = true;
            }
            Some(Role::Closure) if !inside => {
                found.push(describe(node, spec, source));
                inside_now = true;
            }
            _ => {}
        }
        // reversed so the pops come in source order
        stack.extend(
            children(node)
                .into_iter()
                .rev()
                .map(|(c, _)| (c, inside_now)),
        );
    }
    found.sort_by_key(|f| f.node.start_byte());
    found
}

fn describe<'t>(node: Node<'t>, spec: &LangSpec, source: &[u8]) -> Func<'t> {
    Func {
        node,
        name: name_of(node, spec, source),
        params: param_count(node, spec, source),
        line: node.start_position().row + 1,
        end_line: node.end_position().row + 1,
    }
}

pub(super) fn text<'a>(node: Node<'_>, source: &'a [u8]) -> std::borrow::Cow<'a, str> {
    String::from_utf8_lossy(&source[node.start_byte()..node.end_byte()])
}

/// The declarator that carries the parameter list, for C-like grammars where it is nested
/// in `declarator` fields (`int *f(int a)`).
pub(super) fn declarator_with_params(node: Node<'_>) -> Option<Node<'_>> {
    let mut cur = node;
    while let Some(d) = cur.child_by_field_name("declarator") {
        if d.child_by_field_name("parameters").is_some() {
            return Some(d);
        }
        cur = d;
    }
    None
}

fn name_of(node: Node<'_>, spec: &LangSpec, source: &[u8]) -> String {
    let named = node
        .child_by_field_name("name")
        .or_else(|| declarator_with_params(node).and_then(|d| d.child_by_field_name("declarator")));
    let target = named.or_else(|| assigned_to(node, spec));
    let Some(target) = target else {
        return "<anonymous>".into();
    };
    let full = text(target, source);
    let name = codeforme_core::clip(full.lines().next().unwrap_or(""), NAME_CHARS);
    match owner_type(node, source) {
        Some(owner) => format!("{owner}::{name}"),
        None => name,
    }
}

/// What `node`, an anonymous function, is the direct value of.
fn assigned_to<'t>(node: Node<'t>, spec: &LangSpec) -> Option<Node<'t>> {
    let parent = node.parent()?;
    // `a || function () {}`: the operands of an operator are not assigned to anything
    if spec.binary_kinds.contains(&parent.kind()) {
        return None;
    }
    let field = children(parent)
        .into_iter()
        .find_map(|(c, f)| (c.id() == node.id()).then_some(f))??;
    ASSIGNED_TO_FIELDS
        .iter()
        .filter(|(_, value)| *value == field)
        .find_map(|(target, _)| parent.child_by_field_name(target))
        .filter(|t| t.id() != node.id())
}

/// The type a Rust method belongs to: `Type` for `impl Type`, `impl<T> Type<T>` and
/// `impl Trait for Type`, the trait for a method in a `trait` block.
fn owner_type<'a>(node: Node<'_>, source: &'a [u8]) -> Option<std::borrow::Cow<'a, str>> {
    if node.kind() != "function_item" {
        return None;
    }
    let block = node.parent().filter(|p| p.kind() == "declaration_list")?;
    let owner = block.parent()?;
    let mut ty = match owner.kind() {
        "impl_item" => owner.child_by_field_name("type")?,
        "trait_item" => owner.child_by_field_name("name")?,
        _ => return None,
    };
    // `Foo<T>` and `&Foo` are `Foo`
    while matches!(ty.kind(), "generic_type" | "reference_type") {
        ty = ty.child_by_field_name("type")?;
    }
    Some(text(ty, source))
}

/// Parameters of a function, not counting a leading `self`/`cls` or a lone `void`.
fn param_count(node: Node<'_>, spec: &LangSpec, source: &[u8]) -> usize {
    // JavaScript's `x => ...` has a bare `parameter`
    if node.child_by_field_name("parameter").is_some() {
        return 1;
    }
    let Some(list) = node
        .child_by_field_name("parameters")
        .or_else(|| declarator_with_params(node).and_then(|d| d.child_by_field_name("parameters")))
    else {
        return 0;
    };
    let mut cursor = list.walk();
    let params: Vec<Node<'_>> = list
        .named_children(&mut cursor)
        .filter(|c| !spec.ignored_params.contains(&c.kind()))
        .collect();
    let skip_first = params
        .first()
        .is_some_and(|p| spec.receiver_names.contains(&text(*p, source).as_ref()));
    let skip_void = params.len() == 1 && text(params[0], source) == "void";
    if skip_void {
        return 0;
    }
    params
        .iter()
        .skip(usize::from(skip_first))
        .map(|p| {
            // Go declares several names with one type: `a, b int`
            let names = children(*p)
                .iter()
                .filter(|(_, f)| *f == Some("name"))
                .count();
            names.max(1)
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(ext: &str, source: &str) -> Vec<(String, usize, usize)> {
        let spec = lang_for_path(Path::new(&format!("f.{ext}"))).unwrap();
        let tree = parse(spec, source.as_bytes()).unwrap();
        functions(&tree, spec, source.as_bytes())
            .into_iter()
            .map(|f| (f.name, f.params, f.line))
            .collect()
    }

    #[test]
    fn languages_are_found_by_extension() {
        for (path, lang) in [
            ("a.rs", Some("Rust")),
            ("a.PY", Some("Python")),
            ("dir/a.tsx", Some("TSX")),
            ("a.ts", Some("TypeScript")),
            ("a.jsx", Some("JavaScript")),
            ("a.go", Some("Go")),
            ("a.c", Some("C")),
            ("a.h", Some("C++")),
            ("a.cc", Some("C++")),
            ("a.md", None),
            ("Makefile", None),
        ] {
            assert_eq!(
                lang_for_path(Path::new(path)).map(|l| l.name),
                lang,
                "{path}"
            );
        }
    }

    #[test]
    fn extensions_are_unique_and_lower_case() {
        let mut seen = std::collections::HashSet::new();
        for ext in LANGS.iter().flat_map(|l| l.extensions) {
            assert_eq!(*ext, ext.to_ascii_lowercase());
            assert!(seen.insert(*ext), "{ext} belongs to two languages");
        }
    }

    #[test]
    fn named_closures_and_nested_functions_are_listed_as_documented() {
        // a closure inside a function is not listed; a nested fn is; a top-level closure is
        let found = listed(
            "rs",
            "fn a() { let c = |x| x; fn b(p: i32) {} }\nconst F: fn(i32) -> i32 = |y| y;\n",
        );
        assert_eq!(
            found,
            [("a".into(), 0, 1), ("b".into(), 1, 1), ("F".into(), 1, 2)]
        );
    }

    #[test]
    fn anonymous_functions_without_a_target_are_named() {
        assert_eq!(
            listed("js", "export default () => {};\n"),
            [("<anonymous>".into(), 0, 1)]
        );
    }
}
