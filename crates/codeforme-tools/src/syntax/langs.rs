//! The per-language table. Supporting another language means adding one [`LangSpec`]
//! entry to [`LANGS`] (and its grammar crate): node kinds are looked up by name, so no
//! code changes are needed. Use `tree-sitter parse` or the grammar's `node-types.json`
//! to find the kind names.

use super::{DefKind, LangSpec, Role};

use Role::{
    Arm, Catch, Closure, Elif, Else, Function, If, Jump, LabeledJump, LetElse, Loop, Switch,
    Ternary,
};

const RUST: &[(&str, Role)] = &[
    ("function_item", Function),
    ("closure_expression", Closure),
    ("if_expression", If),
    ("else_clause", Else),
    ("for_expression", Loop),
    ("while_expression", Loop),
    ("loop_expression", Loop),
    ("match_expression", Switch),
    ("match_arm", Arm),
    ("let_declaration", LetElse),
    ("break_expression", LabeledJump),
    ("continue_expression", LabeledJump),
];

const PYTHON: &[(&str, Role)] = &[
    ("function_definition", Function),
    ("lambda", Closure),
    ("if_statement", If),
    ("elif_clause", Elif),
    ("else_clause", Else),
    ("for_statement", Loop),
    ("while_statement", Loop),
    ("except_clause", Catch),
    ("except_group_clause", Catch),
    ("conditional_expression", Ternary),
    ("match_statement", Switch),
    ("case_clause", Arm),
    // a comprehension's filter and a `case` guard are both an `if_clause`
    ("if_clause", Ternary),
];

/// JavaScript, and TypeScript which only adds types.
const JAVASCRIPT: &[(&str, Role)] = &[
    ("function_declaration", Function),
    ("generator_function_declaration", Function),
    ("method_definition", Function),
    ("function_expression", Closure),
    ("generator_function", Closure),
    ("arrow_function", Closure),
    ("if_statement", If),
    ("else_clause", Else),
    ("for_statement", Loop),
    ("for_in_statement", Loop),
    ("while_statement", Loop),
    ("do_statement", Loop),
    ("catch_clause", Catch),
    ("ternary_expression", Ternary),
    ("switch_statement", Switch),
    ("switch_case", Arm),
    ("break_statement", LabeledJump),
    ("continue_statement", LabeledJump),
];

const GO: &[(&str, Role)] = &[
    ("function_declaration", Function),
    ("method_declaration", Function),
    ("func_literal", Closure),
    ("if_statement", If),
    ("for_statement", Loop),
    ("expression_switch_statement", Switch),
    ("type_switch_statement", Switch),
    ("select_statement", Switch),
    ("expression_case", Arm),
    ("type_case", Arm),
    ("communication_case", Arm),
    ("goto_statement", Jump),
    ("break_statement", LabeledJump),
    ("continue_statement", LabeledJump),
];

const C: &[(&str, Role)] = &[
    ("function_definition", Function),
    ("if_statement", If),
    ("else_clause", Else),
    ("for_statement", Loop),
    ("while_statement", Loop),
    ("do_statement", Loop),
    ("conditional_expression", Ternary),
    ("switch_statement", Switch),
    ("case_statement", Arm),
    ("goto_statement", Jump),
];

/// What C++ adds to C.
const CPP_EXTRA: &[(&str, Role)] = &[
    ("lambda_expression", Closure),
    ("for_range_loop", Loop),
    ("catch_clause", Catch),
];

pub(super) const COMMENTS: &[&str] = &["comment", "line_comment", "block_comment"];

use DefKind as K;

const RUST_DEFS: &[(&str, DefKind)] = &[
    ("function_item", K::Function),
    ("function_signature_item", K::Function),
    ("struct_item", K::Struct),
    ("union_item", K::Struct),
    ("enum_item", K::Enum),
    ("trait_item", K::Trait),
    ("impl_item", K::Impl),
    ("mod_item", K::Module),
    ("const_item", K::Const),
    ("static_item", K::Const),
    ("type_item", K::TypeAlias),
    ("macro_definition", K::Macro),
];

const PYTHON_DEFS: &[(&str, DefKind)] = &[
    ("function_definition", K::Function),
    ("class_definition", K::Class),
];

/// JavaScript, which TypeScript extends. A `const f = () => ...` or class field holding a
/// function is a definition; any other value is not.
const JAVASCRIPT_DEFS: &[(&str, DefKind)] = &[
    ("function_declaration", K::Function),
    ("generator_function_declaration", K::Function),
    ("class_declaration", K::Class),
    ("method_definition", K::Method),
    ("variable_declarator", K::Function),
    ("field_definition", K::Method),
];

const TYPESCRIPT_DEFS: &[(&str, DefKind)] = &[
    ("abstract_class_declaration", K::Class),
    ("interface_declaration", K::Interface),
    ("type_alias_declaration", K::TypeAlias),
    ("enum_declaration", K::Enum),
    ("internal_module", K::Module),
    ("function_signature", K::Function),
    ("method_signature", K::Method),
    ("abstract_method_signature", K::Method),
    ("public_field_definition", K::Method),
];

const GO_DEFS: &[(&str, DefKind)] = &[
    ("function_declaration", K::Function),
    ("method_declaration", K::Method),
    // refined to a struct or an interface by what it declares
    ("type_spec", K::TypeAlias),
    ("type_alias", K::TypeAlias),
    ("const_spec", K::Const),
];

const C_DEFS: &[(&str, DefKind)] = &[
    ("function_definition", K::Function),
    ("struct_specifier", K::Struct),
    ("union_specifier", K::Struct),
    ("enum_specifier", K::Enum),
    ("type_definition", K::TypeAlias),
    ("preproc_def", K::Macro),
    ("preproc_function_def", K::Macro),
];

const CPP_DEFS: &[(&str, DefKind)] = &[
    ("class_specifier", K::Class),
    ("namespace_definition", K::Module),
    ("alias_declaration", K::TypeAlias),
];

const RUST_RISKS: &[(&str, &str)] = &[
    ("unsafe", "(unsafe_block) @risk"),
    (
        "unsafe",
        "(function_item (function_modifiers \"unsafe\")) @risk",
    ),
    // `unsafe fn f();` in a trait
    (
        "unsafe",
        "(function_signature_item (function_modifiers \"unsafe\")) @risk",
    ),
    ("unsafe", "(impl_item \"unsafe\") @risk"),
    ("unsafe", "(trait_item \"unsafe\") @risk"),
    (
        "unsafe",
        "(call_expression function: (field_expression field: (field_identifier) @risk) (#match? @risk \"^(unwrap_unchecked|unwrap_err_unchecked)$\"))",
    ),
    (
        "unsafe",
        "(call_expression function: (scoped_identifier path: (identifier) @path name: (identifier) @risk) (#match? @path \"^(Option|Result)$\") (#match? @risk \"^(unwrap_unchecked|unwrap_err_unchecked)$\"))",
    ),
    (
        "unwrap",
        "(call_expression function: (field_expression field: (field_identifier) @risk) (#match? @risk \"^(unwrap|unwrap_err)$\"))",
    ),
    // `Option::unwrap(x)`
    (
        "unwrap",
        "(call_expression function: (scoped_identifier path: (identifier) @path name: (identifier) @risk) (#match? @path \"^(Option|Result)$\") (#match? @risk \"^(unwrap|unwrap_err)$\"))",
    ),
    (
        "expect",
        "(call_expression function: (field_expression field: (field_identifier) @risk) (#match? @risk \"^(expect|expect_err)$\"))",
    ),
    (
        "expect",
        "(call_expression function: (scoped_identifier path: (identifier) @path name: (identifier) @risk) (#match? @path \"^(Option|Result)$\") (#match? @risk \"^(expect|expect_err)$\"))",
    ),
    (
        "panic",
        "(macro_invocation macro: (identifier) @risk (#eq? @risk \"panic\"))",
    ),
    // `std::panic!` and `core::panic!`, and likewise below
    (
        "panic",
        "(macro_invocation macro: (scoped_identifier path: (identifier) @path name: (identifier) @risk) (#match? @path \"^(std|core)$\") (#eq? @risk \"panic\"))",
    ),
    (
        "todo",
        "(macro_invocation macro: (identifier) @risk (#eq? @risk \"todo\"))",
    ),
    (
        "todo",
        "(macro_invocation macro: (scoped_identifier path: (identifier) @path name: (identifier) @risk) (#match? @path \"^(std|core)$\") (#eq? @risk \"todo\"))",
    ),
    (
        "unimplemented",
        "(macro_invocation macro: (identifier) @risk (#eq? @risk \"unimplemented\"))",
    ),
    (
        "unimplemented",
        "(macro_invocation macro: (scoped_identifier path: (identifier) @path name: (identifier) @risk) (#match? @path \"^(std|core)$\") (#eq? @risk \"unimplemented\"))",
    ),
    (
        "unreachable",
        "(macro_invocation macro: (identifier) @risk (#eq? @risk \"unreachable\"))",
    ),
    (
        "unreachable",
        "(macro_invocation macro: (scoped_identifier path: (identifier) @path name: (identifier) @risk) (#match? @path \"^(std|core)$\") (#eq? @risk \"unreachable\"))",
    ),
];

const PYTHON_RISKS: &[(&str, &str)] = &[
    ("bare-except", "(except_clause . (block)) @risk"),
    (
        "eval",
        "(call function: (identifier) @risk (#eq? @risk \"eval\"))",
    ),
    (
        "exec",
        "(call function: (identifier) @risk (#eq? @risk \"exec\"))",
    ),
    (
        "os-system",
        "(call function: (attribute object: (identifier) @object attribute: (identifier) @risk) (#eq? @object \"os\") (#eq? @risk \"system\"))",
    ),
    (
        "pickle",
        "(call function: (attribute object: (identifier) @object attribute: (identifier) @risk) (#match? @object \"^(pickle|cPickle|_pickle)$\") (#match? @risk \"^(load|loads)$\"))",
    ),
    (
        "shell-true",
        "((call function: (attribute object: (identifier) @object attribute: (identifier) @function) arguments: (argument_list (keyword_argument name: (identifier) @keyword value: (true)))) @risk (#eq? @object \"subprocess\") (#match? @function \"^(run|call|check_call|check_output|Popen)$\") (#eq? @keyword \"shell\"))",
    ),
];

/// JavaScript, and TypeScript which only adds types.
const JAVASCRIPT_RISKS: &[(&str, &str)] = &[
    (
        "eval",
        "(call_expression function: (identifier) @risk (#eq? @risk \"eval\"))",
    ),
    (
        "new-function",
        "(new_expression constructor: (identifier) @risk (#eq? @risk \"Function\"))",
    ),
    (
        "inner-html",
        "(assignment_expression left: (member_expression property: (property_identifier) @risk (#match? @risk \"^(innerHTML|outerHTML)$\")))",
    ),
    (
        "document-write",
        "(call_expression function: (member_expression object: (identifier) @object property: (property_identifier) @risk) (#eq? @object \"document\") (#match? @risk \"^(write|writeln)$\"))",
    ),
];

/// What only the grammars that parse JSX can say (not plain TypeScript).
const JSX_RISKS: &[(&str, &str)] = &[(
    "inner-html",
    "(jsx_attribute (property_identifier) @risk (#eq? @risk \"dangerouslySetInnerHTML\"))",
)];

const GO_RISKS: &[(&str, &str)] = &[
    (
        "panic",
        "(call_expression function: (identifier) @risk (#eq? @risk \"panic\"))",
    ),
    // only reported when the file imports "unsafe" and the name is not a local one: see
    // `find_risky_code::imports_unsafe` and `find_risky_code::declares_unsafe`
    (
        "unsafe",
        "(selector_expression operand: (identifier) @risk (#eq? @risk \"unsafe\"))",
    ),
    // `unsafe.Pointer` as a type
    (
        "unsafe",
        "(qualified_type package: (package_identifier) @risk (#eq? @risk \"unsafe\"))",
    ),
];

/// C library calls that cannot be told how much room they have; C++ shares them.
const C_RISKS: &[(&str, &str)] = &[(
    "unsafe-call",
    "(call_expression function: (identifier) @risk (#match? @risk \"^(gets|strcpy|strcat|sprintf|vsprintf)$\"))",
)];

pub(crate) static LANGS: &[LangSpec] = &[
    LangSpec {
        name: "Rust",
        extensions: &["rs"],
        language: || tree_sitter_rust::LANGUAGE.into(),
        roles: &[RUST],
        binary_kinds: &["binary_expression"],
        bool_ops: &["&&", "||"],
        ignored_params: &[
            "comment",
            "line_comment",
            "block_comment",
            "self_parameter",
            "attribute_item",
        ],
        receiver_names: &[],
        wildcard_default: true,
        defs: &[RUST_DEFS],
        scope_sep: "::",
        risks: &[RUST_RISKS],
    },
    LangSpec {
        name: "Python",
        extensions: &["py", "pyi"],
        language: || tree_sitter_python::LANGUAGE.into(),
        roles: &[PYTHON],
        binary_kinds: &["boolean_operator"],
        bool_ops: &["and", "or"],
        ignored_params: &["comment", "keyword_separator", "positional_separator"],
        receiver_names: &["self", "cls"],
        wildcard_default: true,
        defs: &[PYTHON_DEFS],
        scope_sep: ".",
        risks: &[PYTHON_RISKS],
    },
    LangSpec {
        name: "JavaScript",
        extensions: &["js", "mjs", "cjs", "jsx"],
        language: || tree_sitter_javascript::LANGUAGE.into(),
        roles: &[JAVASCRIPT],
        binary_kinds: &["binary_expression"],
        bool_ops: &["&&", "||", "??"],
        ignored_params: COMMENTS,
        receiver_names: &[],
        wildcard_default: false,
        defs: &[JAVASCRIPT_DEFS],
        scope_sep: ".",
        risks: &[JAVASCRIPT_RISKS, JSX_RISKS],
    },
    LangSpec {
        name: "TypeScript",
        extensions: &["ts", "mts", "cts"],
        language: || tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        roles: &[JAVASCRIPT],
        binary_kinds: &["binary_expression"],
        bool_ops: &["&&", "||", "??"],
        ignored_params: COMMENTS,
        receiver_names: &[],
        wildcard_default: false,
        defs: &[JAVASCRIPT_DEFS, TYPESCRIPT_DEFS],
        scope_sep: ".",
        risks: &[JAVASCRIPT_RISKS],
    },
    LangSpec {
        name: "TSX",
        extensions: &["tsx"],
        language: || tree_sitter_typescript::LANGUAGE_TSX.into(),
        roles: &[JAVASCRIPT],
        binary_kinds: &["binary_expression"],
        bool_ops: &["&&", "||", "??"],
        ignored_params: COMMENTS,
        receiver_names: &[],
        wildcard_default: false,
        defs: &[JAVASCRIPT_DEFS, TYPESCRIPT_DEFS],
        scope_sep: ".",
        risks: &[JAVASCRIPT_RISKS, JSX_RISKS],
    },
    LangSpec {
        name: "Go",
        extensions: &["go"],
        language: || tree_sitter_go::LANGUAGE.into(),
        roles: &[GO],
        binary_kinds: &["binary_expression"],
        bool_ops: &["&&", "||"],
        ignored_params: COMMENTS,
        receiver_names: &[],
        wildcard_default: false,
        defs: &[GO_DEFS],
        scope_sep: ".",
        risks: &[GO_RISKS],
    },
    LangSpec {
        name: "C",
        extensions: &["c"],
        language: || tree_sitter_c::LANGUAGE.into(),
        roles: &[C],
        binary_kinds: &["binary_expression"],
        bool_ops: &["&&", "||"],
        ignored_params: COMMENTS,
        receiver_names: &[],
        wildcard_default: false,
        defs: &[C_DEFS],
        scope_sep: "::",
        risks: &[C_RISKS],
    },
    LangSpec {
        name: "C++",
        // `.h` is C++: its grammar reads nearly all C, while C code cannot read C++ headers.
        extensions: &["cc", "cpp", "cxx", "c++", "h", "hh", "hpp", "hxx"],
        language: || tree_sitter_cpp::LANGUAGE.into(),
        roles: &[C, CPP_EXTRA],
        binary_kinds: &["binary_expression"],
        bool_ops: &["&&", "||"],
        ignored_params: COMMENTS,
        receiver_names: &[],
        wildcard_default: false,
        defs: &[C_DEFS, CPP_DEFS],
        scope_sep: "::",
        risks: &[C_RISKS],
    },
];
