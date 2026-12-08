//! Connects the tools, the permission engine and the checkpoint store for a run.

use anyhow::{Context, Result};
use async_trait::async_trait;
use codeforme_core::{ToolContext, ToolGate, ToolRegistry};
use codeforme_perm::{Answer, Mode, PermissionGate, PermissionsConfig, Policy, Prompter, Request};
use codeforme_tools::{
    Checkpoints, SandboxConfig, SandboxMode, SessionMeta, ToolEnv, registry_with_env,
};
use serde_json::Value;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Everything the agent needs from this module.
pub struct Wiring {
    pub registry: ToolRegistry,
    pub gate: Arc<dyn ToolGate>,
    /// Kept for tests that swap the permission gate over the same checkpoint store.
    #[cfg_attr(not(test), allow(dead_code))]
    pub checkpoints: Arc<Checkpoints>,
}

pub struct WiringOptions<'a> {
    pub workspace_root: &'a Path,
    pub sessions_dir: PathBuf,
    pub session_id: String,
    pub prompt: String,
    pub model: String,
    pub mode: Mode,
    pub permissions: PermissionsConfig,
    pub sandbox: SandboxMode,
    pub sandbox_write_paths: Vec<PathBuf>,
    pub prompter: Arc<dyn Prompter>,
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

    fn begin_turn(&self) {
        self.checkpoints.begin_turn();
    }
}

pub fn wire(opts: WiringOptions<'_>) -> Result<Wiring> {
    let root = opts
        .workspace_root
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", opts.workspace_root.display()))?;
    let meta = SessionMeta {
        id: opts.session_id,
        workspace_root: root,
        started_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        prompt: opts.prompt,
        model: Some(opts.model),
    };
    let checkpoints = Arc::new(
        Checkpoints::create(&opts.sessions_dir, &meta)
            .context("cannot set up the undo checkpoint store")?,
    );
    let env = ToolEnv::new(checkpoints.clone());
    let registry = registry_with_env(
        env,
        SandboxConfig {
            mode: opts.sandbox,
            extra_write_paths: opts.sandbox_write_paths,
        },
    );
    let policy = Policy::new(opts.permissions, opts.mode)?;
    let gate = Arc::new(CliGate {
        permissions: PermissionGate::new(policy, opts.prompter),
        checkpoints: checkpoints.clone(),
    });
    Ok(Wiring {
        registry,
        gate,
        checkpoints,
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

pub fn format_question(req: &Request) -> String {
    let mut s = format!("\n? {}\n", req.summary);
    if let Some(p) = &req.preview {
        for l in p.lines() {
            s.push_str(&format!("    {l}\n"));
        }
    }
    s.push_str("  Allow? [y]es / [n]o / [a]lways this session: ");
    s
}

#[async_trait]
impl Prompter for TtyPrompter {
    async fn ask(&self, request: &Request) -> Answer {
        let question = format_question(request);
        tokio::task::spawn_blocking(move || {
            let mut err = std::io::stderr().lock();
            let _ = err.write_all(question.as_bytes());
            let _ = err.flush();
            let mut line = String::new();
            match std::io::stdin().lock().read_line(&mut line) {
                Ok(0) | Err(_) => Answer::No, // EOF: nobody answered
                Ok(_) => parse_answer(&line),
            }
        })
        .await
        .unwrap_or(Answer::No)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codeforme_core::{Agent, AgentConfig, ContentBlock, FinishReason, Message};
    use codeforme_perm::UnavailablePrompter;
    use codeforme_providers::MockProvider;
    use codeforme_tools::SessionStore;
    use codeforme_usage::{PricingTable, TokenUsage, UsageTracker};
    use serde_json::json;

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
        let q = format_question(&req);
        assert!(
            q.contains("? edit a.rs") && q.contains("    - x\n    + y\n") && q.contains("[a]lways"),
            "{q}"
        );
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
        )
        .with_gate(gate)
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
        let w = wire(WiringOptions {
            workspace_root: &ws,
            sessions_dir: sessions.clone(),
            session_id: "sess".into(),
            prompt: "edit it".into(),
            model: "m".into(),
            mode: Mode::Normal,
            permissions: PermissionsConfig::default(),
            sandbox: SandboxMode::Off,
            sandbox_write_paths: vec![],
            prompter: Arc::new(UnavailablePrompter),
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

        // Phase 2: same session and read history, but --yes semantics.
        let yes: Arc<dyn ToolGate> = Arc::new(CliGate {
            permissions: PermissionGate::new(
                Policy::new(PermissionsConfig::default(), Mode::AutoYes).unwrap(),
                Arc::new(UnavailablePrompter),
            ),
            checkpoints: w.checkpoints.clone(),
        });
        let mut a = agent(
            &w,
            &ws,
            yes,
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
        let plan = store.plan_undo("sess", 1).unwrap();
        assert_eq!(plan.files.len(), 1);
        store.apply_undo(&plan).unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.join("hello.txt")).unwrap(),
            "hello world\n"
        );
    }
}
