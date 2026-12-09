use super::tools::Shower;
use super::*;
use crate::testutil::Fixture;
use crate::walk::Visibility;
use codeforme_core::CancellationToken;
use codeforme_lsp::Position;
use codeforme_lsp::fake::{MemLauncher, Options};
use codeforme_lsp::position::Encoding;
use serde_json::{Value, json};

struct Rig {
    f: Fixture,
    lsp: Lsp,
    env: Arc<ToolEnv>,
    launcher: Arc<MemLauncher>,
}

fn fake_config() -> LspConfig {
    LspConfig {
        servers: BTreeMap::from([(
            "fake".to_string(),
            ServerEntry {
                command: Some("fake-server".into()),
                extensions: Some(vec!["rs".into()]),
                ..ServerEntry::default()
            },
        )]),
        timeout_secs: Some(5),
        index_wait_secs: Some(2),
    }
}

fn rig(files: &[(&str, &str)], options: Options) -> Rig {
    rig_with(files, options, fake_config())
}

fn rig_with(files: &[(&str, &str)], options: Options, config: LspConfig) -> Rig {
    let env = ToolEnv::detached();
    let launcher = MemLauncher::new(vec![options]);
    let lsp = Lsp::with_launcher(env.clone(), config, Arc::new(launcher.clone()));
    Rig {
        f: Fixture::new(files),
        lsp,
        env,
        launcher,
    }
}

impl Rig {
    async fn def(&self, input: Value) -> Result<String, ToolError> {
        self.f
            .run(&LspDefinition::new(self.lsp.clone()), input)
            .await
    }

    async fn refs(&self, input: Value) -> Result<String, ToolError> {
        self.f
            .run(&LspReferences::new(self.lsp.clone()), input)
            .await
    }

    async fn hover(&self, input: Value) -> Result<String, ToolError> {
        self.f.run(&LspHover::new(self.lsp.clone()), input).await
    }

    async fn diag(&self, input: Value) -> Result<String, ToolError> {
        self.f
            .run(&LspDiagnostics::new(self.lsp.clone()), input)
            .await
    }
}

const MAIN: &str = "fn foo() {}\nfn main() { foo(); foo(); }\n";

#[tokio::test]
async fn definition_by_symbol_and_by_column() {
    let r = rig(&[("a.rs", MAIN)], Options::default());
    let by_symbol = r
        .def(json!({"path": "a.rs", "line": 2, "symbol": "foo"}))
        .await
        .unwrap();
    assert_eq!(by_symbol, "a.rs:1:4: fn foo() {}\n");
    let second = r
        .def(json!({"path": "a.rs", "line": 2, "symbol": "foo", "occurrence": 2}))
        .await
        .unwrap();
    assert_eq!(second, by_symbol);
    let by_column = r
        .def(json!({"path": "a.rs", "line": 2, "column": 14}))
        .await
        .unwrap();
    assert_eq!(by_column, by_symbol);
    // nothing there
    let none = r
        .def(json!({"path": "a.rs", "line": 2, "column": 11}))
        .await
        .unwrap();
    assert!(
        none.starts_with("no definition found for a.rs:2:11"),
        "{none}"
    );
    assert_eq!(r.launcher.launches(), 1, "one server for all of it");
}

#[tokio::test]
async fn references_are_counted_sorted_and_bounded() {
    let r = rig(&[("a.rs", MAIN)], Options::default());
    let out = r
        .refs(json!({"path": "a.rs", "line": 1, "symbol": "foo"}))
        .await
        .unwrap();
    assert_eq!(
        out,
        "3 references to `foo` at a.rs:1:4 in 1 file\n\
         a.rs:1:4: fn foo() {}\n\
         a.rs:2:13: fn main() { foo(); foo(); }\n\
         a.rs:2:20: fn main() { foo(); foo(); }\n"
    );
    let out = r
        .refs(json!({"path": "a.rs", "line": 1, "symbol": "foo", "max_results": 1}))
        .await
        .unwrap();
    assert!(
        out.contains("3 references")
            && out.contains("[2 more references not shown; raise max_results"),
        "{out}"
    );
    assert_eq!(
        out.matches("a.rs:").count(),
        2,
        "the count line and one reference: {out}"
    );
}

#[tokio::test]
async fn references_in_files_a_rule_hides_are_left_out_and_counted() {
    let mut r = rig(
        &[("a.rs", "fn foo() {}\n"), ("b.rs", "fn bar() { foo(); }\n")],
        Options::default(),
    );
    // the server learns of b.rs while it is allowed
    r.hover(json!({"path": "b.rs", "line": 1, "symbol": "bar"}))
        .await
        .unwrap();
    r.f.deny(&["b.rs"]);
    let out = r
        .refs(json!({"path": "a.rs", "line": 1, "symbol": "foo"}))
        .await
        .unwrap();
    assert!(
        out.contains("1 reference ") && out.contains("a.rs:1:4"),
        "{out}"
    );
    assert!(
        !out.contains("b.rs:") && out.contains("(1 path hidden by permission rules)"),
        "{out}"
    );
    let err = r
        .hover(json!({"path": "b.rs", "line": 1, "symbol": "bar"}))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::Denied(_)), "{err}");
}

#[tokio::test]
async fn hover_uses_the_servers_position_encoding_for_wide_characters() {
    // e-acute is 1 UTF-16 unit and the rocket 2: `x` is character 7 although it is column 7 too
    // only because column counts characters (e-acute and the rocket count once each)
    let r = rig(
        &[("u.rs", "let \u{e9}\u{1f680}x = 1;\n")],
        Options::default(),
    );
    let out = r
        .hover(json!({"path": "u.rs", "line": 1, "column": 7}))
        .await
        .unwrap();
    assert_eq!(out, "u.rs:1:7:\nx at 0:7\n");
    let out = r
        .hover(json!({"path": "u.rs", "line": 1, "symbol": "x"}))
        .await
        .unwrap();
    assert!(out.contains("x at 0:7"), "{out}");
    let r8 = rig(
        &[("u.rs", "let \u{e9}\u{1f680}x = 1;\n")],
        Options {
            utf8: true,
            ..Options::default()
        },
    );
    let out = r8
        .hover(json!({"path": "u.rs", "line": 1, "symbol": "x"}))
        .await
        .unwrap();
    assert!(out.contains("x at 0:10"), "{out}");
    let out = r
        .hover(json!({"path": "u.rs", "line": 1, "column": 4}))
        .await
        .unwrap();
    assert!(out.starts_with("no hover information"), "{out}");
}

#[tokio::test]
async fn bad_positions_are_explained() {
    let r = rig(&[("a.rs", MAIN), ("n.txt", "x\n")], Options::default());
    for (input, want) in [
        (
            json!({"path": "a.rs", "line": 9, "symbol": "foo"}),
            "line 9 is out of range: the file has 3 lines",
        ),
        (
            json!({"path": "a.rs", "line": 1, "symbol": "bar"}),
            "`bar` does not occur on line 1: fn foo() {}",
        ),
        (
            json!({"path": "a.rs", "line": 1, "column": 99}),
            "column 99 is out of range",
        ),
        (
            json!({"path": "a.rs", "line": 1}),
            "give either a column or a symbol",
        ),
    ] {
        let err = r.def(input).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)), "{err}");
        assert!(err.to_string().contains(want), "{err}");
    }
    let err = r
        .def(json!({"path": ".", "line": 1, "column": 1}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not a directory"), "{err}");
    let err = r
        .def(json!({"path": "../x.rs", "line": 1, "column": 1}))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ToolError::Denied(_) | ToolError::Failed(_)),
        "{err}"
    );
    let err = r
        .def(json!({"path": "a.rs", "line": 1, "column": 1, "bogus": 1}))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::InvalidInput(_)));
    let err = r
        .def(json!({"path": "n.txt", "line": 1, "column": 1}))
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("no language server is configured for `.txt` files"),
        "{err}"
    );
}

#[tokio::test]
async fn a_server_that_is_not_installed_says_how_to_get_it() {
    let env = ToolEnv::detached();
    let config = LspConfig {
        servers: BTreeMap::from([(
            "rust-analyzer".to_string(),
            ServerEntry {
                command: Some("definitely-not-installed-ra".into()),
                ..ServerEntry::default()
            },
        )]),
        ..LspConfig::default()
    };
    let lsp = Lsp::new(env, SandboxConfig::default(), config);
    let f = Fixture::new(&[("a.rs", MAIN)]);
    let err = f
        .run(
            &LspHover::new(lsp),
            json!({"path": "a.rs", "line": 1, "symbol": "foo"}),
        )
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("language server `rust-analyzer` is not installed")
            && msg.contains("rustup component add rust-analyzer")
            && msg.contains("[lsp.rust-analyzer]"),
        "{msg}"
    );
}

#[tokio::test]
async fn invalid_configuration_is_reported_when_the_tool_runs() {
    let config = LspConfig {
        servers: BTreeMap::from([("zls".to_string(), ServerEntry::default())]),
        ..LspConfig::default()
    };
    assert!(config.specs().unwrap_err().contains("zls"));
    let lsp = Lsp::new(ToolEnv::detached(), SandboxConfig::default(), config);
    let f = Fixture::new(&[("a.rs", MAIN)]);
    let err = f
        .run(
            &LspHover::new(lsp),
            json!({"path": "a.rs", "line": 1, "symbol": "foo"}),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("invalid language server configuration"),
        "{err}"
    );
}

#[tokio::test]
async fn diagnostics_of_a_file_follow_edits() {
    let r = rig(
        &[("a.rs", "ok\nthis ERROR\n"), ("clean.rs", "fine\n")],
        Options::default(),
    );
    let out = r.diag(json!({"path": "a.rs"})).await.unwrap();
    assert_eq!(
        out,
        "1 diagnostic (1 error, 0 warnings) in 1 file\na.rs:2:1 error [fake/E0001] ERROR on this line\n"
    );
    let out = r.diag(json!({"path": "clean.rs"})).await.unwrap();
    assert_eq!(out, "no diagnostics in 1 file\n");
    // fixed on disk by something other than the server
    std::fs::write(r.f.root().join("a.rs"), "all good now\n").unwrap();
    assert_eq!(
        r.diag(json!({"path": "a.rs", "errors_only": true}))
            .await
            .unwrap(),
        "no errors, diagnostics in 1 file\n"
    );
    let err = r.diag(json!({"path": "."})).await.unwrap_err();
    assert!(err.to_string().contains("must be a file"), "{err}");
}

#[tokio::test]
async fn diagnostics_without_a_path_cover_the_files_changed_this_session() {
    let r = rig(
        &[("a.rs", "ok\n"), ("b.rs", "ERROR\n"), ("c.txt", "ERROR\n")],
        Options::default(),
    );
    let out = r.diag(json!({})).await.unwrap();
    assert!(out.starts_with("no files to check"), "{out}");
    // what the edit tools write is remembered by the environment
    for name in ["b.rs", "c.txt"] {
        r.env
            .commit(&r.f.root().join(name), b"ERROR\n", name)
            .unwrap();
    }
    let out = r.diag(json!({})).await.unwrap();
    assert!(
        out.contains("b.rs:1:1 error") && !out.contains("c.txt"),
        "{out}"
    );
    // and the files open in a server are covered too
    r.hover(json!({"path": "a.rs", "line": 1, "symbol": "ok"}))
        .await
        .unwrap();
    let out = r.diag(json!({})).await.unwrap();
    assert!(
        out.contains("1 diagnostic") && out.contains("b.rs:1:1"),
        "{out}"
    );
}

#[tokio::test]
async fn a_server_that_publishes_nothing_in_time_is_not_taken_for_a_clean_file() {
    let config = LspConfig {
        timeout_secs: Some(1),
        ..fake_config()
    };
    let r = rig_with(
        &[("a.rs", "ok\n")],
        Options {
            silent: true,
            ..Options::default()
        },
        config,
    );
    let out = r.diag(json!({"path": "a.rs"})).await.unwrap();
    assert!(
        out.contains("a.rs: the server published no diagnostics in time"),
        "{out}"
    );
}

#[tokio::test]
async fn diagnostics_over_many_files_stop_at_one_deadline_and_name_the_rest() {
    let config = LspConfig {
        timeout_secs: Some(1),
        index_wait_secs: Some(1),
        ..fake_config()
    };
    let names = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"];
    let files: Vec<(&str, &str)> = names.iter().map(|n| (*n, "ok\n")).collect();
    // a server that never publishes keeps every file waiting its whole time
    let r = rig_with(
        &files,
        Options {
            silent: true,
            ..Options::default()
        },
        config,
    );
    for name in names {
        r.env.commit(&r.f.root().join(name), b"ok\n", name).unwrap();
    }
    let started = std::time::Instant::now();
    let out = r.diag(json!({})).await.unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert!(
        out.contains("time limit of 2s for the whole call reached; not checked: ")
            && out.contains("e.rs")
            && out.contains("a.rs: the server published no diagnostics in time"),
        "{out}"
    );
}

#[tokio::test]
async fn a_file_over_the_scan_limit_is_refused_with_the_limit_named() {
    let big = "x".repeat(usize::try_from(crate::walk::MAX_SCAN_FILE_BYTES).unwrap() + 1);
    let r = rig(&[("big.rs", &big)], Options::default());
    let err = r
        .hover(json!({"path": "big.rs", "line": 1, "column": 1}))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("over the 2097152 byte limit for files sent to a language server"),
        "{err}"
    );
}

#[test]
fn shown_locations_outside_the_workspace_carry_no_source() {
    let f = Fixture::new(&[("a.rs", MAIN)]);
    let ctx = f.ctx();
    let root = f.root().canonicalize().unwrap();
    let vis = Visibility::new(&root, &ctx);
    let mut s = Shower::new(&root, &vis, Encoding::Utf16);
    let std = s
        .show(Path::new("/rustlib/src/option.rs"), Position::new(9, 4))
        .unwrap();
    assert_eq!(
        std.render(),
        "/rustlib/src/option.rs:10:5 (outside the workspace)"
    );
    let inside = s.show(&root.join("a.rs"), Position::new(1, 3)).unwrap();
    assert_eq!(inside.render(), "a.rs:2:4: fn main() { foo(); foo(); }");
    // a position past the end of the line or file does not panic
    assert_eq!(
        s.show(&root.join("a.rs"), Position::new(99, 99))
            .unwrap()
            .render(),
        "a.rs:100:1"
    );
}

#[test]
fn server_paths_are_resolved_before_they_are_read_or_shown() {
    let mut f = Fixture::new(&[("a.rs", MAIN), ("secret/s.rs", "fn hidden() {}\n")]);
    f.deny(&["secret/**"]);
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("o.rs"), "pub fn leaked() {}\n").unwrap();
    std::os::unix::fs::symlink(outside.path().join("o.rs"), f.root().join("link.rs")).unwrap();
    std::os::unix::fs::symlink(f.root().join("secret"), f.root().join("alias")).unwrap();
    let ctx = f.ctx();
    let root = f.root().canonicalize().unwrap();
    let vis = Visibility::new(&root, &ctx);
    let mut s = Shower::new(&root, &vis, Encoding::Utf16);
    let at = Position::new(0, 4);
    let render = |s: &mut Shower<'_>, p: PathBuf| s.show(&p, at).map(|s| s.render());
    // a `..` that leaves the workspace and comes back is still the workspace's file
    assert_eq!(
        render(&mut s, root.join("secret/../a.rs")).as_deref(),
        Some("a.rs:1:5: fn foo() {}")
    );
    // a `..` that ends outside shows the place but not the source
    let escape = root
        .join("../")
        .join(outside.path().file_name().unwrap())
        .join("o.rs");
    let shown = render(&mut s, escape).unwrap();
    assert!(
        shown.ends_with("(outside the workspace)") && !shown.contains("leaked"),
        "{shown}"
    );
    // a link in the workspace to a file outside is outside, and is not read
    let shown = render(&mut s, root.join("link.rs")).unwrap();
    assert!(
        shown.ends_with("(outside the workspace)") && !shown.contains("leaked"),
        "{shown}"
    );
    // a denied directory is hidden however it is reached
    for hidden in ["secret/s.rs", "secret/../secret/s.rs", "alias/s.rs"] {
        assert_eq!(render(&mut s, root.join(hidden)), None, "{hidden}");
    }
    assert!(s.is_hidden(&root.join("alias/s.rs")));
}

#[tokio::test]
async fn hover_text_from_a_hidden_definition_is_withheld() {
    let mut r = rig(
        &[
            ("a.rs", "fn main() { hidden(); }\n"),
            ("secret/s.rs", "fn hidden() {}\n"),
        ],
        Options::default(),
    );
    // the server learns of the secret file while it is allowed
    r.hover(json!({"path": "secret/s.rs", "line": 1, "symbol": "hidden"}))
        .await
        .unwrap();
    let out = r
        .hover(json!({"path": "a.rs", "line": 1, "symbol": "hidden"}))
        .await
        .unwrap();
    assert!(out.contains("hidden at 0:"), "{out}");
    r.f.deny(&["secret/**"]);
    let out = r
        .hover(json!({"path": "a.rs", "line": 1, "symbol": "hidden"}))
        .await
        .unwrap();
    assert!(
        out.contains("withheld")
            && !out.contains("hidden at")
            && out.contains("hidden by permission rules)"),
        "{out}"
    );
}

#[tokio::test]
async fn the_unsandboxed_note_is_in_every_result_not_just_the_first() {
    let r = rig(&[("a.rs", MAIN)], Options::default());
    r.lsp
        .0
        .notes
        .lock()
        .unwrap()
        .push(unsandboxed_note("Landlock is not available"));
    let input = json!({"path": "a.rs", "line": 1, "symbol": "foo"});
    for _ in 0..2 {
        for out in [
            r.def(input.clone()).await.unwrap(),
            r.hover(input.clone()).await.unwrap(),
            r.refs(input.clone()).await.unwrap(),
            r.diag(json!({"path": "a.rs"})).await.unwrap(),
        ] {
            assert!(
                out.starts_with("[sandbox: Landlock is not available; the language server runs WITHOUT write restrictions]\n"),
                "{out}"
            );
        }
    }
}

#[test]
fn the_server_command_is_known_from_the_configuration() {
    let lsp = Lsp::new(ToolEnv::detached(), SandboxConfig::default(), fake_config());
    assert_eq!(
        lsp.server_command("src/a.rs").as_deref(),
        Some("fake-server")
    );
    assert_eq!(lsp.server_command("a.unknownext"), None);
    assert_eq!(lsp.server_command("Makefile"), None);
    let off = LspConfig {
        servers: BTreeMap::from([(
            "fake".to_string(),
            ServerEntry {
                command: Some("fake-server".into()),
                args: Some(vec!["--stdio".into()]),
                extensions: Some(vec!["zz".into()]),
                ..ServerEntry::default()
            },
        )]),
        ..LspConfig::default()
    };
    let lsp = Lsp::new(ToolEnv::detached(), SandboxConfig::default(), off);
    assert_eq!(
        lsp.server_command("x.zz").as_deref(),
        Some("fake-server --stdio")
    );
}

#[test]
fn the_tools_are_registered_with_object_schemas() {
    let lsp = Lsp::new(
        ToolEnv::detached(),
        SandboxConfig::default(),
        LspConfig::default(),
    );
    let mut registry = codeforme_core::ToolRegistry::new();
    lsp.register(&mut registry);
    let specs = registry.specs();
    assert_eq!(
        specs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        [
            "lsp_definition",
            "lsp_diagnostics",
            "lsp_hover",
            "lsp_references"
        ]
    );
    for s in specs {
        assert_eq!(s.input_schema["type"], "object", "{}", s.name);
        assert_eq!(s.input_schema["additionalProperties"], false, "{}", s.name);
        assert!(s.description.contains("permission"), "{}", s.name);
    }
}

mod launcher {
    use super::*;
    use tokio::io::AsyncReadExt;

    /// What `sh -c script` prints, started the way a language server is.
    async fn print(scrub: &[&str], env: &[(&str, &str)], script: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let launcher = SandboxLauncher {
            sandbox: SandboxConfig {
                scrub_env: scrub.iter().map(|s| s.to_string()).collect(),
                ..SandboxConfig::default()
            },
            workspace: workspace.clone(),
            notes: Arc::default(),
        };
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let args = ["-c".to_string(), script.to_string()];
        let mut t = launcher
            .launch(&LaunchRequest {
                server: "t",
                program: Path::new("/bin/sh"),
                args: &args,
                cwd: &workspace,
                env: &env,
                cancel: &CancellationToken::new(),
            })
            .unwrap();
        let mut out = String::new();
        t.reader.read_to_string(&mut out).await.unwrap();
        t.child.unwrap().wait().await.unwrap();
        out
    }

    #[tokio::test]
    async fn the_server_gets_a_pipe_a_scrubbed_environment_and_its_own_group() {
        // stdin is a pipe we can write to: the server reads what we send
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let launcher = SandboxLauncher {
            sandbox: SandboxConfig::default(),
            workspace: workspace.clone(),
            notes: Arc::default(),
        };
        let args = [
            "-c".to_string(),
            "read line; echo \"got $line\"".to_string(),
        ];
        let mut t = launcher
            .launch(&LaunchRequest {
                server: "t",
                program: Path::new("/bin/sh"),
                args: &args,
                cwd: &workspace,
                env: &[],
                cancel: &CancellationToken::new(),
            })
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut t.writer, b"hello\n")
            .await
            .unwrap();
        let mut out = String::new();
        t.reader.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "got hello\n");
        // it leads its own process group, so the whole group can be killed
        let pid = i32::try_from(t.child.as_ref().unwrap().id().unwrap()).unwrap();
        // SAFETY: a plain syscall with integer arguments.
        assert_eq!(unsafe { libc::getpgid(pid) }, pid);
        t.child.unwrap().wait().await.unwrap();

        // a name from the configuration is removed, as for `lint`; a server's own `env` wins
        assert_eq!(
            print(&["HOME"], &[], "printf %s \"${HOME-unset}\"").await,
            "unset"
        );
        assert_eq!(
            print(&["HOME"], &[("HOME", "/h")], "printf %s \"${HOME-unset}\"").await,
            "/h"
        );
        assert_ne!(
            print(&[], &[], "printf %s \"${HOME-unset}\"").await,
            "unset"
        );
    }

    #[tokio::test]
    async fn writes_outside_the_workspace_are_refused_by_the_sandbox() {
        if !crate::sandbox::supported() {
            eprintln!("Landlock is not available here; skipping");
            return;
        }
        let outside =
            tempfile::tempdir_in(std::env::var_os("HOME").map_or("/var/tmp".into(), PathBuf::from))
                .ok();
        let Some(outside) = outside else { return };
        let target = outside.path().join("x");
        let script = format!(
            "echo hi > '{}' 2>/dev/null && echo wrote || echo refused",
            target.display()
        );
        assert_eq!(print(&[], &[], &script).await.trim(), "refused");
        assert!(!target.exists());
    }
}

/// Real language servers, through the sandbox and every tool. Run with
/// `cargo test -p codeforme-tools -- --ignored lsp::tests::real`. Each one skips itself when
/// its server is not installed. The projects are tiny and live in a temp dir: a server
/// started on a real workspace would index all of it.
mod real {
    use super::*;

    fn installed(program: &str, flag: &str) -> bool {
        std::process::Command::new(program)
            .arg(flag)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn real_lsp() -> Lsp {
        let config = LspConfig {
            timeout_secs: Some(120),
            index_wait_secs: Some(120),
            ..LspConfig::default()
        };
        // Landlock: these tests have no namespace helper (the binary under test is not
        // codeforme); `tests/lsp_namespace.rs` runs clangd under the namespace.
        let sandbox = SandboxConfig {
            mode: crate::sandbox::SandboxMode::Landlock,
            ..SandboxConfig::default()
        };
        Lsp::new(ToolEnv::detached(), sandbox, config)
    }

    /// Asks for the definition, the references and the type of `add`, and for the
    /// diagnostics of a file with a mistake in it.
    async fn round_trip(files: &[(&str, &str)], file: &str, expect: &[&str], broken: &str) {
        let f = Fixture::new(files);
        let lsp = real_lsp();
        let def = f
            .run(
                &LspDefinition::new(lsp.clone()),
                json!({"path": file, "line": 2, "symbol": "add"}),
            )
            .await
            .unwrap();
        assert!(
            def.starts_with(&format!("{file}:1:")) && def.contains("add"),
            "{def}"
        );
        let refs = f
            .run(
                &LspReferences::new(lsp.clone()),
                json!({"path": file, "line": 1, "symbol": "add"}),
            )
            .await
            .unwrap();
        assert!(
            refs.contains("2 references") && refs.contains(&format!("{file}:2:")),
            "{refs}"
        );
        let hover = f
            .run(
                &LspHover::new(lsp.clone()),
                json!({"path": file, "line": 1, "symbol": "add"}),
            )
            .await
            .unwrap();
        for want in expect {
            assert!(hover.contains(want), "{want}: {hover}");
        }
        std::fs::write(f.root().join(file), broken).unwrap();
        let diag = f
            .run(&LspDiagnostics::new(lsp.clone()), json!({"path": file}))
            .await
            .unwrap();
        assert!(
            diag.contains("error") && diag.contains(&format!("{file}:")),
            "{diag}"
        );
        println!("{def}{refs}{hover}{diag}");
        lsp.shutdown().await;
    }

    #[tokio::test]
    #[ignore = "starts clangd"]
    async fn clangd() {
        if !installed("clangd", "--version") {
            eprintln!("clangd is not installed; skipping");
            return;
        }
        round_trip(
            &[
                ("compile_flags.txt", "-xc\n"),
                (
                    "main.c",
                    "int add(int a, int b) { return a + b; }\nint main(void) { return add(1, 2); }\n",
                ),
            ],
            "main.c",
            &["add"],
            "int add(int a, int b) { return a + b; }\nint main(void) { return add(1, missing); }\n",
        )
        .await;
    }

    #[tokio::test]
    #[ignore = "starts rust-analyzer"]
    async fn rust_analyzer() {
        if !installed("rust-analyzer", "--version") {
            eprintln!(
                "rust-analyzer is not installed (or is an uninstalled rustup shim); skipping"
            );
            return;
        }
        round_trip(
            &[
                ("Cargo.toml", "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
                (
                    "src/lib.rs",
                    "pub fn add(a: i32, b: i32) -> i32 { a + b }\npub fn twice(x: i32) -> i32 { add(x, x) }\n",
                ),
            ],
            "src/lib.rs",
            &["fn add"],
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\npub fn twice(x: i32) -> i32 { add(x, missing) }\n",
        )
        .await;
    }
}
