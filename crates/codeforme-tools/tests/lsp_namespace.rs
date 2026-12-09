//! Language servers under the namespace sandbox, end to end: the real helper, real
//! namespaces and the scripted language server of `codeforme-lsp`.
//!
//! This test has no harness because the executable must be able to act as three things: the
//! sandbox helper (it must start single-threaded, before anything else), the scripted
//! language server, and the owner of a server that is killed to see the server follow. The
//! test program starts itself for each. Where unprivileged namespaces are unavailable it
//! reports the tests that need them as `SKIP` and passes. A name filter that matches no test
//! fails either way, and flags that would change what is run (`--list`, `--exact`, ...) are an
//! error, not ignored.

use codeforme_core::CancellationToken;
use codeforme_lsp::fake::Options;
use codeforme_lsp::{LaunchRequest, Launcher, Manager, Position, ServerEntry, Timeouts, Transport};
use codeforme_lsp::{merge_specs, path_to_uri};
use codeforme_sandbox::launch::Helper;
use codeforme_tools::{LspSandboxLauncher, SandboxConfig, SandboxMode};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const FAKE_SERVER_ARG: &str = "__fake-lsp-server";
const OWNER_ARG: &str = "__owner";
const READY: &str = "ready";
/// Not a name any other process of the host has in its command line.
const ESCAPER_SECONDS: &str = "48151";
/// How long one test may take before it is failed (clangd's cold start is the slowest part).
const TEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Tests that run, and mean something, where namespaces are unavailable.
const NO_NAMESPACE_TESTS: [&str; 2] = ["landlock_fallback", "libtest_flags"];
/// Flags of the libtest command line that this runner accepts and has nothing to do for:
/// the tests print as they go, and run one after the other.
const HARMLESS_FLAGS: [&str; 4] = ["--nocapture", "--show-output", "-q", "--quiet"];
/// Harmless flags that take their value as the next argument (or after an `=`).
const HARMLESS_FLAGS_WITH_VALUE: [&str; 2] = ["--test-threads", "--color"];
/// The exit status for a command line that is not understood.
const USAGE_ERROR: i32 = 2;

fn main() {
    // the helper must be the very first thing in the process: no threads yet
    if let Some(source) = codeforme_sandbox::helper_source(std::env::args_os().skip(1)) {
        std::process::exit(codeforme_sandbox::helper_main(source));
    }
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    match first.as_deref().and_then(|a| a.to_str()) {
        Some(FAKE_SERVER_ARG) => runtime.block_on(fake_server()),
        Some(OWNER_ARG) => {
            let ws = PathBuf::from(args.next().expect("a workspace"));
            runtime.block_on(owner(&ws));
        }
        _ => {
            let args: Vec<String> = std::env::args().skip(1).collect();
            let filter = match name_filter(&args) {
                Ok(filter) => filter,
                Err(why) => {
                    eprintln!("error: {why}");
                    std::process::exit(USAGE_ERROR);
                }
            };
            let failed = runtime.block_on(run_all(filter));
            std::process::exit(i32::from(failed > 0));
        }
    }
}

/// The scripted language server, as `fake-lsp-server` of `codeforme-lsp` is.
async fn fake_server() {
    codeforme_lsp::fake::serve(
        Options::default(),
        tokio::io::stdin(),
        tokio::io::stdout(),
        |line| eprintln!("{line}"),
    )
    .await;
}

fn this_exe() -> PathBuf {
    std::env::current_exe().unwrap()
}

fn namespace_config(helper: &Helper, hide: Vec<PathBuf>) -> SandboxConfig {
    SandboxConfig {
        mode: SandboxMode::Namespace,
        helper: Some(helper.clone()),
        hide_paths: hide,
        ..SandboxConfig::default()
    }
}

/// A throwaway home with a secret directory and a workspace, below the target directory (not
/// `/tmp`, which the sandbox replaces).
struct World {
    _dir: tempfile::TempDir,
    home: PathBuf,
    ws: PathBuf,
}

impl World {
    fn new() -> World {
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("cfm-lspns-")
            .tempdir_in(base)
            .unwrap();
        let home = dir.path().canonicalize().unwrap();
        let ws = home.join("proj");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::write(ws.join(".git/config"), "[core]\n").unwrap();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".ssh/id_rsa"), "SECRET").unwrap();
        World {
            _dir: dir,
            home,
            ws,
        }
    }
}

fn request<'a>(
    program: &'a Path,
    args: &'a [String],
    cwd: &'a Path,
    env: &'a [(String, String)],
) -> LaunchRequest<'a> {
    // never fired here; leaked so the request can borrow it like the others
    let cancel: &'static CancellationToken = Box::leak(Box::new(CancellationToken::new()));
    LaunchRequest {
        server: "test",
        program,
        args,
        cwd,
        env,
        cancel,
    }
}

/// Start `sh -c script` as a language server and read what it prints until it ends.
async fn print(launcher: &LspSandboxLauncher, ws: &Path, script: &str) -> String {
    let args = ["-c".to_string(), script.to_string()];
    let mut t = launcher
        .launch(&request(Path::new("/bin/sh"), &args, ws, &[]))
        .unwrap();
    let mut out = String::new();
    t.reader.read_to_string(&mut out).await.unwrap();
    t.child.take().unwrap().wait().await.unwrap();
    out
}

fn host_has_process_with(marker: &str) -> bool {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| {
            let cmd = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
            let stat = std::fs::read_to_string(e.path().join("stat")).unwrap_or_default();
            let zombie = stat.rsplit(") ").next().is_some_and(|s| s.starts_with('Z'));
            !zombie && String::from_utf8_lossy(&cmd).contains(marker)
        })
}

async fn gone_within(marker: &str, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    while host_has_process_with(marker) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    !host_has_process_with(marker)
}

/// A script that leaves a process behind in its own session, as a server's child might.
fn escaper_script(then: &str) -> String {
    format!("setsid sleep {ESCAPER_SECONDS} & {then}")
}

fn escaper_marker() -> String {
    format!("sleep\0{ESCAPER_SECONDS}")
}

// ---- the tests ----

async fn a_server_sees_the_sandbox_a_command_would(helper: Helper) {
    let w = World::new();
    let outside = w.home.join("outside");
    let probe = format!(
        "echo \"ssh=$(ls -A {home}/.ssh | wc -l)\"; \
         echo x > {outside} 2>/dev/null && echo write=yes || echo write=no; \
         echo y > {ws}/new.txt && echo workspace=yes || echo workspace=no; \
         echo x >> {ws}/.git/config 2>/dev/null && echo git=yes || echo git=no; \
         echo \"net=$(ls /sys/class/net | tr '\\n' ' ')\"; \
         echo \"key=${{STRIPE_API_KEY-gone}} own=${{OTHER_API_KEY-gone}}\"",
        home = w.home.display(),
        ws = w.ws.display(),
        outside = outside.display()
    );
    let mut config = namespace_config(&helper, vec![w.home.join(".ssh")]);
    config.network = false;
    let launcher = LspSandboxLauncher::new(config.clone(), w.ws.clone());
    // the server's own `env` may carry a credential; the process's does not reach it
    let env = [("OTHER_API_KEY".to_string(), "given".to_string())];
    let args = ["-c".to_string(), probe.clone()];
    let mut t = launcher
        .launch(&request(Path::new("/bin/sh"), &args, &w.ws, &env))
        .unwrap();
    let mut out = String::new();
    t.reader.read_to_string(&mut out).await.unwrap();
    t.child.take().unwrap().wait().await.unwrap();
    assert_eq!(
        out,
        "ssh=0\nwrite=no\nworkspace=yes\ngit=no\nnet=lo \nkey=gone own=given\n"
    );
    assert!(!outside.exists());
    assert_eq!(
        std::fs::read_to_string(w.ws.join("new.txt")).unwrap(),
        "y\n"
    );
    assert_eq!(
        std::fs::read_to_string(w.ws.join(".git/config")).unwrap(),
        "[core]\n"
    );
    // `.git` is writable when the configuration says so, and the network is the host's
    config.tuning.git_writable = true;
    config.network = true;
    let launcher = LspSandboxLauncher::new(config, w.ws.clone());
    let out = print(&launcher, &w.ws, &probe).await;
    assert!(out.contains("git=yes\n"), "{out}");
    assert!(!out.contains("net=lo \n"), "{out}");
}

async fn a_server_keeps_its_stdin_and_stdout(helper: Helper) {
    let w = World::new();
    let launcher = LspSandboxLauncher::new(namespace_config(&helper, vec![]), w.ws.clone());
    let args = [
        "-c".to_string(),
        "while read -r line; do echo \"got $line\"; done".to_string(),
    ];
    let mut t: Transport = launcher
        .launch(&request(Path::new("/bin/sh"), &args, &w.ws, &[]))
        .unwrap();
    let mut lines = BufReader::new(t.reader).lines();
    for word in ["one", "two", "three"] {
        t.writer
            .write_all(format!("{word}\n").as_bytes())
            .await
            .unwrap();
        t.writer.flush().await.unwrap();
        assert_eq!(
            lines.next_line().await.unwrap().unwrap(),
            format!("got {word}")
        );
    }
    assert!(launcher.notes().is_empty(), "{:?}", launcher.notes());
}

async fn a_failed_set_up_is_an_error_that_says_why(helper: Helper) {
    let w = World::new();
    // the sandbox refuses a workspace with a symbolic link in its path
    let link = w.home.join("proj-link");
    std::os::unix::fs::symlink(&w.ws, &link).unwrap();
    let launcher = LspSandboxLauncher::new(namespace_config(&helper, vec![]), link.clone());
    let args = ["-c".to_string(), "echo ran".to_string()];
    let err = launcher
        .launch(&request(Path::new("/bin/sh"), &args, &link, &[]))
        .err()
        .expect("the set-up must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("cannot start the sandbox")
            && msg.contains("cannot use the workspace")
            && msg.contains("sandbox = \"landlock\""),
        "{msg}"
    );
}

async fn the_fake_language_server_answers_through_the_namespace(helper: Helper) {
    let w = World::new();
    let file = w.ws.join("a.rs");
    std::fs::write(&file, "fn foo() {}\nfoo();\n").unwrap();
    let launcher = LspSandboxLauncher::new(
        namespace_config(&helper, vec![w.home.join(".ssh")]),
        w.ws.clone(),
    );
    let entry = ServerEntry {
        command: Some(this_exe().to_string_lossy().into_owned()),
        args: Some(vec![FAKE_SERVER_ARG.into()]),
        extensions: Some(vec!["rs".into()]),
        ..ServerEntry::default()
    };
    let specs = merge_specs(&BTreeMap::from([("fake".to_string(), entry)])).unwrap();
    let manager = Manager::new(specs, w.ws.clone(), Timeouts::default(), Arc::new(launcher));
    let cancel = CancellationToken::new();
    let server = manager.server_for(&file, &cancel).await.unwrap();
    let synced = server.sync(&file).await.unwrap();
    let defs = server
        .definition(&synced.uri, Position::new(1, 1), &cancel)
        .await
        .unwrap();
    assert_eq!(defs.len(), 1, "{defs:?}");
    assert_eq!(synced.uri, path_to_uri(&file));
    manager.shutdown(Duration::from_secs(2)).await;
}

/// Start the program as the only server of a manager and return what the failure says.
async fn start_error(helper: Helper, w: &World, program: &Path) -> String {
    let file = w.ws.join("a.rs");
    std::fs::write(&file, "fn foo() {}\n").unwrap();
    let launcher = LspSandboxLauncher::new(namespace_config(&helper, vec![]), w.ws.clone());
    let entry = ServerEntry {
        command: Some(program.to_string_lossy().into_owned()),
        extensions: Some(vec!["rs".into()]),
        ..ServerEntry::default()
    };
    let specs = merge_specs(&BTreeMap::from([("broken".to_string(), entry)])).unwrap();
    let manager = Manager::new(specs, w.ws.clone(), Timeouts::default(), Arc::new(launcher));
    let err = manager
        .server_for(&file, &CancellationToken::new())
        .await
        .err()
        .expect("the server cannot start");
    err.to_string()
}

async fn a_server_that_cannot_be_executed_says_so_and_where_to_look(helper: Helper) {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new();
    // visible, but its interpreter is not there: the exec fails inside the sandbox
    let script = w.ws.join("server.sh");
    std::fs::write(&script, "#!/nonexistent/interpreter\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let msg = start_error(helper.clone(), &w, &script).await;
    assert!(
        msg.contains(&format!("cannot execute {}", script.display()))
            && msg.contains("must exist inside the sandbox"),
        "{msg}"
    );
    // present on the host, but under the /tmp the sandbox replaces
    let outside = tempfile::Builder::new()
        .prefix("cfm-lspns-")
        .tempdir_in("/tmp")
        .unwrap();
    let script = outside.path().join("server.sh");
    std::fs::write(&script, "#!/bin/sh\nexec cat\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let msg = start_error(helper, &w, &script).await;
    assert!(
        msg.contains(&format!("cannot execute {}", script.display()))
            && msg.contains("not under /tmp"),
        "{msg}"
    );
}

async fn a_cancelled_start_gives_up_instead_of_waiting_for_the_sandbox(helper: Helper) {
    let w = World::new();
    let file = w.ws.join("a.rs");
    std::fs::write(&file, "fn foo() {}\n").unwrap();
    let launcher = LspSandboxLauncher::new(namespace_config(&helper, vec![]), w.ws.clone());
    let entry = ServerEntry {
        command: Some(this_exe().to_string_lossy().into_owned()),
        args: Some(vec![FAKE_SERVER_ARG.into()]),
        extensions: Some(vec!["rs".into()]),
        ..ServerEntry::default()
    };
    let specs = merge_specs(&BTreeMap::from([("fake".to_string(), entry)])).unwrap();
    let manager = Manager::new(specs, w.ws.clone(), Timeouts::default(), Arc::new(launcher));
    let cancel = CancellationToken::new();
    cancel.cancel();
    let err = manager.server_for(&file, &cancel).await.err().unwrap();
    assert!(matches!(err, codeforme_lsp::LspError::Cancelled), "{err}");
}

/// A real server, through the namespace: clangd finds the definition of `add` in a tiny project.
async fn clangd_answers_through_the_namespace(helper: Helper) {
    if std::process::Command::new("clangd")
        .arg("--version")
        .output()
        .is_err()
    {
        println!("SKIP: clangd is not installed");
        return;
    }
    let w = World::new();
    std::fs::write(w.ws.join("compile_flags.txt"), "-xc\n").unwrap();
    let file = w.ws.join("main.c");
    std::fs::write(
        &file,
        "int add(int a, int b) { return a + b; }\nint main(void) { return add(1, 2); }\n",
    )
    .unwrap();
    let launcher = LspSandboxLauncher::new(
        namespace_config(&helper, vec![w.home.join(".ssh")]),
        w.ws.clone(),
    );
    let specs = merge_specs(&BTreeMap::new()).unwrap();
    let timeouts = Timeouts {
        request: Duration::from_secs(60),
        init: Duration::from_secs(60),
        ..Timeouts::default()
    };
    let manager = Manager::new(specs, w.ws.clone(), timeouts, Arc::new(launcher));
    let cancel = CancellationToken::new();
    let server = manager.server_for(&file, &cancel).await.unwrap();
    let synced = server.sync(&file).await.unwrap();
    let defs = server
        .definition(&synced.uri, Position::new(1, 24), &cancel)
        .await
        .unwrap();
    assert_eq!(defs.len(), 1, "{defs:?}");
    manager.shutdown(Duration::from_secs(2)).await;
}

async fn a_server_and_what_it_left_behind_die_when_it_is_dropped(helper: Helper) {
    let w = World::new();
    let launcher = LspSandboxLauncher::new(namespace_config(&helper, vec![]), w.ws.clone());
    let t = {
        let script = escaper_script("exec cat");
        let args = ["-c".to_string(), script];
        launcher
            .launch(&request(Path::new("/bin/sh"), &args, &w.ws, &[]))
            .unwrap()
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(host_has_process_with(&escaper_marker()), "it is running");
    // The guard alone ends it: through init's pidfd, with the server's pipes still open.
    let Transport {
        child,
        guard,
        reader,
        writer,
        ..
    } = t;
    drop(guard);
    assert!(
        gone_within(&escaper_marker(), Duration::from_secs(5)).await,
        "a process that left the server's session outlived it"
    );
    drop((child, reader, writer));
}

async fn a_server_dies_when_codeforme_dies(_: Helper) {
    let w = World::new();
    let mut owner = tokio::process::Command::new(this_exe())
        .arg(OWNER_ARG)
        .arg(&w.ws)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(owner.stdout.take().unwrap()).lines();
    let said = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .expect("the owner starts its server")
        .unwrap();
    assert_eq!(said.as_deref(), Some(READY));
    assert!(host_has_process_with(&escaper_marker()), "it is running");
    // no destructor runs, no handler: only the kernel can end the server
    owner.kill().await.unwrap();
    assert!(
        gone_within(&escaper_marker(), Duration::from_secs(5)).await,
        "the server outlived codeforme"
    );
}

/// The owner process of the test above: starts a server and waits to be killed.
async fn owner(ws: &Path) {
    let helper = Helper::current_exe().unwrap();
    let launcher = LspSandboxLauncher::new(namespace_config(&helper, vec![]), ws.to_path_buf());
    let args = ["-c".to_string(), escaper_script("exec cat")];
    // from a worker thread that lives as long as the process, as codeforme does
    let started = tokio::spawn(async move {
        let t = launcher
            .launch(&request(
                Path::new("/bin/sh"),
                &args,
                &PathBuf::from("/"),
                &[],
            ))
            .unwrap();
        // keep the pipes (and with them the server's stdin) open
        std::mem::forget(t);
    })
    .await;
    started.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    println!("{READY}");
    tokio::time::sleep(Duration::from_secs(60)).await;
}

async fn the_landlock_fallback_and_the_refusal_are_visible(_: Helper) {
    let w = World::new();
    // no helper: `auto` falls back to Landlock and says so; `namespace` refuses
    let launcher = LspSandboxLauncher::new(SandboxConfig::default(), w.ws.clone());
    let out = print(&launcher, &w.ws, "echo ok").await;
    assert_eq!(out, "ok\n");
    let notes = launcher.notes();
    if notes.is_empty() {
        eprintln!("Landlock is not available either; nothing to note");
    } else {
        assert!(
            notes
                .iter()
                .any(|n| n.contains("namespaces are unavailable")),
            "{notes:?}"
        );
    }
    let strict = SandboxConfig {
        mode: SandboxMode::Namespace,
        ..SandboxConfig::default()
    };
    let launcher = LspSandboxLauncher::new(strict, w.ws.clone());
    let args = ["-c".to_string(), "echo ran".to_string()];
    let err = launcher
        .launch(&request(Path::new("/bin/sh"), &args, &w.ws, &[]))
        .err()
        .expect("must refuse");
    assert!(
        err.to_string()
            .contains("namespace sandbox is not available"),
        "{err}"
    );
}

async fn libtest_flags_are_not_test_names(_: Helper) {
    let filter = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        name_filter(&args).map(|f| f.map(str::to_string))
    };
    assert_eq!(filter(&[]), Ok(None));
    assert_eq!(filter(&["--nocapture"]), Ok(None));
    assert_eq!(filter(&["--test-threads", "1", "--nocapture"]), Ok(None));
    assert_eq!(filter(&["--test-threads=1", "-q"]), Ok(None));
    assert_eq!(
        filter(&["--nocapture", "clangd"]),
        Ok(Some("clangd".to_string()))
    );
    // what would change the selection is refused, not ignored
    for bad in ["--list", "--exact", "--ignored", "--skip", "--bogus", "-Z"] {
        let err = filter(&[bad, "x"]).unwrap_err();
        assert!(err.contains(bad) && err.contains("unsupported"), "{err}");
    }
    assert!(filter(&["--test-threads"]).is_err());
    assert!(filter(&["a", "b"]).is_err());
}

// ---- the runner ----

type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type TestFn = fn(Helper) -> BoxFuture;

macro_rules! test_list {
    ($($name:ident),* $(,)?) => {
        vec![$((stringify!($name), (|h: Helper| Box::pin($name(h)) as BoxFuture) as TestFn)),*]
    };
}

/// The test name filter on the command line: the one argument that is neither a flag nor the
/// value of one. Only the harmless libtest flags are accepted; any other (`--list`,
/// `--exact`, `--ignored`, `--skip`, ...) would change what is run and this runner does not
/// implement it, so it is an error rather than something quietly ignored.
fn name_filter(args: &[String]) -> std::result::Result<Option<&str>, String> {
    let mut filter = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let flag = arg.split_once('=').map_or(arg.as_str(), |(f, _)| f);
        if HARMLESS_FLAGS_WITH_VALUE.contains(&flag) {
            if !arg.contains('=') && args.next().is_none() {
                return Err(format!("{arg} needs a value"));
            }
        } else if HARMLESS_FLAGS.contains(&arg.as_str()) {
            continue;
        } else if arg.starts_with('-') {
            return Err(format!(
                "unsupported argument `{arg}`: this runner takes one test name filter and only \
                 accepts {}, {}",
                HARMLESS_FLAGS.join(" "),
                HARMLESS_FLAGS_WITH_VALUE.join(" ")
            ));
        } else if filter.replace(arg.as_str()).is_some() {
            return Err(format!(
                "unsupported argument `{arg}`: only one test name filter is supported"
            ));
        }
    }
    Ok(filter)
}

async fn run_all(filter: Option<&str>) -> usize {
    let helper = Helper::current_exe().unwrap();
    let tests: Vec<(&str, TestFn)> = test_list![
        a_server_sees_the_sandbox_a_command_would,
        a_server_keeps_its_stdin_and_stdout,
        a_failed_set_up_is_an_error_that_says_why,
        the_fake_language_server_answers_through_the_namespace,
        a_server_that_cannot_be_executed_says_so_and_where_to_look,
        a_cancelled_start_gives_up_instead_of_waiting_for_the_sandbox,
        clangd_answers_through_the_namespace,
        a_server_and_what_it_left_behind_die_when_it_is_dropped,
        a_server_dies_when_codeforme_dies,
        the_landlock_fallback_and_the_refusal_are_visible,
        libtest_flags_are_not_test_names,
    ];
    let namespaces = match codeforme_sandbox::launch::probe(&helper) {
        Ok(()) => true,
        Err(why) => {
            println!("SKIP: the namespace sandbox is unavailable here: {why}");
            false
        }
    };
    let mut failed = 0;
    let mut ran = 0;
    let mut skipped = 0;
    for (name, test) in tests {
        if filter.is_some_and(|f| !name.contains(f)) {
            continue;
        }
        // these do not need the namespace backend (the fallback one is about its absence)
        if !namespaces && !NO_NAMESPACE_TESTS.iter().any(|t| name.contains(t)) {
            skipped += 1;
            println!("test {name} ... SKIP (needs the namespace sandbox)");
            continue;
        }
        ran += 1;
        let start = Instant::now();
        let mut handle = tokio::spawn(test(helper.clone()));
        let outcome = match tokio::time::timeout(TEST_TIMEOUT, &mut handle).await {
            Ok(joined) => joined,
            Err(_) => {
                handle.abort();
                failed += 1;
                println!("test {name} ... FAILED\ntimed out after {TEST_TIMEOUT:?}");
                continue;
            }
        };
        match outcome {
            Ok(()) => println!("test {name} ... ok ({:?})", start.elapsed()),
            Err(e) => {
                failed += 1;
                let why = match e.try_into_panic() {
                    Ok(p) => p
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_default(),
                    Err(e) => e.to_string(),
                };
                println!("test {name} ... FAILED\n{why}");
            }
        }
    }
    println!("\ntests run: {ran}, skipped: {skipped}, failed: {failed}");
    // a filter that names nothing is a mistake, with or without namespaces
    if ran + skipped == 0 {
        println!("FAILED: no test matches {filter:?}");
        failed += 1;
    }
    failed
}
