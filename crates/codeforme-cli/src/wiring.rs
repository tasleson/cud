//! Connects the tools, the permission engine and the checkpoint store for a run.

use crate::config::BUILTIN_EXPOSED_RUNTIME;
use anyhow::{Context, Result};
use async_trait::async_trait;
use codeforme_core::{CancellationToken, PathFilter, ToolContext, ToolGate, ToolRegistry};
use codeforme_perm::{
    Answer, AutoMode, Containment, Mode, PermissionGate, PermissionsConfig, Policy, Prompter,
    Request, ReviewLock, SandboxBackend,
};
use codeforme_sandbox::launch::Helper;
use codeforme_tools::{
    BackendKind, BackendReport, Checkpoints, ConversationWriter, Lsp, LspConfig, NoticeSink,
    SandboxConfig, SandboxMode, SandboxTuning, SessionLock, SessionMeta, ToolEnv, Web, WebSettings,
    backend_report, registry_with_lsp,
};
use serde_json::Value;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Everything the agent needs from this module.
pub struct Wiring {
    pub registry: ToolRegistry,
    /// The language servers of the session; end them with [`Lsp::shutdown`].
    pub lsp: Lsp,
    pub gate: Arc<dyn ToolGate>,
    /// Turns the review restrictions (no edits, no shell) on for a turn.
    pub review_lock: ReviewLock,
    pub conversation: Arc<ConversationWriter>,
    /// Keeps other processes off the session for as long as it is held.
    pub lock: SessionLock,
    /// Which shell sandbox backend is active, and what the user should be told about it.
    pub sandbox: BackendReport,
}

pub struct WiringOptions<'a> {
    pub workspace_root: &'a Path,
    pub sessions_dir: PathBuf,
    /// Stored as the session's metadata; its `workspace_root` is replaced by the
    /// canonical form of `workspace_root`.
    pub meta: SessionMeta,
    /// Reopen the existing session `meta.id` instead of creating it.
    pub resume: bool,
    /// The session's lock if the caller already took it (it must, to load a conversation
    /// safely); otherwise it is taken here.
    pub lock: Option<SessionLock>,
    pub mode: Mode,
    pub permissions: PermissionsConfig,
    /// Auto mode: the classifier for the calls that would ask.
    pub auto: Option<AutoMode>,
    pub sandbox: SandboxMode,
    pub sandbox_write_paths: Vec<PathBuf>,
    /// False gives shell commands an empty network namespace (namespace backend only).
    pub sandbox_network: bool,
    /// The paths the namespace backend hides from shell commands.
    pub sandbox_hide_paths: Vec<PathBuf>,
    pub sandbox_tuning: SandboxTuning,
    /// Secret environment variables `lint` keeps from the linters it starts.
    pub scrub_env: Vec<String>,
    pub lsp: LspConfig,
    pub web: WebSettings,
    pub prompter: Arc<dyn Prompter>,
    /// Where warnings for the user go (stderr when `None`).
    pub notices: Option<NoticeSink>,
    /// The agent process itself runs in the namespace sandbox (see `agent_sandbox`).
    pub agent_confined: bool,
    /// Told, for `run --verbose`, about each call the sandbox let through without a
    /// question. Nothing is said without it.
    pub fast_path_notices: Option<NoticeSink>,
}

/// Hold every later command to the namespace backend found at start-up, when the permission
/// engine may allow calls because of it (the agent is confined and `trust_containment` is
/// on). `prepare` runs again for each command, and with `sandbox = "auto"` a namespace probe
/// that failed by then would quietly give a Landlock run; that run is refused instead.
fn pin_backend(
    mut config: SandboxConfig,
    kind: BackendKind,
    permissions: &PermissionsConfig,
    agent_confined: bool,
) -> SandboxConfig {
    config.namespace_pinned =
        kind == BackendKind::Namespace && agent_confined && permissions.trust_containment;
    config
}

/// The containment the permission engine may rely on, from the backend that was really
/// chosen and the settings that shape it: the same values the shell tools are built with.
fn containment(
    report: &BackendReport,
    config: &SandboxConfig,
    agent_confined: bool,
) -> Containment {
    Containment {
        backend: match report.kind {
            BackendKind::Namespace => SandboxBackend::Namespace,
            BackendKind::Landlock => SandboxBackend::Landlock,
            BackendKind::Off | BackendKind::Unavailable | BackendKind::Refused => {
                SandboxBackend::Unrestricted
            }
        },
        agent_confined,
        shell_network: config.network,
        extra_write_paths: !config.extra_write_paths.is_empty(),
        git_writable: config.tuning.git_writable,
        exposed_paths: config
            .tuning
            .expose_paths
            .iter()
            .any(|p| !BUILTIN_EXPOSED_RUNTIME.iter().any(|b| Path::new(b) == p)),
    }
}

/// Permission checks plus the turn signal for checkpoints.
struct CliGate {
    permissions: PermissionGate,
    checkpoints: Arc<Checkpoints>,
}

#[async_trait]
impl ToolGate for CliGate {
    async fn authorize(&self, tool: &str, input: &Value, ctx: &ToolContext) -> Result<(), String> {
        self.permissions.authorize(tool, input, ctx).await
    }

    fn path_filter(&self, tool: &str) -> Arc<dyn PathFilter> {
        self.permissions.path_filter(tool)
    }

    fn begin_turn(&self) {
        self.checkpoints.begin_turn();
    }

    fn begin_run(&self) {
        self.permissions.begin_run();
    }

    fn note_tainted(&self, tool: &str) {
        self.permissions.note_tainted(tool);
    }

    fn observe_transcript(&self, messages: &[codeforme_core::Message]) {
        self.permissions.observe_transcript(messages);
    }

    fn take_reports(&self) -> Vec<codeforme_core::GateReport> {
        self.permissions.take_reports()
    }

    fn note_budget(&self, exhausted: bool) {
        self.permissions.note_budget(exhausted);
    }

    fn halt_reason(&self) -> Option<String> {
        self.permissions.halt_reason()
    }
}

pub fn wire(opts: WiringOptions<'_>) -> Result<Wiring> {
    let root = opts
        .workspace_root
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", opts.workspace_root.display()))?;
    let workspace_root = root.clone();
    let meta = SessionMeta {
        workspace_root: root,
        ..opts.meta
    };
    // A resumed session is locked before its metadata is rewritten.
    let mut lock = opts.lock;
    if opts.resume && lock.is_none() {
        lock = Some(SessionLock::acquire(
            &opts.sessions_dir.join(&meta.id),
            &meta.id,
        )?);
    }
    let checkpoints = if opts.resume {
        Checkpoints::resume(&opts.sessions_dir, &meta)
    } else {
        Checkpoints::create(&opts.sessions_dir, &meta)
    };
    let checkpoints = Arc::new(checkpoints.context("cannot set up the undo checkpoint store")?);
    let lock = match lock {
        Some(l) => l,
        None => SessionLock::acquire(checkpoints.session_dir(), &meta.id)?,
    };
    let conversation = Arc::new(
        ConversationWriter::open(checkpoints.session_dir())
            .context("cannot set up the conversation file")?,
    );
    let env = ToolEnv::with_notices(checkpoints.clone(), opts.notices);
    let sandbox = SandboxConfig {
        mode: opts.sandbox,
        extra_write_paths: opts.sandbox_write_paths,
        scrub_env: opts.scrub_env,
        // The namespace helper is this very executable, started with a hidden argument.
        helper: Helper::current_exe().ok(),
        network: opts.sandbox_network,
        hide_paths: opts.sandbox_hide_paths,
        tuning: opts.sandbox_tuning,
        namespace_pinned: false,
    };
    let sandbox_report = backend_report(&sandbox, &workspace_root);
    let sandbox = pin_backend(
        sandbox,
        sandbox_report.kind,
        &opts.permissions,
        opts.agent_confined,
    );
    tracing::info!("shell sandbox: {}", sandbox_report.summary);
    let lsp = Lsp::new(env.clone(), sandbox.clone(), opts.lsp);
    let web = Web::new(opts.web).map_err(anyhow::Error::msg)?;
    let policy = Policy::new(opts.permissions, opts.mode)?.with_containment(containment(
        &sandbox_report,
        &sandbox,
        opts.agent_confined,
    ));
    let mut permissions = PermissionGate::new(policy, opts.prompter).with_lsp_command(Arc::new({
        let lsp = lsp.clone();
        move |path: &str| lsp.server_command(path)
    }));
    if let Some(auto) = opts.auto {
        permissions = permissions.with_auto(auto);
    }
    if let Some(sink) = opts.fast_path_notices {
        permissions = permissions.with_fast_path_notice(Arc::new(move |req, why| {
            sink(&format!(
                "allowed without asking: {} ({})",
                req.summary,
                why.reason()
            ));
        }));
    }
    let registry = registry_with_lsp(env, sandbox, &lsp, &web);
    let review_lock = permissions.review_lock();
    let gate = Arc::new(CliGate {
        permissions,
        checkpoints,
    });
    Ok(Wiring {
        registry,
        lsp,
        gate,
        review_lock,
        conversation,
        lock,
        sandbox: sandbox_report,
    })
}

/// Asks on the terminal (prompts go to stderr, answers come from stdin).
pub struct TtyPrompter;

impl TtyPrompter {
    /// Only when a human can actually answer.
    pub fn available() -> bool {
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
    }
}

pub fn parse_answer(line: &str) -> Answer {
    match line.trim().to_lowercase().as_str() {
        "y" | "yes" => Answer::Yes,
        "a" | "always" => Answer::Always,
        _ => Answer::No,
    }
}

/// The question shown for a call. `always` is what answering "always" would permit;
/// when it is `None` that option is not offered.
pub fn format_question(req: &Request, always: Option<&str>) -> String {
    let mut s = format!("\n? {}\n", req.summary);
    if let Some(p) = &req.preview {
        for l in p.lines() {
            s.push_str(&format!("    {l}\n"));
        }
    }
    if let Some(sandbox) = &req.sandbox {
        s.push_str(&format!("  sandbox: {sandbox}\n"));
    }
    match always {
        Some(scope) => s.push_str(&format!(
            "  [a]lways would allow, for this session: {scope}\n  Allow? [y]es / [n]o / [a]lways: "
        )),
        None => s.push_str("  Allow? [y]es / [n]o: "),
    }
    s
}

/// How often a pending prompt looks at the cancellation token.
const PROMPT_POLL_MS: libc::c_int = 100;

enum Reply {
    Line(String),
    Eof,
    Cancelled,
}

/// Read a line from `fd` without ever blocking past a cancellation: wait with `poll` in
/// short slices and check `cancel` between them. (A plain `read_line` on a blocking
/// thread cannot be interrupted, and would then swallow the next line typed.)
fn read_reply(fd: libc::c_int, cancel: &CancellationToken) -> Reply {
    let mut bytes = Vec::new();
    loop {
        if cancel.is_cancelled() {
            return Reply::Cancelled;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid pollfd and we pass a count of one.
        let ready = unsafe { libc::poll(&mut pfd, 1, PROMPT_POLL_MS) };
        if ready < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return Reply::Eof;
        }
        if ready <= 0 {
            continue;
        }
        let mut byte = 0u8;
        // SAFETY: reads at most one byte into a valid one-byte buffer.
        let n = unsafe { libc::read(fd, (&raw mut byte).cast(), 1) };
        match n {
            0 => return Reply::Eof,
            1 if byte == b'\n' => break,
            1 => bytes.push(byte),
            _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            _ => return Reply::Eof,
        }
    }
    Reply::Line(String::from_utf8_lossy(&bytes).into_owned())
}

#[async_trait]
impl Prompter for TtyPrompter {
    async fn ask(
        &self,
        request: &Request,
        always: Option<&str>,
        cancel: &CancellationToken,
    ) -> Answer {
        let question = format_question(request, always);
        let token = cancel.clone();
        let reader = tokio::task::spawn_blocking(move || {
            let mut err = std::io::stderr().lock();
            let _ = err.write_all(question.as_bytes());
            let _ = err.flush();
            drop(err);
            read_reply(libc::STDIN_FILENO, &token)
        });
        // The reader notices the token within one poll slice and frees stdin.
        let reply = tokio::select! {
            r = reader => r.unwrap_or(Reply::Eof),
            () = cancel.cancelled() => Reply::Cancelled,
        };
        match reply {
            Reply::Line(l) => parse_answer(&l),
            Reply::Eof => Answer::No, // nobody answered
            Reply::Cancelled => {
                eprintln!();
                Answer::Cancelled
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codeforme_core::{Agent, AgentConfig, ContentBlock, FinishReason, Message};
    use codeforme_providers::MockProvider;
    use codeforme_tools::SessionStore;
    use codeforme_usage::{PricingTable, TokenUsage, UsageTracker};
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn answers_and_questions() {
        for (line, want) in [
            ("y\n", Answer::Yes),
            ("YES", Answer::Yes),
            ("a", Answer::Always),
            ("always\n", Answer::Always),
            ("n", Answer::No),
            ("", Answer::No),
            ("maybe", Answer::No),
        ] {
            assert_eq!(parse_answer(line), want, "{line:?}");
        }
        let req = codeforme_perm::describe(
            "edit",
            &json!({"path": "a.rs", "old_string": "x", "new_string": "y"}),
            Path::new("/ws"),
        );
        let q = format_question(&req, Some("`edit` on files directly in the workspace root"));
        assert!(
            q.contains("? edit a.rs")
                && q.contains("    - x\n    + y\n")
                && q.contains("[a]lways would allow, for this session: `edit` on files directly")
                && q.contains("[y]es / [n]o / [a]lways"),
            "{q}"
        );
        let mut sandboxed = req.clone();
        sandboxed.sandbox = Some("namespace; agent confined; shell network on".into());
        let q = format_question(&sandboxed, None);
        assert!(
            q.contains("    + y\n  sandbox: namespace; agent confined; shell network on\n"),
            "{q}"
        );
        let q = format_question(&req, None);
        assert!(!q.contains("sandbox:"), "{q}");
        assert!(!q.contains("lways") && q.ends_with("[y]es / [n]o: "), "{q}");
    }

    fn pipe() -> (libc::c_int, libc::c_int) {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors pipe(2) writes.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        (fds[0], fds[1])
    }

    fn write_fd(fd: libc::c_int, bytes: &[u8]) {
        // SAFETY: valid buffer and length.
        assert_eq!(
            unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) },
            bytes.len() as isize
        );
    }

    #[test]
    fn reply_is_read_line_by_line_and_eof_is_reported() {
        let (r, w) = pipe();
        write_fd(w, b"yes\nsecond\n");
        let token = CancellationToken::new();
        assert!(matches!(read_reply(r, &token), Reply::Line(l) if l == "yes"));
        assert!(matches!(read_reply(r, &token), Reply::Line(l) if l == "second"));
        // SAFETY: closing descriptors we created.
        unsafe { libc::close(w) };
        assert!(matches!(read_reply(r, &token), Reply::Eof));
        unsafe { libc::close(r) };
    }

    /// Ctrl-C while the question is open must end it quickly instead of waiting for Enter.
    #[tokio::test]
    async fn cancelling_a_pending_read_returns_promptly_and_leaves_input_alone() {
        let (r, w) = pipe();
        let token = CancellationToken::new();
        let t = token.clone();
        let reader = tokio::task::spawn_blocking(move || read_reply(r, &t));
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        token.cancel();
        let reply = tokio::time::timeout(std::time::Duration::from_secs(2), reader)
            .await
            .expect("the reader must stop after cancellation")
            .unwrap();
        assert!(matches!(reply, Reply::Cancelled));
        // text typed afterwards was not swallowed by the abandoned reader
        write_fd(w, b"later\n");
        assert!(matches!(
            read_reply(r, &CancellationToken::new()),
            Reply::Line(l) if l == "later"
        ));
        // SAFETY: closing descriptors we created.
        unsafe {
            libc::close(r);
            libc::close(w);
        }
    }

    /// Which tools bring text from outside into the conversation, and so are screened for
    /// prompt injection: all of them but the ones whose successful output the harness writes.
    #[tokio::test]
    async fn only_tools_with_output_of_the_harnesss_own_skip_the_injection_screen() {
        use codeforme_core::OutputTrust;
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let w = wire(WiringOptions {
            workspace_root: &ws,
            sessions_dir: dir.path().join("sessions"),
            meta: SessionMeta {
                id: "sess".into(),
                started_at: 1,
                ..SessionMeta::default()
            },
            resume: false,
            lock: None,
            mode: Mode::Normal,
            permissions: PermissionsConfig::default(),
            auto: None,
            sandbox: SandboxMode::Off,
            sandbox_write_paths: vec![],
            sandbox_network: true,
            sandbox_hide_paths: vec![],
            sandbox_tuning: SandboxTuning::default(),
            scrub_env: vec![],
            lsp: Default::default(),
            web: Default::default(),
            prompter: Arc::new(Switch(AtomicBool::new(false))),
            notices: None,
            agent_confined: false,
            fast_path_notices: None,
        })
        .unwrap();
        let trusted: Vec<String> = w
            .registry
            .specs()
            .into_iter()
            .map(|s| s.name)
            .filter(|n| w.registry.get(n).unwrap().output_trust() == OutputTrust::Trusted)
            .collect();
        assert_eq!(
            trusted,
            ["apply_patch", "code_metrics", "edit", "multi_edit", "write"]
        );
        // the ones that read files, run commands or fetch pages are screened
        for t in [
            "read_file",
            "grep",
            "bash",
            "git_log",
            "git_diff",
            "lint",
            "web_fetch",
            "lsp_hover",
            "list_dir",
            "find_todos",
            "audit_dependencies",
            "outline",
        ] {
            let tool = w.registry.get(t);
            if let Some(tool) = tool {
                assert_eq!(tool.output_trust(), OutputTrust::Untrusted, "{t}");
            }
        }
    }

    /// The language server tools are in the registry, under the gate's rules: they ask like
    /// `lint`, and a session's servers can be shut down through the wiring.
    #[tokio::test]
    async fn the_language_server_tools_are_wired_and_gated() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        std::fs::write(ws.join("a.rs"), "fn a() {}\n").unwrap();
        let w = wire(WiringOptions {
            workspace_root: &ws,
            sessions_dir: dir.path().join("sessions"),
            meta: SessionMeta {
                id: "sess".into(),
                started_at: 1,
                ..SessionMeta::default()
            },
            resume: false,
            lock: None,
            mode: Mode::Normal,
            permissions: PermissionsConfig::default(),
            auto: None,
            sandbox: SandboxMode::Off,
            sandbox_write_paths: vec![],
            sandbox_network: true,
            sandbox_hide_paths: vec![],
            sandbox_tuning: SandboxTuning::default(),
            scrub_env: vec![],
            lsp: Default::default(),
            web: Default::default(),
            prompter: Arc::new(Switch(AtomicBool::new(false))),
            notices: None,
            agent_confined: false,
            fast_path_notices: None,
        })
        .unwrap();
        let names: Vec<String> = w.registry.specs().into_iter().map(|s| s.name).collect();
        for t in [
            "lsp_definition",
            "lsp_references",
            "lsp_hover",
            "lsp_diagnostics",
        ] {
            assert!(names.iter().any(|n| n == t), "{t} missing from {names:?}");
            // nobody to ask: refused, never silently started
            let err = w
                .gate
                .authorize(
                    t,
                    &json!({"path": "a.rs", "line": 1, "column": 1}),
                    &ToolContext::new(&ws),
                )
                .await
                .unwrap_err();
            assert!(err.contains("needs the user's approval"), "{t}: {err}");
        }
        // nothing was started, and shutting down is harmless
        w.lsp.shutdown().await;
    }

    fn report(kind: BackendKind) -> BackendReport {
        BackendReport {
            kind,
            summary: String::new(),
            warning: None,
        }
    }

    /// The permission engine is told what the sandbox really is, from the backend that was
    /// chosen and from the same settings the shell tools are built with.
    #[test]
    fn containment_follows_the_real_backend_and_settings() {
        use BackendKind::*;
        let plain = SandboxConfig {
            network: false,
            ..SandboxConfig::default()
        };
        let extra = SandboxConfig {
            extra_write_paths: vec!["/home/u/.cargo".into()],
            ..plain.clone()
        };
        let git = SandboxConfig {
            tuning: SandboxTuning {
                git_writable: true,
                ..SandboxTuning::default()
            },
            ..plain.clone()
        };
        let shared = SandboxConfig {
            network: true,
            ..plain.clone()
        };
        let builtin = SandboxConfig {
            tuning: SandboxTuning {
                expose_paths: BUILTIN_EXPOSED_RUNTIME.iter().map(PathBuf::from).collect(),
                ..SandboxTuning::default()
            },
            ..plain.clone()
        };
        let socket = SandboxConfig {
            tuning: SandboxTuning {
                expose_paths: vec![
                    "/run/systemd/resolve".into(),
                    "/run/user/1000/podman/podman.sock".into(),
                ],
                ..SandboxTuning::default()
            },
            ..plain.clone()
        };
        // (backend, settings, agent confined, backend, shell contained)
        for (kind, config, confined, backend, contained) in [
            (Namespace, &plain, true, SandboxBackend::Namespace, true),
            (Namespace, &plain, false, SandboxBackend::Namespace, false),
            (Namespace, &shared, true, SandboxBackend::Namespace, false),
            (Namespace, &extra, true, SandboxBackend::Namespace, false),
            (Namespace, &git, true, SandboxBackend::Namespace, false),
            (Namespace, &builtin, true, SandboxBackend::Namespace, true),
            (Namespace, &socket, true, SandboxBackend::Namespace, false),
            (Landlock, &plain, true, SandboxBackend::Landlock, false),
            (Off, &plain, true, SandboxBackend::Unrestricted, false),
            (
                Unavailable,
                &plain,
                true,
                SandboxBackend::Unrestricted,
                false,
            ),
            (Refused, &plain, true, SandboxBackend::Unrestricted, false),
        ] {
            let c = containment(&report(kind), config, confined);
            assert_eq!(c.backend, backend, "{kind:?}");
            assert_eq!(c.shell_is_contained(), contained, "{kind:?} {c:?}");
        }
    }

    /// The namespace probe is cached per process but each command prepares its sandbox
    /// again, so a probe that fails later (here: a configuration with no helper) must not
    /// turn a call that was allowed because of the namespaces into an unsandboxed or
    /// Landlock-only run.
    #[test]
    fn a_namespace_that_stops_working_refuses_instead_of_falling_back() {
        // what the probe gave at start-up: no helper is the same as a failing probe, and
        // here "auto" falls back to Landlock
        let failing = SandboxConfig {
            mode: SandboxMode::Auto,
            helper: None,
            ..SandboxConfig::default()
        };
        let ws = Path::new("/tmp");
        if backend_report(&failing, ws).kind != BackendKind::Landlock {
            return; // no Landlock here: nothing to fall back to, nothing to show
        }
        let perms = PermissionsConfig::default();
        let pinned = pin_backend(failing.clone(), BackendKind::Namespace, &perms, true);
        let report = backend_report(&pinned, ws);
        assert_eq!(report.kind, BackendKind::Refused);
        let msg = report.warning.unwrap();
        assert!(
            msg.contains("stopped working") && msg.contains("refused instead of running"),
            "{msg}"
        );
        // pinned only where the namespaces are what allowed calls unasked
        let off = PermissionsConfig {
            trust_containment: false,
            ..PermissionsConfig::default()
        };
        for (kind, perms, confined) in [
            (BackendKind::Landlock, &perms, true),
            (BackendKind::Namespace, &perms, false),
            (BackendKind::Namespace, &off, true),
        ] {
            let c = pin_backend(failing.clone(), kind, perms, confined);
            assert!(!c.namespace_pinned, "{kind:?} {confined}");
            assert_eq!(backend_report(&c, ws).kind, BackendKind::Landlock);
        }
    }

    /// Without a namespace backend, a confined agent and no network still asks; the
    /// fast path is not reachable by settings alone.
    #[tokio::test]
    async fn no_namespace_backend_means_every_call_still_asks() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        for mode in [SandboxMode::Off, SandboxMode::Landlock] {
            let w = wire(WiringOptions {
                workspace_root: &ws,
                sessions_dir: dir.path().join("sessions"),
                meta: SessionMeta {
                    id: format!("sess-{mode:?}"),
                    started_at: 1,
                    ..SessionMeta::default()
                },
                resume: false,
                lock: None,
                mode: Mode::Normal,
                permissions: PermissionsConfig::default(),
                auto: None,
                sandbox: mode,
                sandbox_write_paths: vec![],
                sandbox_network: false,
                sandbox_hide_paths: vec![],
                sandbox_tuning: SandboxTuning::default(),
                scrub_env: vec![],
                lsp: Default::default(),
                web: Default::default(),
                prompter: Arc::new(codeforme_perm::UnavailablePrompter),
                notices: None,
                agent_confined: true,
                fast_path_notices: Some(Arc::new(|t: &str| panic!("unexpected fast path: {t}"))),
            })
            .unwrap();
            let ctx = ToolContext::new(&ws);
            for (tool, input) in [
                ("bash", json!({"command": "ls"})),
                ("write", json!({"path": "a", "content": ""})),
            ] {
                let err = w.gate.authorize(tool, &input, &ctx).await.unwrap_err();
                assert!(
                    err.contains("needs the user's approval"),
                    "{mode:?} {tool}: {err}"
                );
            }
        }
    }

    fn usage() -> TokenUsage {
        TokenUsage {
            input: 1,
            output: 1,
            ..Default::default()
        }
    }

    fn agent(
        w: &Wiring,
        ws: &Path,
        gate: Arc<dyn ToolGate>,
        turns: Vec<Vec<codeforme_core::StreamEvent>>,
    ) -> Agent {
        Agent::new(
            Arc::new(MockProvider::new(turns)),
            w.registry.clone(),
            ToolContext::new(ws),
            AgentConfig::new("claude-opus-5-5", "sys"),
            UsageTracker::new("t", PricingTable::builtin()),
            gate,
        )
    }

    /// Nobody can be asked until `approve` is set, then everything is approved: stands in
    /// for re-running the same session with `--yes`.
    struct Switch(AtomicBool);

    #[async_trait]
    impl Prompter for Switch {
        async fn ask(&self, _: &Request, _: Option<&str>, _: &CancellationToken) -> Answer {
            if self.0.load(Ordering::SeqCst) {
                Answer::Yes
            } else {
                Answer::Unavailable
            }
        }
    }

    fn results(m: &Message) -> Vec<(String, bool)> {
        m.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => Some((content.clone(), *is_error)),
                _ => None,
            })
            .collect()
    }

    /// The model edits a file; with no terminal the permission prompt is denied and the
    /// model sees an error. Re-running with `--yes` semantics succeeds, concurrent edits
    /// to one file in a turn both land, and undo restores the original.
    #[tokio::test]
    async fn edit_denied_without_tty_then_allowed_with_yes_then_undone() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        std::fs::write(ws.join("hello.txt"), "hello world\n").unwrap();
        let sessions = dir.path().join("sessions");
        let switch = Arc::new(Switch(AtomicBool::new(false)));
        let w = wire(WiringOptions {
            workspace_root: &ws,
            sessions_dir: sessions.clone(),
            meta: SessionMeta {
                id: "sess".into(),
                started_at: 1,
                prompt: "edit it".into(),
                model: Some("m".into()),
                ..SessionMeta::default()
            },
            resume: false,
            lock: None,
            mode: Mode::Normal,
            permissions: PermissionsConfig::default(),
            auto: None,
            sandbox: SandboxMode::Off,
            sandbox_write_paths: vec![],
            sandbox_network: true,
            sandbox_hide_paths: vec![],
            sandbox_tuning: SandboxTuning::default(),
            scrub_env: vec![],
            lsp: Default::default(),
            web: Default::default(),
            prompter: switch.clone(),
            notices: None,
            agent_confined: false,
            fast_path_notices: None,
        })
        .unwrap();

        // Phase 1: non-TTY, the edit is refused.
        let mut a = agent(
            &w,
            &ws,
            w.gate.clone(),
            vec![
                MockProvider::tool_turn(&[("r", "read_file", r#"{"path":"hello.txt"}"#)], usage()),
                MockProvider::tool_turn(
                    &[(
                        "e",
                        "edit",
                        r#"{"path":"hello.txt","old_string":"world","new_string":"there"}"#,
                    )],
                    usage(),
                ),
                MockProvider::text_turn("I could not edit the file", usage()),
            ],
        );
        let mut messages = vec![Message::user_text("change world to there")];
        let out = a.run(&mut messages, &mut |_| {}).await.unwrap();
        assert_eq!(out.finish, FinishReason::EndTurn);
        assert_eq!(
            results(&messages[2]),
            vec![(results(&messages[2])[0].0.clone(), false)]
        );
        let denied = results(&messages[4]);
        assert_eq!(denied.len(), 1);
        assert!(denied[0].1, "denial must be an error result");
        assert!(
            denied[0].0.contains("permission denied") && denied[0].0.contains("--yes"),
            "{}",
            denied[0].0
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("hello.txt")).unwrap(),
            "hello world\n"
        );

        // Phase 2: same session and read history, but now the prompt is approved.
        switch.0.store(true, Ordering::SeqCst);
        let mut a = agent(
            &w,
            &ws,
            w.gate.clone(),
            vec![
                MockProvider::tool_turn(
                    &[
                        (
                            "e1",
                            "edit",
                            r#"{"path":"hello.txt","old_string":"hello","new_string":"HELLO"}"#,
                        ),
                        (
                            "e2",
                            "edit",
                            r#"{"path":"hello.txt","old_string":"world","new_string":"WORLD"}"#,
                        ),
                        ("b", "bash", r#"{"command":"rm -rf /"}"#),
                    ],
                    usage(),
                ),
                MockProvider::text_turn("done", usage()),
            ],
        );
        messages.push(Message::user_text("ok, you may edit now"));
        a.run(&mut messages, &mut |_| {}).await.unwrap();
        let r = results(&messages[messages.len() - 2]);
        assert_eq!(r.len(), 3);
        assert!(!r[0].1 && !r[1].1, "{r:?}");
        assert!(
            r[2].1 && r[2].0.contains("blocked"),
            "hard deny must survive --yes: {r:?}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("hello.txt")).unwrap(),
            "HELLO WORLD\n"
        );

        // Undo restores the pre-edit content.
        let store = SessionStore::new(&sessions);
        let plan = store.plan_undo("sess", 1, &ws).unwrap();
        assert_eq!(plan.files.len(), 1);
        store.apply_undo(&plan, false).unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.join("hello.txt")).unwrap(),
            "hello world\n"
        );
    }
}
