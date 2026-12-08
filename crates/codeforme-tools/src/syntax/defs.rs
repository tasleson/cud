//! Definitions in a syntax tree: the functions, types, modules and constants an outline or
//! a symbol search lists. Which node kinds count is data (`LangSpec::defs`); the names,
//! signatures, nesting and scopes are worked out here once for every language.

use super::{DefKind, LangSpec, Role, children, text};
use tree_sitter::{Node, Tree};

/// Longest signature shown, in characters.
const SIGNATURE_CHARS: usize = 160;
/// Longest name kept, in characters.
const NAME_CHARS: usize = 80;
/// Node kinds that are a definition only when they hold a function: `const f = () => 1`.
const VALUE_KINDS: [&str; 3] = [
    "variable_declarator",
    "field_definition",
    "public_field_definition",
];
/// C-family type specifiers that declare something only when they have a body.
const BODY_REQUIRED: [&str; 4] = [
    "struct_specifier",
    "union_specifier",
    "enum_specifier",
    "class_specifier",
];
/// Definitions that turn a function directly inside them into a method.
const METHOD_OWNERS: [DefKind; 5] = [
    DefKind::Impl,
    DefKind::Trait,
    DefKind::Class,
    DefKind::Interface,
    DefKind::Struct,
];

impl DefKind {
    pub(crate) const ALL: [DefKind; 12] = [
        DefKind::Function,
        DefKind::Method,
        DefKind::Struct,
        DefKind::Class,
        DefKind::Enum,
        DefKind::Trait,
        DefKind::Interface,
        DefKind::Impl,
        DefKind::Module,
        DefKind::Const,
        DefKind::TypeAlias,
        DefKind::Macro,
    ];

    /// The name tools print and accept.
    pub(crate) fn label(self) -> &'static str {
        match self {
            DefKind::Function => "function",
            DefKind::Method => "method",
            DefKind::Struct => "struct",
            DefKind::Class => "class",
            DefKind::Enum => "enum",
            DefKind::Trait => "trait",
            DefKind::Interface => "interface",
            DefKind::Impl => "impl",
            DefKind::Module => "module",
            DefKind::Const => "const",
            DefKind::TypeAlias => "type",
            DefKind::Macro => "macro",
        }
    }

    pub(crate) fn from_label(label: &str) -> Option<DefKind> {
        Self::ALL.into_iter().find(|k| k.label() == label)
    }
}

/// One definition found in a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Definition {
    pub kind: DefKind,
    pub name: String,
    /// The declaration up to its body, on one line.
    pub signature: String,
    /// 1-based first and last line.
    pub line: usize,
    pub end_line: usize,
    /// How many definitions enclose this one.
    pub depth: usize,
    /// The enclosing definitions' names joined by the language's separator, `None` at the
    /// top level.
    pub scope: Option<String>,
}

/// Every definition in the tree, in source order. Nested ones are included, except
/// constants and function-valued variables inside a function, which are locals. A node
/// without a name (`export default function () {}`) is not a definition, but what is
/// inside it still is.
pub(crate) fn definitions(tree: &Tree, spec: &LangSpec, source: &[u8]) -> Vec<Definition> {
    struct Frame<'t> {
        node: Node<'t>,
        /// Index of the enclosing definition.
        parent: Option<usize>,
        in_function: bool,
    }
    let mut found: Vec<Definition> = Vec::new();
    // iterative: source nesting depth is untrusted and the stack small
    let mut stack = vec![Frame {
        node: tree.root_node(),
        parent: None,
        in_function: false,
    }];
    while let Some(Frame {
        node,
        parent,
        in_function,
    }) = stack.pop()
    {
        let mut parent_now = parent;
        let mut in_function_now = in_function;
        if let Some(def) = define(node, spec, source, parent.map(|p| &found[p]), in_function) {
            in_function_now |= matches!(def.kind, DefKind::Function | DefKind::Method);
            parent_now = Some(found.len());
            found.push(def);
        }
        // reversed so the pops come in source order
        stack.extend(children(node).into_iter().rev().map(|(c, _)| Frame {
            node: c,
            parent: parent_now,
            in_function: in_function_now,
        }));
    }
    found
}

fn define(
    node: Node<'_>,
    spec: &LangSpec,
    source: &[u8],
    parent: Option<&Definition>,
    in_function: bool,
) -> Option<Definition> {
    let mut kind = spec.def_kind(node.kind())?;
    let local = matches!(kind, DefKind::Const) || VALUE_KINDS.contains(&node.kind());
    if local && in_function {
        return None;
    }
    if VALUE_KINDS.contains(&node.kind()) && !holds_function(node, spec) {
        return None;
    }
    // a C struct mentioned in a declaration (`struct S *p`) has no body and declares nothing
    if BODY_REQUIRED.contains(&node.kind()) && node.child_by_field_name("body").is_none() {
        return None;
    }
    let name = name_of(node, source)?;
    kind = refine(kind, node);
    if kind == DefKind::Function && parent.is_some_and(|p| METHOD_OWNERS.contains(&p.kind)) {
        kind = DefKind::Method;
    }
    let scope = receiver(node, source).or_else(|| {
        parent.map(|p| match &p.scope {
            Some(outer) => format!("{outer}{}{}", spec.scope_sep, p.name),
            None => p.name.clone(),
        })
    });
    Some(Definition {
        kind,
        name,
        signature: signature(node, source),
        line: node.start_position().row + 1,
        end_line: last_line(node),
        depth: parent.map_or(0, |p| p.depth + 1),
        scope,
    })
}

/// 1-based last line; a node that ends with its newline (`#define`) does not own the next line.
fn last_line(node: Node<'_>) -> usize {
    let (start, end) = (node.start_position(), node.end_position());
    if end.column == 0 && end.row > start.row {
        end.row
    } else {
        end.row + 1
    }
}

/// Is the value of this variable or field a function?
fn holds_function(node: Node<'_>, spec: &LangSpec) -> bool {
    node.child_by_field_name("value")
        .is_some_and(|v| matches!(spec.role(v.kind()), Some(Role::Closure | Role::Function)))
}

/// Go declares structs and interfaces with `type Name struct {...}`.
fn refine(kind: DefKind, node: Node<'_>) -> DefKind {
    if node.kind() != "type_spec" {
        return kind;
    }
    match node.child_by_field_name("type").map(|t| t.kind()) {
        Some("struct_type") => DefKind::Struct,
        Some("interface_type") => DefKind::Interface,
        _ => kind,
    }
}

/// The name a definition is listed under.
fn name_of(node: Node<'_>, source: &[u8]) -> Option<String> {
    let named = if node.kind() == "impl_item" {
        node.child_by_field_name("type").map(bare_type)
    } else {
        node.child_by_field_name("name")
            .or_else(|| node.child_by_field_name("property"))
            .or_else(|| innermost_declarator(node))
    }?;
    let full = text(named, source);
    let first = full.lines().next().unwrap_or("").trim();
    (!first.is_empty()).then(|| codeforme_core::clip(first, NAME_CHARS))
}

/// `Foo` for `Foo<T>` and `&Foo`.
fn bare_type(mut ty: Node<'_>) -> Node<'_> {
    while matches!(ty.kind(), "generic_type" | "reference_type") {
        match ty.child_by_field_name("type") {
            Some(inner) => ty = inner,
            None => break,
        }
    }
    ty
}

/// The identifier at the bottom of C-style declarators: `f` in `int *f(int a)`, `A::f` for
/// a method defined outside its class.
fn innermost_declarator(node: Node<'_>) -> Option<Node<'_>> {
    let mut cur = node.child_by_field_name("declarator")?;
    while let Some(inner) = cur.child_by_field_name("declarator") {
        cur = inner;
    }
    Some(cur)
}

/// The type a Go method belongs to, from its receiver `(r *Type)`.
fn receiver(node: Node<'_>, source: &[u8]) -> Option<String> {
    if node.kind() != "method_declaration" {
        return None;
    }
    let mut stack = vec![node.child_by_field_name("receiver")?];
    while let Some(n) = stack.pop() {
        if n.kind() == "type_identifier" {
            return Some(text(n, source).into_owned());
        }
        stack.extend(children(n).into_iter().rev().map(|(c, _)| c));
    }
    None
}

/// The declaration up to its body, whitespace collapsed to single spaces. Without a body,
/// the first line. It starts with the keyword that declares it where the language has one
/// (`fn`, `def`, `const`, `type`), so a tool can show it as it is.
fn signature(node: Node<'_>, source: &[u8]) -> String {
    let span = declaration_span(node);
    let decl = String::from_utf8_lossy(&source[span.start..span.end]);
    let decl = if span.has_body {
        decl.as_ref()
    } else {
        decl.lines().next().unwrap_or("")
    };
    let keyword = span.keyword.map_or_else(String::new, |(s, e)| {
        String::from_utf8_lossy(&source[s..e]).into_owned()
    });
    let one_line = format!("{keyword} {decl}")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    codeforme_core::clip(one_line.trim_end_matches('{').trim_end(), SIGNATURE_CHARS)
}

/// Where a signature comes from in the source.
struct Span {
    /// The keyword of a declaration that names several things, when it is not part of
    /// `start..end`: the `const` of `const a = 1, f = () => 1` for `f`.
    keyword: Option<(usize, usize)>,
    start: usize,
    end: usize,
    has_body: bool,
}

/// The byte range of the declaration before the body, and whether there is a body.
fn declaration_span(node: Node<'_>) -> Span {
    let mut keyword = None;
    let mut start = node.start_byte();
    let mut body = node.child_by_field_name("body");
    // one name in the declaration, and not a parenthesised group of them
    let alone = |decl: Node<'_>| {
        decl.named_child_count() == 1
            && !(0..decl.child_count()).any(|i| decl.child(i).is_some_and(|c| c.kind() == "("))
    };
    if VALUE_KINDS.contains(&node.kind()) {
        // `const f = (a) => ...`: the keyword belongs to the declaration around it
        body = node
            .child_by_field_name("value")
            .and_then(|v| v.child_by_field_name("body"));
        if let Some(decl) = node
            .parent()
            .filter(|p| matches!(p.kind(), "lexical_declaration" | "variable_declaration"))
        {
            if alone(decl) {
                start = decl.start_byte();
            } else {
                keyword = decl.child(0).map(|k| (k.start_byte(), k.end_byte()));
            }
        }
    } else if matches!(node.kind(), "type_spec" | "type_alias" | "const_spec") {
        // Go: `type S struct {..}` and `const K = 1`, unless they are in a group
        if let Some(decl) = node
            .parent()
            .filter(|p| matches!(p.kind(), "type_declaration" | "const_declaration"))
            && alone(decl)
        {
            start = decl.start_byte();
        }
    }
    match body {
        Some(b) => Span {
            keyword,
            start,
            end: b.start_byte().max(start),
            has_body: true,
        },
        None => Span {
            keyword,
            start,
            end: node.end_byte(),
            has_body: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::{lang_for_path, parse};
    use std::path::Path;

    /// `depth kind name [scope] line-end: signature` for every definition.
    fn listed(ext: &str, source: &str) -> Vec<String> {
        let spec = lang_for_path(Path::new(&format!("f.{ext}"))).unwrap();
        let tree = parse(spec, source.as_bytes()).unwrap();
        definitions(&tree, spec, source.as_bytes())
            .into_iter()
            .map(|d| {
                format!(
                    "{}{} {} [{}] {}-{}: {}",
                    "  ".repeat(d.depth),
                    d.kind.label(),
                    d.name,
                    d.scope.as_deref().unwrap_or(""),
                    d.line,
                    d.end_line,
                    d.signature
                )
            })
            .collect()
    }

    struct Case {
        label: &'static str,
        ext: &'static str,
        source: &'static str,
        expect: &'static [&'static str],
    }

    const CASES: &[Case] = &[
        Case {
            label: "rust",
            ext: "rs",
            source: "pub struct Point<T> { x: T }\nstruct Unit;\nstruct Pair(i32, i32);\nenum Shape { A, B }\ntrait Draw {\n    fn draw(&self);\n    fn name(&self) -> String { String::new() }\n}\nimpl<T> Point<T> {\n    pub fn new(x: T) -> Self {\n        fn helper() {}\n        const LOCAL: u8 = 1;\n        Point { x }\n    }\n}\nimpl Draw for Unit {\n    fn draw(&self) {}\n}\nmod inner {\n    pub const MAX: usize = 3;\n    pub type Id = u32;\n}\nmacro_rules! m { () => {} }\nstatic S: i32 = 1;\n",
            expect: &[
                "struct Point [] 1-1: pub struct Point<T>",
                "struct Unit [] 2-2: struct Unit;",
                "struct Pair [] 3-3: struct Pair",
                "enum Shape [] 4-4: enum Shape",
                "trait Draw [] 5-8: trait Draw",
                "  method draw [Draw] 6-6: fn draw(&self);",
                "  method name [Draw] 7-7: fn name(&self) -> String",
                "impl Point [] 9-15: impl<T> Point<T>",
                "  method new [Point] 10-14: pub fn new(x: T) -> Self",
                "    function helper [Point::new] 11-11: fn helper()",
                "impl Unit [] 16-18: impl Draw for Unit",
                "  method draw [Unit] 17-17: fn draw(&self)",
                "module inner [] 19-22: mod inner",
                "  const MAX [inner] 20-20: pub const MAX: usize = 3;",
                "  type Id [inner] 21-21: pub type Id = u32;",
                "macro m [] 23-23: macro_rules! m { () => {} }",
                "const S [] 24-24: static S: i32 = 1;",
            ],
        },
        Case {
            label: "python",
            ext: "py",
            source: "import os\n\n@decorator\ndef top(a, b=1):\n    def inner():\n        pass\n\nclass Base(Object):\n    x = 1\n\n    def method(self):\n        pass\n\n    @staticmethod\n    def make():\n        pass\n",
            expect: &[
                "function top [] 4-6: def top(a, b=1):",
                "  function inner [top] 5-6: def inner():",
                "class Base [] 8-16: class Base(Object):",
                "  method method [Base] 11-12: def method(self):",
                "  method make [Base] 15-16: def make():",
            ],
        },
        Case {
            label: "javascript",
            ext: "js",
            source: "function a(x) { const cb = () => 1; return x; }\nconst b = (y) => {\n  return y;\n};\nconst plain = 5;\nclass K extends Base {\n  m() {}\n  handler = () => {};\n  static s() {}\n}\nexport default function () {}\nconst p = 1, g = (a) => a, h = 2;\nlet x = () => 1, y = 2;\n",
            expect: &[
                "function a [] 1-1: function a(x)",
                "function b [] 2-4: const b = (y) =>",
                "class K [] 6-10: class K extends Base",
                "  method m [K] 7-7: m()",
                "  method handler [K] 8-8: handler = () =>",
                "  method s [K] 9-9: static s()",
                "function g [] 12-12: const g = (a) =>",
                "function x [] 13-13: let x = () =>",
            ],
        },
        Case {
            label: "typescript",
            ext: "ts",
            source: "interface Shape { area(): number; }\ntype Id = string | number;\nenum Color { Red }\nabstract class Base { abstract go(): void; run(): void {} }\nnamespace N {\n  export function f(): void {}\n}\ndeclare function ext(a: number): string;\n",
            expect: &[
                "interface Shape [] 1-1: interface Shape",
                "  method area [Shape] 1-1: area(): number",
                "type Id [] 2-2: type Id = string | number;",
                "enum Color [] 3-3: enum Color",
                "class Base [] 4-4: abstract class Base",
                "  method go [Base] 4-4: abstract go(): void",
                "  method run [Base] 4-4: run(): void",
                "module N [] 5-7: namespace N",
                "  function f [N] 6-6: function f(): void",
                "function ext [] 8-8: function ext(a: number): string;",
            ],
        },
        Case {
            label: "tsx",
            ext: "tsx",
            source: "export const App = () => <div/>;\nfunction Inner(): JSX.Element { return <p/>; }\n",
            expect: &[
                "function App [] 1-1: const App = () =>",
                "function Inner [] 2-2: function Inner(): JSX.Element",
            ],
        },
        Case {
            label: "go",
            ext: "go",
            source: "package main\n\ntype S struct { a int }\ntype I interface { M() }\ntype Alias = int\ntype Named int\nconst K = 1\nconst (\n\tG = 2\n)\nfunc F(a int) int { return a }\nfunc (s *S) Run() {}\nfunc (g Gen[T]) Get() {}\n",
            expect: &[
                "struct S [] 3-3: type S struct { a int }",
                "interface I [] 4-4: type I interface { M() }",
                "type Alias [] 5-5: type Alias = int",
                "type Named [] 6-6: type Named int",
                "const K [] 7-7: const K = 1",
                "const G [] 9-9: G = 2",
                "function F [] 11-11: func F(a int) int",
                "method Run [S] 12-12: func (s *S) Run()",
                "method Get [Gen] 13-13: func (g Gen[T]) Get()",
            ],
        },
        Case {
            label: "c",
            ext: "c",
            source: "#define MAX 3\n#define SQ(x) ((x)*(x))\nstruct S { int a; };\nenum E { A };\ntypedef unsigned int uint;\nstatic int *f(int a) { return 0; }\nint g(void);\nstruct S *p;\n",
            expect: &[
                "macro MAX [] 1-1: #define MAX 3",
                "macro SQ [] 2-2: #define SQ(x) ((x)*(x))",
                "struct S [] 3-3: struct S",
                "enum E [] 4-4: enum E",
                "type uint [] 5-5: typedef unsigned int uint;",
                "function f [] 6-6: static int *f(int a)",
            ],
        },
        Case {
            label: "c++",
            ext: "cpp",
            source: "namespace ns {\nclass Foo {\npublic:\n  void bar() {}\n};\n}\nvoid Foo::baz() {}\nusing Id = int;\nnamespace { int hidden; }\n",
            expect: &[
                "module ns [] 1-6: namespace ns",
                "  class Foo [ns] 2-5: class Foo",
                "    method bar [ns::Foo] 4-4: void bar()",
                "function Foo::baz [] 7-7: void Foo::baz()",
                "type Id [] 8-8: using Id = int;",
            ],
        },
        Case {
            label: "empty file",
            ext: "rs",
            source: "",
            expect: &[],
        },
    ];

    #[test]
    fn definitions_per_language() {
        for c in CASES {
            assert_eq!(listed(c.ext, c.source), c.expect, "{}", c.label);
        }
    }

    #[test]
    fn kind_labels_round_trip() {
        for k in DefKind::ALL {
            assert_eq!(DefKind::from_label(k.label()), Some(k));
        }
        assert_eq!(DefKind::from_label("nope"), None);
    }
}
