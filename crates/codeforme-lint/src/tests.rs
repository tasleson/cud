use super::*;
use std::fs;

fn d(path: &str, line: u32, col: u32, sev: Severity, rule: &str, msg: &str) -> RawDiagnostic {
    RawDiagnostic {
        path: path.into(),
        line,
        column: col,
        severity: sev,
        rule: rule.into(),
        message: msg.into(),
    }
}

#[test]
fn clippy_uses_primary_spans_and_drops_summaries_and_duplicates() {
    let warn = r#"{"reason":"compiler-message","package_id":"demo 0.1.0","message":{"$message_type":"diagnostic","message":"unneeded `return` statement","code":{"code":"clippy::needless_return","explanation":null},"level":"warning","spans":[{"file_name":"src/lib.rs","line_start":7,"line_end":7,"column_start":5,"column_end":13,"is_primary":false,"label":null},{"file_name":"src/lib.rs","line_start":9,"line_end":9,"column_start":9,"column_end":20,"is_primary":true,"label":null}],"children":[],"rendered":"warning: ..."}}"#;
    let err = r#"{"reason":"compiler-message","message":{"message":"mismatched types","code":{"code":"E0308"},"level":"error","spans":[{"file_name":"src/main.rs","line_start":2,"column_start":18,"is_primary":true}]}}"#;
    let unused = r#"{"reason":"compiler-message","message":{"message":"unused variable: `x`","code":{"code":"unused_variables"},"level":"warning","spans":[{"file_name":"src/main.rs","line_start":4,"column_start":9,"is_primary":true}]}}"#;
    let summary = r#"{"reason":"compiler-message","message":{"message":"1 warning emitted","code":null,"level":"warning","spans":[]}}"#;
    let aborting = r#"{"reason":"compiler-message","message":{"message":"aborting due to 1 previous error","code":null,"level":"error","spans":[]}}"#;
    let help = r#"{"reason":"compiler-message","message":{"message":"consider this","code":null,"level":"help","spans":[{"file_name":"src/a.rs","line_start":1,"column_start":1,"is_primary":true}]}}"#;
    let other = r#"{"reason":"compiler-artifact","package_id":"demo"}"#;
    let finished = r#"{"reason":"build-finished","success":false}"#;
    let out = [
        other, warn, warn, err, unused, summary, aborting, help, "not json", finished,
    ]
    .join("\n");
    assert_eq!(
        parsers::clippy(&out).unwrap(),
        [
            d(
                "src/lib.rs",
                9,
                9,
                Severity::Warning,
                "clippy::needless_return",
                "unneeded `return` statement"
            ),
            d(
                "src/main.rs",
                2,
                18,
                Severity::Error,
                "E0308",
                "mismatched types"
            ),
            d(
                "src/main.rs",
                4,
                9,
                Severity::Warning,
                "unused_variables",
                "unused variable: `x`"
            ),
            d("src/a.rs", 1, 1, Severity::Info, "", "consider this"),
        ]
    );
    assert!(parsers::clippy("").unwrap().is_empty());
}

#[test]
fn ruff_output_is_parsed() {
    let out = r#"[
      {"cell":null,"code":"F401","end_location":{"column":10,"row":1},"filename":"/ws/app/main.py","fix":null,"location":{"column":8,"row":1},"message":"`os` imported but unused","noqa_row":1,"url":"https://docs.astral.sh/ruff/rules/unused-import"},
      {"cell":null,"code":null,"end_location":{"column":1,"row":4},"filename":"/ws/app/bad.py","fix":null,"location":{"column":5,"row":3},"message":"SyntaxError: Expected an expression","noqa_row":null,"url":null}
    ]"#;
    assert_eq!(
        parsers::ruff(out).unwrap(),
        [
            d(
                "/ws/app/main.py",
                1,
                8,
                Severity::Warning,
                "F401",
                "`os` imported but unused"
            ),
            d(
                "/ws/app/bad.py",
                3,
                5,
                Severity::Error,
                "",
                "SyntaxError: Expected an expression"
            ),
        ]
    );
    assert!(parsers::ruff("[]").unwrap().is_empty());
    assert!(parsers::ruff("{}").is_err());
    assert!(parsers::ruff("oops").is_err());
}

#[test]
fn eslint_output_is_parsed() {
    let out = r#"[
      {"filePath":"/ws/web/a.js","messages":[
        {"ruleId":"no-unused-vars","severity":1,"message":"'x' is defined but never used.","line":3,"column":7,"nodeType":"Identifier"},
        {"ruleId":"eqeqeq","severity":2,"message":"Expected '===' and instead saw '=='.","line":5,"column":10}
      ],"errorCount":1,"warningCount":1},
      {"filePath":"/ws/web/b.js","messages":[{"ruleId":null,"fatal":true,"severity":2,"message":"Parsing error: Unexpected token","line":1,"column":2}]},
      {"filePath":"/ws/web/c.js","messages":[]}
    ]"#;
    assert_eq!(
        parsers::eslint(out).unwrap(),
        [
            d(
                "/ws/web/a.js",
                3,
                7,
                Severity::Warning,
                "no-unused-vars",
                "'x' is defined but never used."
            ),
            d(
                "/ws/web/a.js",
                5,
                10,
                Severity::Error,
                "eqeqeq",
                "Expected '===' and instead saw '=='."
            ),
            d(
                "/ws/web/b.js",
                1,
                2,
                Severity::Error,
                "",
                "Parsing error: Unexpected token"
            ),
        ]
    );
}

#[test]
fn golangci_output_is_parsed_for_both_versions() {
    let v1 = r#"{"Issues":[{"FromLinter":"errcheck","Text":"Error return value of `f.Close` is not checked","Severity":"","SourceLines":["f.Close()"],"Pos":{"Filename":"cmd/main.go","Offset":120,"Line":14,"Column":9}}],"Report":{"Linters":[{"Name":"errcheck","Enabled":true}]}}"#;
    let want = [d(
        "cmd/main.go",
        14,
        9,
        Severity::Warning,
        "errcheck",
        "Error return value of `f.Close` is not checked",
    )];
    assert_eq!(parsers::golangci(v1).unwrap(), want);
    // version 2 may print other formats first, and gives severities
    let v2 = format!(
        "cmd/main.go:14:9: Error return value of `f.Close` is not checked (errcheck)\n{}\n",
        v1.replace(r#""Severity":"""#, r#""Severity":"warning""#)
    );
    assert_eq!(parsers::golangci(&v2).unwrap(), want);
    let sev = r#"{"Issues":[{"FromLinter":"govet","Text":"bad","Severity":"error","Pos":{"Filename":"a.go","Line":1,"Column":1}}]}"#;
    assert_eq!(parsers::golangci(sev).unwrap()[0].severity, Severity::Error);
    assert!(
        parsers::golangci(r#"{"Issues":null,"Report":{}}"#)
            .unwrap()
            .is_empty()
    );
    assert!(parsers::golangci("level=error msg=oops").is_err());
}

#[test]
fn shellcheck_output_is_parsed() {
    let out = r#"{"comments":[
      {"file":"scripts/run.sh","line":4,"endLine":4,"column":6,"endColumn":8,"level":"warning","code":2086,"message":"Double quote to prevent globbing and word splitting.","fix":null},
      {"file":"scripts/run.sh","line":9,"endLine":9,"column":1,"endColumn":3,"level":"style","code":2250,"message":"Prefer putting braces around variable references."},
      {"file":"scripts/bad.sh","line":2,"column":1,"level":"error","code":1072,"message":"Unexpected token."}
    ]}"#;
    assert_eq!(
        parsers::shellcheck(out).unwrap(),
        [
            d(
                "scripts/run.sh",
                4,
                6,
                Severity::Warning,
                "SC2086",
                "Double quote to prevent globbing and word splitting."
            ),
            d(
                "scripts/run.sh",
                9,
                1,
                Severity::Info,
                "SC2250",
                "Prefer putting braces around variable references."
            ),
            d(
                "scripts/bad.sh",
                2,
                1,
                Severity::Error,
                "SC1072",
                "Unexpected token."
            ),
        ]
    );
    assert!(
        parsers::shellcheck(r#"{"comments":[]}"#)
            .unwrap()
            .is_empty()
    );
    assert!(parsers::shellcheck("[]").is_err());
}

#[test]
fn rendering_is_one_line_and_sorting_puts_errors_first() {
    let mk = |sev, path: &str, line| Diagnostic {
        linter: "ruff",
        raw: d(path, line, 2, sev, "F401", "two\nlines  here"),
    };
    let mut all = vec![
        mk(Severity::Info, "a.py", 1),
        mk(Severity::Warning, "b.py", 1),
        mk(Severity::Error, "z.py", 9),
        mk(Severity::Warning, "a.py", 5),
        mk(Severity::Warning, "a.py", 2),
    ];
    sort(&mut all);
    let lines: Vec<String> = all.iter().map(Diagnostic::render).collect();
    assert_eq!(lines[0], "z.py:9:2 error [ruff/F401] two lines here");
    let order: Vec<(&str, u32)> = all
        .iter()
        .map(|x| (x.raw.path.as_str(), x.raw.line))
        .collect();
    assert_eq!(
        order,
        [
            ("z.py", 9),
            ("a.py", 2),
            ("a.py", 5),
            ("b.py", 1),
            ("a.py", 1)
        ]
    );
    let no_rule = Diagnostic {
        linter: "eslint",
        raw: d("x.js", 1, 1, Severity::Error, "", "m"),
    };
    assert_eq!(no_rule.render(), "x.js:1:1 error [eslint/-] m");
}

#[test]
fn printed_paths_become_workspace_relative() {
    let root = Path::new("/ws");
    for (dir, printed, want) in [
        ("/ws", "src/a.rs", Some("src/a.rs")),
        ("/ws/sub", "a.py", Some("sub/a.py")),
        ("/ws/sub", "../x/y.go", Some("x/y.go")),
        ("/ws", "/ws/web/a.js", Some("web/a.js")),
        ("/ws", "/home/u/.cargo/registry/dep/src/lib.rs", None),
        ("/ws/sub", "../../etc/passwd", None),
    ] {
        assert_eq!(
            workspace_path(root, Path::new(dir), printed).as_deref(),
            want,
            "{dir} {printed}"
        );
    }
}

fn project(files: &[&str]) -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    for f in files {
        let p = t.path().join(f);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, "{}").unwrap();
    }
    t
}

fn ids(plan: &Plan) -> Vec<&'static str> {
    plan.runs.iter().map(|r| r.linter.id).collect()
}

fn plan_in(
    t: &tempfile::TempDir,
    dir: &str,
    linters: &[&str],
    files: &[&str],
) -> Result<Plan, String> {
    let root = t.path().canonicalize().unwrap();
    let linters: Vec<String> = linters.iter().map(|s| s.to_string()).collect();
    let files: Vec<String> = files.iter().map(|s| s.to_string()).collect();
    plan(&Request {
        root: &root,
        dir: &root.join(dir),
        linters: &linters,
        files: &files,
    })
}

#[test]
fn linters_are_detected_from_marker_files() {
    for (files, want) in [
        (vec!["Cargo.toml"], vec!["clippy"]),
        (vec!["pyproject.toml"], vec!["ruff"]),
        (vec!["ruff.toml"], vec!["ruff"]),
        (vec![".ruff.toml"], vec!["ruff"]),
        (vec!["eslint.config.js"], vec!["eslint"]),
        (vec![".eslintrc.json"], vec!["eslint"]),
        (vec!["go.mod"], vec!["golangci-lint"]),
        (vec!["tools/run.sh"], vec!["shellcheck"]),
        (vec!["package.json"], vec![]),
        (vec!["README.md"], vec![]),
        (
            vec!["Cargo.toml", "go.mod", "x.sh"],
            vec!["clippy", "golangci-lint", "shellcheck"],
        ),
    ] {
        let t = project(&files);
        assert_eq!(ids(&plan_in(&t, ".", &[], &[]).unwrap()), want, "{files:?}");
    }
    // package.json counts only with an eslintConfig
    let t = project(&[]);
    fs::write(
        t.path().join("package.json"),
        r#"{"eslintConfig":{"root":true}}"#,
    )
    .unwrap();
    assert_eq!(ids(&plan_in(&t, ".", &[], &[]).unwrap()), ["eslint"]);
    // a subdirectory is detected on its own
    let t = project(&["Cargo.toml", "py/pyproject.toml"]);
    assert_eq!(ids(&plan_in(&t, "py", &[], &[]).unwrap()), ["ruff"]);
}

#[test]
fn commands_are_spelled_out_exactly() {
    let t = project(&["Cargo.toml", "pyproject.toml", "go.mod", "a.sh", "b/c.sh"]);
    let p = plan_in(&t, ".", &[], &[]).unwrap();
    let shown: Vec<String> = p.runs.iter().map(Run::display).collect();
    assert_eq!(
        shown,
        [
            "cargo clippy --message-format=json --workspace --all-targets",
            "ruff check --output-format=json --no-cache .",
            "golangci-lint run --output.json.path stdout ./...",
            "shellcheck -f json1 a.sh b/c.sh",
        ]
    );
    assert_eq!(
        p.runs[2].fallback_args.as_deref().unwrap(),
        ["run", "--out-format", "json", "./..."]
    );
}

#[test]
fn a_local_eslint_is_preferred() {
    let t = project(&["eslint.config.js"]);
    assert_eq!(
        plan_in(&t, ".", &[], &[]).unwrap().runs[0].display(),
        "eslint -f json --no-error-on-unmatched-pattern ."
    );
    let t = project(&["eslint.config.js", "node_modules/.bin/eslint"]);
    let p = plan_in(&t, ".", &[], &[]).unwrap();
    assert_eq!(
        p.runs[0].display(),
        "node_modules/.bin/eslint -f json --no-error-on-unmatched-pattern ."
    );
    assert!(Path::new(&p.runs[0].program).is_absolute());
}

#[test]
fn the_linters_and_files_inputs_narrow_the_plan() {
    let t = project(&[
        "Cargo.toml",
        "pyproject.toml",
        "app/a.py",
        "app/b.py",
        "src/lib.rs",
        "run.sh",
    ]);
    // restrict by name
    assert_eq!(ids(&plan_in(&t, ".", &["ruff"], &[]).unwrap()), ["ruff"]);
    // asked for but absent: skipped with a reason, not an error
    let p = plan_in(&t, ".", &["golangci-lint"], &[]).unwrap();
    assert!(p.runs.is_empty() && p.skipped[0].0 == "golangci-lint");
    assert!(
        plan_in(&t, ".", &["pylint"], &[])
            .unwrap_err()
            .contains("unknown linter `pylint`")
    );
    // files: file-scoped linters get them as arguments, project linters filter the report
    let p = plan_in(
        &t,
        ".",
        &[],
        &["app/a.py", "src/lib.rs", "README.md", "app/gone.py"],
    )
    .unwrap();
    assert_eq!(ids(&p), ["clippy", "ruff"]);
    assert_eq!(p.runs[0].only, ["src/lib.rs"]);
    assert_eq!(
        p.runs[1].display(),
        "ruff check --output-format=json --no-cache app/a.py"
    );
    // no file of a linter's kind: it is skipped
    let p = plan_in(&t, ".", &[], &["README.md"]).unwrap();
    assert!(p.runs.is_empty());
    assert_eq!(p.skipped.len(), 3);
    // files are workspace relative; below a subdirectory they are made relative to it
    let p = plan_in(&t, "app", &[], &["app/a.py"]).unwrap();
    assert!(p.runs.is_empty(), "no marker in app/: {p:?}");
    fs::write(t.path().join("app/ruff.toml"), "").unwrap();
    let p = plan_in(&t, "app", &[], &["app/a.py", "src/lib.rs"]).unwrap();
    assert_eq!(
        p.runs[0].display(),
        "ruff check --output-format=json --no-cache a.py"
    );
    // a file name that looks like an option cannot become one
    fs::write(t.path().join("app/-x.py"), "").unwrap();
    let p = plan_in(&t, "app", &[], &["app/-x.py"]).unwrap();
    assert!(
        p.runs[0].display().ends_with(" ./-x.py"),
        "{}",
        p.runs[0].display()
    );
}

#[test]
fn long_file_lists_are_summarized_in_the_prompt_line() {
    let names: Vec<String> = (0..12).map(|i| format!("s{i}.sh")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let t = project(&refs);
    let p = plan_in(&t, ".", &[], &[]).unwrap();
    let line = p.runs[0].display();
    assert!(
        line.starts_with("shellcheck -f json1 ") && line.ends_with("... (12 files)"),
        "{line}"
    );
    assert_eq!(p.runs[0].args.len(), 2 + 12);
}

#[test]
fn clippy_places_findings_from_macro_expansions_at_the_call_site() {
    // the lint fires in a macro_rules body (src/macros.rs), expanded in two steps: the inner
    // macro is invoked from the outer one, which the user invoked at src/lib.rs:12
    let nested = r#"{"reason":"compiler-message","message":{"message":"needless","code":{"code":"clippy::needless_return"},"level":"warning","spans":[{"file_name":"src/macros.rs","line_start":3,"column_start":5,"is_primary":true,"expansion":{"span":{"file_name":"src/macros.rs","line_start":8,"column_start":9,"is_primary":false,"expansion":{"span":{"file_name":"src/lib.rs","line_start":12,"column_start":1,"is_primary":false,"expansion":null},"macro_decl_name":"outer!"}},"macro_decl_name":"inner!"}}]}}"#;
    // a dependency's macro: the span is outside the workspace, the call site is not
    let external = r#"{"reason":"compiler-message","message":{"message":"x","code":null,"level":"warning","spans":[{"file_name":"/rustc/abc/library/core/src/macros.rs","line_start":1,"column_start":1,"is_primary":true,"expansion":{"span":{"file_name":"src/main.rs","line_start":4,"column_start":5,"is_primary":false,"expansion":null},"macro_decl_name":"assert!"}}]}}"#;
    assert_eq!(
        parsers::clippy(&[nested, external].join("\n")).unwrap(),
        [
            d(
                "src/lib.rs",
                12,
                1,
                Severity::Warning,
                "clippy::needless_return",
                "needless"
            ),
            d("src/main.rs", 4, 5, Severity::Warning, "", "x"),
        ]
    );
}

#[test]
fn cargo_paths_are_relative_to_the_cargo_workspace_root() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let write = |rel: &str, text: &str| {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    };
    write("Cargo.toml", "[workspace]\nmembers = [\"crates/a\"]\n");
    write("crates/a/Cargo.toml", "[package]\nname = \"a\"\n");
    write("lone/Cargo.toml", "[package]\nname = \"lone\"\n");
    write(
        "dotted/Cargo.toml",
        "[workspace.package]\nversion = \"1\"\n",
    );
    write(
        "pkg/Cargo.toml",
        "[package]\nname = \"p\"\n[dependencies]\nworkspace = \"1\"\n",
    );
    // a member: paths come relative to the root, and only that package is checked
    let p = plan_in(&t, "crates/a", &[], &[]).unwrap();
    assert_eq!(p.runs[0].paths_from, root);
    assert_eq!(p.runs[0].cwd, root.join("crates/a"));
    assert_eq!(
        p.runs[0].display(),
        "cargo clippy --message-format=json --all-targets"
    );
    // the workspace root itself lints the whole workspace
    let p = plan_in(&t, ".", &[], &[]).unwrap();
    assert_eq!(p.runs[0].paths_from, root);
    assert!(p.runs[0].display().contains("--workspace"));
    // a `[workspace.*]` table also makes a root; a package that merely names a key does not
    assert_eq!(
        cargo_workspace_root(&root.join("dotted")),
        root.join("dotted")
    );
    assert_eq!(cargo_workspace_root(&root.join("lone")), root);
    assert!(!declares_workspace("[package]\nworkspace = \"x\"\n"));
    assert!(declares_workspace("  [workspace]  \n"));
    // paths printed relative to the root resolve against it, not against the member
    assert_eq!(
        workspace_path(&root, &p.runs[0].paths_from, "crates/a/src/lib.rs").as_deref(),
        Some("crates/a/src/lib.rs")
    );
}
