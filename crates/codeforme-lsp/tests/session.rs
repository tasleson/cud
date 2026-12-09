//! The client against the scripted server: in memory for most tests, as a real process
//! where pipes, process groups and kills matter.

use codeforme_lsp::fake::{MemLauncher, Options};
use codeforme_lsp::position::{Encoding, Target, resolve, to_character};
use codeforme_lsp::{
    LspError, Manager, Position, ProcessLauncher, ServerEntry, ServerSpec, SyncLimits, Timeouts,
    merge_specs, path_to_uri,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn fake_specs(settings: Option<serde_json::Value>) -> Vec<ServerSpec> {
    let entry = ServerEntry {
        command: Some("fake-server".into()),
        extensions: Some(vec!["rs".into(), "py".into()]),
        settings,
        ..ServerEntry::default()
    };
    merge_specs(&BTreeMap::from([("fake".to_string(), entry)])).unwrap()
}

fn quick() -> Timeouts {
    Timeouts {
        request: Duration::from_secs(5),
        init: Duration::from_secs(5),
        index_wait: Duration::from_secs(3),
        diagnostics_wait: Duration::from_secs(3),
        diagnostics_settle: Duration::from_millis(50),
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    ws: PathBuf,
    manager: Manager,
    launcher: Arc<MemLauncher>,
    cancel: CancellationToken,
}

fn fixture_with(
    options: Vec<Options>,
    timeouts: Timeouts,
    settings: Option<serde_json::Value>,
) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().canonicalize().unwrap();
    let launcher = MemLauncher::new(options);
    let manager = Manager::new(
        fake_specs(settings),
        ws.clone(),
        timeouts,
        Arc::new(launcher.clone()),
    );
    Fixture {
        _dir: dir,
        ws,
        manager,
        launcher,
        cancel: CancellationToken::new(),
    }
}

fn fixture(options: Options) -> Fixture {
    fixture_with(vec![options], quick(), None)
}

impl Fixture {
    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let p = self.ws.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, text).unwrap();
        p
    }

    fn log(&self) -> Vec<String> {
        self.launcher.log()
    }

    async fn wait_log(&self, needle: &str) -> Vec<String> {
        for _ in 0..200 {
            let log = self.log();
            if log.iter().any(|l| l.contains(needle)) {
                return log;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("`{needle}` never logged: {:?}", self.log());
    }

    /// Hover at `symbol` on 1-based `line`, as the tool would.
    async fn hover(
        &self,
        path: &Path,
        line: usize,
        symbol: &str,
    ) -> Result<Option<String>, LspError> {
        let cancel = self.cancel.clone();
        let symbol = symbol.to_string();
        self.manager
            .with_server(path, &self.cancel, |server| {
                let (cancel, symbol, path) = (cancel.clone(), symbol.clone(), path.to_path_buf());
                async move {
                    let synced = server.sync(&path).await?;
                    let target = Target {
                        symbol: Some(&symbol),
                        ..Target::default()
                    };
                    let (col, text) = resolve(&synced.text, line, target)
                        .map_err(|e| LspError::Protocol(e.to_string()))?;
                    let ch = to_character(text, col, server.encoding()).unwrap();
                    server
                        .hover(&synced.uri, Position::new(line as u32 - 1, ch), &cancel)
                        .await
                }
            })
            .await
    }
}

#[tokio::test]
async fn definition_references_and_hover_round_trip() {
    let f = fixture(Options::default());
    let a = f.write("a.rs", "fn foo() {}\nfn main() { foo(); foo(); }\n");
    let server = f.manager.server_for(&a, &f.cancel).await.unwrap();
    assert_eq!(f.launcher.launches(), 1);
    let synced = server.sync(&a).await.unwrap();
    let (col, line) = resolve(
        &synced.text,
        2,
        Target {
            symbol: Some("foo"),
            occurrence: Some(2),
            ..Target::default()
        },
    )
    .unwrap();
    assert_eq!((col, line), (20, "fn main() { foo(); foo(); }"));
    let pos = Position::new(1, to_character(line, col, server.encoding()).unwrap());
    let defs = server
        .definition(&synced.uri, pos, &f.cancel)
        .await
        .unwrap();
    assert_eq!(defs.len(), 1);
    assert_eq!(
        (defs[0].range.start.line, defs[0].range.start.character),
        (0, 3)
    );
    assert_eq!(defs[0].uri, path_to_uri(&a));
    let refs = server
        .references(&synced.uri, pos, true, &f.cancel)
        .await
        .unwrap();
    assert_eq!(refs.len(), 3, "the definition and two calls");
    assert_eq!(
        f.hover(&a, 2, "main").await.unwrap().unwrap(),
        "main at 1:3"
    );
    // the server is reused, not started again
    f.manager.server_for(&a, &f.cancel).await.unwrap();
    assert_eq!(f.launcher.launches(), 1);
}

#[tokio::test]
async fn positions_follow_the_negotiated_encoding() {
    // e-acute: 1 UTF-16 unit, 2 UTF-8 bytes; the rocket: 2 UTF-16 units, 4 bytes
    let text = "let \u{e9}\u{1f680}x = 1;\n";
    for (utf8, want) in [(false, "x at 0:7"), (true, "x at 0:10")] {
        let f = fixture(Options {
            utf8,
            ..Options::default()
        });
        let a = f.write("u.rs", text);
        assert_eq!(
            f.hover(&a, 1, "x").await.unwrap().unwrap(),
            want,
            "utf8 = {utf8}"
        );
        let server = f.manager.server_for(&a, &f.cancel).await.unwrap();
        assert_eq!(
            server.encoding(),
            if utf8 {
                Encoding::Utf8
            } else {
                Encoding::Utf16
            }
        );
    }
}

async fn get(f: &Fixture, a: &Path) -> Option<Vec<codeforme_lsp::Diagnostic>> {
    let server = f.manager.server_for(a, &f.cancel).await.unwrap();
    let synced = server.sync(a).await.unwrap();
    server.diagnostics(&synced, &f.cancel).await.unwrap()
}

#[tokio::test]
async fn diagnostics_are_pushed_and_follow_edits_made_on_disk() {
    for pull_diagnostics in [false, true] {
        let f = fixture(Options {
            pull_diagnostics,
            ..Options::default()
        });
        let a = f.write("d.rs", "ok\nline ERROR here\n");
        let items = get(&f, &a).await.expect("published");
        assert_eq!(items.len(), 1, "pull = {pull_diagnostics}");
        assert_eq!(items[0].range.start.line, 1);
        assert_eq!(items[0].message, "ERROR on this line");
        // fixed behind the server's back, as an edit tool would
        std::fs::write(&a, "fine now, and longer\n").unwrap();
        let items = get(&f, &a).await.expect("published again");
        assert!(items.is_empty(), "pull = {pull_diagnostics}: {items:?}");
        let log = f.log();
        assert!(
            log.iter()
                .any(|l| l.contains("didOpen") && l.contains("v1 \"rust\"")),
            "{log:?}"
        );
        assert!(
            log.iter()
                .any(|l| l.contains("didChange") && l.ends_with("v2")),
            "{log:?}"
        );
        assert!(log.iter().any(|l| l == "didSave"), "{log:?}");
        // unchanged: nothing is sent again
        let before = f.log().len();
        get(&f, &a).await;
        assert_eq!(f.log().len(), before);
    }
}

#[tokio::test]
async fn other_open_files_are_resynced_before_a_query() {
    let f = fixture(Options::default());
    let a = f.write("a.rs", "fn one() {}\n");
    let b = f.write("b.rs", "fn two() { one(); }\n");
    f.hover(&a, 1, "one").await.unwrap();
    f.hover(&b, 1, "two").await.unwrap();
    f.write("a.rs", "fn one() {}\nfn extra() {}\n");
    f.hover(&b, 1, "two").await.unwrap();
    let log = f.wait_log("didChange").await;
    assert!(
        log.iter()
            .any(|l| l.contains("a.rs") && l.contains("didChange")),
        "{log:?}"
    );
    // a deleted file is closed
    std::fs::remove_file(&a).unwrap();
    f.hover(&b, 1, "two").await.unwrap();
    f.wait_log("didClose").await;
    let server = f.manager.server_for(&b, &f.cancel).await.unwrap();
    assert_eq!(server.open_files(), std::slice::from_ref(&b));
    assert_eq!(f.manager.open_files(), [b]);
}

#[tokio::test]
async fn requests_from_the_server_are_answered_and_progress_is_tracked() {
    let f = fixture_with(
        vec![Options {
            startup_requests: true,
            progress_ms: 400,
            ..Options::default()
        }],
        quick(),
        Some(serde_json::json!({"fake": {"setting": "value"}})),
    );
    let a = f.write("a.rs", "fn a() {}\n");
    let server = f.manager.server_for(&a, &f.cancel).await.unwrap();
    let log = f.wait_log("response \"odd\"").await;
    let has = |needle: &str| log.iter().any(|l| l.contains(needle));
    // the configured section, and the whole settings for an item without one
    assert!(
        has("response \"cfg\" result=[\"value\",{\"fake\":{\"setting\":\"value\"}}]"),
        "{log:?}"
    );
    assert!(has("response \"prog\" result=null error=null"), "{log:?}");
    assert!(has("response \"reg\" result=null error=null"), "{log:?}");
    assert!(
        has("response \"odd\" result=null error={\"code\":-32601"),
        "an unknown request is refused: {log:?}"
    );
    assert!(log.iter().any(|l| l.starts_with("didChangeConfiguration")));
    // progress: busy while indexing, idle after
    let client = server.client();
    for _ in 0..100 {
        if !client.busy().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(client.busy(), ["Indexing"]);
    let opts = codeforme_lsp::CallOpts {
        timeout: Duration::from_secs(5),
        cancel: &f.cancel,
    };
    assert!(client.wait_idle(Duration::from_millis(50), opts).await);
    assert!(client.busy().is_empty());
    // and a wait that is too short gives up
    let f = fixture(Options {
        startup_requests: true,
        progress_ms: 3000,
        ..Options::default()
    });
    let a = f.write("a.rs", "fn a() {}\n");
    let server = f.manager.server_for(&a, &f.cancel).await.unwrap();
    f.wait_log("response \"odd\"").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let opts = codeforme_lsp::CallOpts {
        timeout: Duration::from_millis(200),
        cancel: &f.cancel,
    };
    assert!(
        !server
            .client()
            .wait_idle(Duration::from_millis(10), opts)
            .await
    );
}

#[tokio::test]
async fn a_crashed_server_is_restarted_once() {
    let crash = Options {
        crash_on: vec!["textDocument/hover".into()],
        ..Options::default()
    };
    // crashes on the first hover, then behaves
    let f = fixture_with(vec![crash.clone(), Options::default()], quick(), None);
    let a = f.write("a.rs", "fn a() {}\n");
    assert!(f.hover(&a, 1, "a").await.unwrap().is_some());
    assert_eq!(f.launcher.launches(), 2);
    // crashes every time: restarted once, then given up on
    let f = fixture_with(vec![crash], quick(), None);
    let a = f.write("a.rs", "fn a() {}\n");
    let err = f.hover(&a, 1, "a").await.unwrap_err();
    assert!(matches!(err, LspError::Crashed(_)), "{err}");
    assert_eq!(f.launcher.launches(), 2);
    let err = f.hover(&a, 1, "a").await.unwrap_err();
    assert!(matches!(err, LspError::CrashedAgain { .. }), "{err}");
    assert!(err.to_string().contains("will not be restarted"));
    assert_eq!(f.launcher.launches(), 2);
}

#[tokio::test]
async fn a_failed_start_is_remembered_instead_of_launched_and_waited_for_again() {
    let timeouts = Timeouts {
        init: Duration::from_millis(200),
        ..quick()
    };
    let hang = Options {
        hang_on: vec!["initialize".into()],
        ..Options::default()
    };
    let mut f = fixture_with(vec![hang], timeouts.clone(), None);
    let a = f.write("a.rs", "fn a() {}\n");
    let first = f.manager.server_for(&a, &f.cancel).await.err().unwrap();
    assert!(
        first.to_string().contains("no answer to `initialize`"),
        "{first}"
    );
    assert_eq!(f.launcher.launches(), 1);

    let started = std::time::Instant::now();
    let again = f.manager.server_for(&a, &f.cancel).await.err().unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "no second wait"
    );
    assert!(
        again.to_string().contains("no answer to `initialize`")
            && again.to_string().contains("not trying again"),
        "{again}"
    );
    assert_eq!(f.launcher.launches(), 1, "not launched again");

    // once the cooldown is over the start is tried again, and can succeed
    let launcher = MemLauncher::new(vec![
        Options {
            hang_on: vec!["initialize".into()],
            ..Options::default()
        },
        Options::default(),
    ]);
    f.manager = Manager::new(
        fake_specs(None),
        f.ws.clone(),
        timeouts,
        Arc::new(launcher.clone()),
    )
    .with_start_cooldown(Duration::ZERO);
    assert!(f.manager.server_for(&a, &f.cancel).await.is_err());
    assert!(f.manager.server_for(&a, &f.cancel).await.is_ok());
    assert_eq!(launcher.launches(), 2);
}

#[tokio::test]
async fn a_publication_for_an_older_version_is_not_taken_for_the_current_text() {
    for stale_first_ms in [0, 200] {
        let f = fixture(Options {
            versioned: true,
            stale_first_ms,
            ..Options::default()
        });
        let a = f.write("d.rs", "ok\nline ERROR here\n");
        let items = get(&f, &a).await.expect("published");
        assert_eq!(items.len(), 1, "stale for {stale_first_ms}ms");
        // after an edit the server first repeats the old version's (empty) answer
        f.write("d.rs", "ok\nline ERROR here\nand ERROR there\n");
        let items = get(&f, &a).await.expect("published");
        assert_eq!(
            items.len(),
            2,
            "after an edit, stale for {stale_first_ms}ms"
        );
    }
}

fn limited(f: &mut Fixture, limits: SyncLimits) {
    f.manager = Manager::new(
        fake_specs(None),
        f.ws.clone(),
        quick(),
        Arc::new(f.launcher.clone()),
    )
    .with_sync_limits(limits);
}

#[tokio::test]
async fn a_file_over_the_limit_is_refused_and_a_byte_order_mark_is_dropped() {
    let mut f = fixture(Options::default());
    limited(
        &mut f,
        SyncLimits {
            max_file_bytes: 100,
            ..SyncLimits::default()
        },
    );
    let big = f.write("big.rs", &"x".repeat(101));
    let server = f.manager.server_for(&big, &f.cancel).await.unwrap();
    let err = server.sync(&big).await.err().unwrap().to_string();
    assert!(err.contains("101 bytes, over the 100 byte limit"), "{err}");
    assert!(server.open_files().is_empty());
    let bom = f.write("bom.rs", "\u{feff}fn a() {}\n");
    let synced = server.sync(&bom).await.unwrap();
    assert_eq!(synced.text, "fn a() {}\n");
}

#[tokio::test]
async fn the_least_recently_used_files_are_closed_when_too_much_is_open() {
    let mut f = fixture(Options::default());
    limited(
        &mut f,
        SyncLimits {
            max_open_bytes: 25,
            ..SyncLimits::default()
        },
    );
    let [a, b, c] = ["a.rs", "b.rs", "c.rs"].map(|n| f.write(n, "0123456789\n"));
    let server = f.manager.server_for(&a, &f.cancel).await.unwrap();
    for p in [&a, &b] {
        server.sync(p).await.unwrap();
    }
    // a is used again, so that b is the least recent when c arrives
    server.sync(&a).await.unwrap();
    server.sync(&c).await.unwrap();
    assert_eq!(server.open_files(), vec![a.clone(), c.clone()]);
    f.wait_log(&format!("didClose {}", path_to_uri(&b).as_str()))
        .await;
}

#[tokio::test]
async fn an_open_file_that_stops_being_text_is_closed_not_kept_stale() {
    let f = fixture(Options::default());
    let a = f.write("a.rs", "fn a() {}\n");
    let b = f.write("b.rs", "fn b() {}\n");
    let server = f.manager.server_for(&a, &f.cancel).await.unwrap();
    server.sync(&a).await.unwrap();
    std::fs::write(&a, [0xff, 0xfe, 0x00, 0x80, 0x81]).unwrap();
    server.sync(&b).await.unwrap();
    assert_eq!(server.open_files(), vec![b]);
    f.wait_log(&format!("didClose {}", path_to_uri(&a).as_str()))
        .await;
}

#[tokio::test]
async fn syncing_an_open_file_that_became_unsendable_closes_it() {
    let mut f = fixture(Options::default());
    limited(
        &mut f,
        SyncLimits {
            max_file_bytes: 100,
            ..SyncLimits::default()
        },
    );
    let a = f.write("a.rs", "fn a() {}\n");
    let server = f.manager.server_for(&a, &f.cancel).await.unwrap();
    let cases: [(&str, Vec<u8>); 2] = [
        ("over the 100 byte limit", vec![b'x'; 101]),
        ("not valid UTF-8", vec![0xff, 0xfe, 0x00, 0x80, 0x81]),
    ];
    for (expect, content) in cases {
        std::fs::write(&a, "fn a() {}\n").unwrap();
        server.sync(&a).await.unwrap();
        assert_eq!(server.open_files(), vec![a.clone()]);
        std::fs::write(&a, content).unwrap();
        let err = server.sync(&a).await.err().unwrap().to_string();
        assert!(err.contains(expect), "{err}");
        assert!(server.open_files().is_empty(), "{expect}");
    }
    f.wait_log(&format!("didClose {}", path_to_uri(&a).as_str()))
        .await;
}

#[tokio::test]
async fn a_timeout_cancels_the_request_at_the_server() {
    let timeouts = Timeouts {
        request: Duration::from_millis(300),
        ..quick()
    };
    let f = fixture_with(
        vec![Options {
            hang_on: vec!["textDocument/hover".into()],
            ..Options::default()
        }],
        timeouts,
        None,
    );
    let a = f.write("a.rs", "fn a() {}\n");
    let started = std::time::Instant::now();
    let err = f.hover(&a, 1, "a").await.unwrap_err();
    assert!(matches!(err, LspError::Timeout { .. }), "{err}");
    assert!(started.elapsed() < Duration::from_secs(3));
    let log = f.wait_log("cancel").await;
    let hung = log
        .iter()
        .find(|l| l.starts_with("hanging on textDocument/hover"))
        .unwrap();
    let id = hung.rsplit(' ').next().unwrap();
    assert!(log.iter().any(|l| *l == format!("cancel {id}")), "{log:?}");
    // the server is still alive and usable
    assert!(
        f.manager
            .server_for(&a, &f.cancel)
            .await
            .unwrap()
            .is_alive()
    );
}

#[tokio::test]
async fn cancelling_the_agent_cancels_the_request_at_the_server() {
    let f = fixture(Options {
        hang_on: vec!["textDocument/hover".into()],
        ..Options::default()
    });
    let a = f.write("a.rs", "fn a() {}\n");
    let token = f.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        token.cancel();
    });
    let err = f.hover(&a, 1, "a").await.unwrap_err();
    assert!(matches!(err, LspError::Cancelled), "{err}");
    f.wait_log("cancel").await;
}

#[tokio::test]
async fn a_busy_server_is_asked_again() {
    let f = fixture(Options {
        content_modified: 2,
        ..Options::default()
    });
    let a = f.write("a.rs", "fn foo() {}\nfoo();\n");
    let server = f.manager.server_for(&a, &f.cancel).await.unwrap();
    let synced = server.sync(&a).await.unwrap();
    let defs = server
        .definition(&synced.uri, Position::new(1, 1), &f.cancel)
        .await
        .unwrap();
    assert_eq!(defs.len(), 1);
}

#[tokio::test]
async fn a_missing_capability_is_reported_by_name() {
    let f = fixture(Options {
        no_references: true,
        ..Options::default()
    });
    let a = f.write("a.rs", "fn foo() {}\n");
    let server = f.manager.server_for(&a, &f.cancel).await.unwrap();
    let synced = server.sync(&a).await.unwrap();
    let err = server
        .references(&synced.uri, Position::new(0, 4), true, &f.cancel)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "language server `fake` does not support find references"
    );
}

#[tokio::test]
async fn the_root_comes_from_the_markers() {
    let f = fixture(Options::default());
    let a = f.write("crates/x/src/a.rs", "fn a() {}\n");
    f.write("Cargo.toml", "[workspace]\nmembers = [\"crates/x\"]\n");
    f.write("crates/x/Cargo.toml", "[package]\nname = \"x\"\n");
    // the fake server has no root markers: the workspace root
    f.manager.server_for(&a, &f.cancel).await.unwrap();
    assert_eq!(f.launcher.roots().as_slice(), std::slice::from_ref(&f.ws));
    f.wait_log("initialize root=").await;
    let log = f.log().join("\n");
    assert!(log.contains(path_to_uri(&f.ws).as_str()), "{log}");
}

#[tokio::test]
async fn shutdown_ends_every_server() {
    let f = fixture(Options::default());
    let a = f.write("a.rs", "fn a() {}\n");
    let server = f.manager.server_for(&a, &f.cancel).await.unwrap();
    assert_eq!(f.manager.running_names(), ["fake"]);
    f.manager.shutdown(Duration::from_secs(2)).await;
    assert!(!server.is_alive());
    assert!(f.manager.running_names().is_empty());
    // the next use starts a new one
    f.manager.server_for(&a, &f.cancel).await.unwrap();
    assert_eq!(f.launcher.launches(), 2);
}

#[tokio::test]
async fn missing_and_unconfigured_servers_say_what_to_do() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().canonicalize().unwrap();
    let user = BTreeMap::from([
        (
            "rust-analyzer".to_string(),
            ServerEntry {
                command: Some("definitely-not-installed-ra".into()),
                ..ServerEntry::default()
            },
        ),
        (
            "gopls".to_string(),
            ServerEntry {
                enabled: Some(false),
                ..ServerEntry::default()
            },
        ),
    ]);
    let manager = Manager::new(
        merge_specs(&user).unwrap(),
        ws.clone(),
        quick(),
        Arc::new(ProcessLauncher),
    );
    let cancel = CancellationToken::new();
    let err = manager
        .server_for(&ws.join("a.rs"), &cancel)
        .await
        .err()
        .unwrap();
    assert!(matches!(err, LspError::Missing { .. }));
    let msg = err.to_string();
    for want in [
        "`rust-analyzer`",
        "`definitely-not-installed-ra` was not found on PATH",
        "rustup component add rust-analyzer",
        "[lsp.rust-analyzer]",
    ] {
        assert!(msg.contains(want), "{want}: {msg}");
    }
    let msg = manager
        .server_for(&ws.join("x.go"), &cancel)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(
        msg.contains("`gopls` is disabled") && msg.contains("enabled = false"),
        "{msg}"
    );
    let msg = manager
        .server_for(&ws.join("x.zig"), &cancel)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(
        msg.contains("`.zig` files") && msg.contains("[lsp.<name>]"),
        "{msg}"
    );
    let msg = manager
        .server_for(&ws.join("Makefile"), &cancel)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(msg.contains("`Makefile`"), "{msg}");
}

/// Real process: stdio pipes, a process group of its own, shutdown and kill.
mod process {
    use super::*;

    fn process_manager(options: &Options, ws: &Path) -> Manager {
        let entry = ServerEntry {
            command: Some(env!("CARGO_BIN_EXE_fake-lsp-server").to_string()),
            extensions: Some(vec!["rs".into()]),
            env: Some(BTreeMap::from([(
                "FAKE_LSP_OPTIONS".to_string(),
                serde_json::to_string(options).unwrap(),
            )])),
            ..ServerEntry::default()
        };
        let specs = merge_specs(&BTreeMap::from([("fake".to_string(), entry)])).unwrap();
        Manager::new(specs, ws.to_path_buf(), quick(), Arc::new(ProcessLauncher))
    }

    fn alive(pid: u32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc_kill(pid as i32, 0) == 0 }
    }

    unsafe extern "C" {
        #[link_name = "kill"]
        fn libc_kill(pid: i32, sig: i32) -> i32;
    }

    async fn gone(pid: u32) -> bool {
        for _ in 0..100 {
            // a zombie that nobody reaped yet still answers signal 0
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            if !alive(pid) || stat.contains(") Z ") {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        false
    }

    #[tokio::test]
    async fn queries_work_over_real_pipes_and_dropping_kills_the_process() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap();
        let a = ws.join("a.rs");
        std::fs::write(&a, "fn foo() {}\nfoo();\n").unwrap();
        let manager = process_manager(&Options::default(), &ws);
        let cancel = CancellationToken::new();
        let server = manager.server_for(&a, &cancel).await.unwrap();
        let pid = server.pid().expect("a process");
        let synced = server.sync(&a).await.unwrap();
        let defs = server
            .definition(&synced.uri, Position::new(1, 1), &cancel)
            .await
            .unwrap();
        assert_eq!(defs.len(), 1);
        assert!(alive(pid));
        drop(server);
        drop(manager);
        assert!(gone(pid).await, "the server outlived its manager");
    }

    #[tokio::test]
    async fn shutdown_is_polite_and_a_server_that_ignores_it_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().canonicalize().unwrap();
        let a = ws.join("a.rs");
        std::fs::write(&a, "fn foo() {}\n").unwrap();
        for ignore_shutdown in [false, true] {
            let manager = process_manager(
                &Options {
                    ignore_shutdown,
                    ..Options::default()
                },
                &ws,
            );
            let cancel = CancellationToken::new();
            let server = manager.server_for(&a, &cancel).await.unwrap();
            let pid = server.pid().unwrap();
            let started = std::time::Instant::now();
            manager.shutdown(Duration::from_millis(500)).await;
            assert!(gone(pid).await, "ignore_shutdown = {ignore_shutdown}");
            assert!(started.elapsed() < Duration::from_secs(3));
        }
    }
}
