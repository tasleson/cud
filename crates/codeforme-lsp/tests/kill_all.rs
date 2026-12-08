//! `kill_all_servers` takes down every server of the process, so it runs alone.

use codeforme_lsp::{Manager, ProcessLauncher, ServerEntry, Timeouts, merge_specs};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn killing_every_server_is_possible_without_destructors() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().canonicalize().unwrap();
    let a = ws.join("a.rs");
    std::fs::write(&a, "fn foo() {}\n").unwrap();
    let entry = ServerEntry {
        command: Some(env!("CARGO_BIN_EXE_fake-lsp-server").to_string()),
        extensions: Some(vec!["rs".into()]),
        ..ServerEntry::default()
    };
    let specs = merge_specs(&BTreeMap::from([("fake".to_string(), entry)])).unwrap();
    let manager = Manager::new(specs, ws, Timeouts::default(), Arc::new(ProcessLauncher));
    let cancel = CancellationToken::new();
    let server = manager.server_for(&a, &cancel).await.unwrap();
    let pid = server.pid().unwrap();
    codeforme_lsp::kill_all_servers();
    tokio::time::timeout(Duration::from_secs(5), server.client().closed())
        .await
        .expect("the connection should end with the process");
    assert!(!server.is_alive());
    // gone, or a zombie nobody reaped yet
    for _ in 0..100 {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        if stat.is_empty() || stat.contains(") Z ") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("process {pid} is still running");
}
