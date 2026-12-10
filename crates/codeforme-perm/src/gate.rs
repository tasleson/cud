//! The [`ToolGate`] that applies a [`Policy`] and asks the user when needed.

use crate::containment::FastPath;
use crate::request::{Request, describe_with};
use crate::rules::{Decision, Policy, ReviewLock};
use async_trait::async_trait;
use codeforme_core::{CancellationToken, PathFilter, ToolContext, ToolGate};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    /// Allow what [`Policy::always_scope`] describes for the rest of the session.
    Always,
    /// Nobody can be asked (no terminal).
    Unavailable,
    /// The run was interrupted while the question was open.
    Cancelled,
}

#[async_trait]
pub trait Prompter: Send + Sync {
    /// Ask whether to run `request`. `always` describes what answering "always" would
    /// permit (`None`: not offered, so "always" counts as "yes" once). Implementations
    /// must return [`Answer::Cancelled`] promptly when `cancel` fires.
    async fn ask(
        &self,
        request: &Request,
        always: Option<&str>,
        cancel: &CancellationToken,
    ) -> Answer;
}

/// Used when there is no terminal: every question is unanswerable.
pub struct UnavailablePrompter;

#[async_trait]
impl Prompter for UnavailablePrompter {
    async fn ask(&self, _: &Request, _: Option<&str>, _: &CancellationToken) -> Answer {
        Answer::Unavailable
    }
}

/// Says which language server command a file would start, for the prompt.
pub type LspCommandLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Told when a call was allowed because of the sandbox and not by a rule or the user: the
/// request and why. For `run --verbose`; nothing is shown by default.
pub type FastPathNotice = Arc<dyn Fn(&Request, FastPath) + Send + Sync>;

pub struct PermissionGate {
    policy: Policy,
    lsp_command: Option<LspCommandLookup>,
    fast_path_notice: Option<FastPathNotice>,
    prompter: Arc<dyn Prompter>,
    /// Calls of one turn run concurrently; prompts must not interleave.
    prompt_lock: Mutex<()>,
}

impl PermissionGate {
    pub fn new(policy: Policy, prompter: Arc<dyn Prompter>) -> PermissionGate {
        PermissionGate {
            policy,
            prompter,
            lsp_command: None,
            fast_path_notice: None,
            prompt_lock: Mutex::new(()),
        }
    }

    /// Name the language server program in the prompts of the `lsp_*` tools.
    pub fn with_lsp_command(mut self, lookup: LspCommandLookup) -> PermissionGate {
        self.lsp_command = Some(lookup);
        self
    }

    /// Report the calls that the sandbox let through without a question.
    pub fn with_fast_path_notice(mut self, notice: FastPathNotice) -> PermissionGate {
        self.fast_path_notice = Some(notice);
        self
    }

    pub fn review_lock(&self) -> ReviewLock {
        self.policy.review_lock()
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    async fn check(&self, req: &Request, cancel: &CancellationToken) -> Result<(), String> {
        let (decision, fast) = self.policy.evaluate(req);
        match decision {
            Decision::Allow => {
                if let Some(fast) = fast {
                    tracing::debug!(
                        "allowed without asking: {} ({})",
                        req.summary,
                        fast.reason()
                    );
                    if let Some(notice) = &self.fast_path_notice {
                        notice(req, fast);
                    }
                }
                return Ok(());
            }
            Decision::Deny(why) => return Err(format!("permission denied: {why}")),
            Decision::Ask => {}
        }
        let _one_prompt_at_a_time = self.prompt_lock.lock().await;
        // An "always" answer to an earlier prompt may already cover this call.
        if self.policy.decide(req) == Decision::Allow {
            return Ok(());
        }
        let always = self.policy.always_scope(req);
        match self.prompter.ask(req, always.as_deref(), cancel).await {
            Answer::Yes => Ok(()),
            Answer::Always => {
                if always.is_some() {
                    self.policy.allow_always(req);
                }
                Ok(())
            }
            Answer::Cancelled => Err("permission denied: the run was interrupted".into()),
            Answer::No => Err(format!(
                "permission denied: the user declined `{}`. Do not retry the same call; ask the user how to proceed or try a different approach",
                req.summary
            )),
            Answer::Unavailable => Err(format!(
                "permission denied: `{}` needs the user's approval but no terminal is available to ask. \
                 The user can re-run with --yes, or add an allow rule under [permissions] in the config file. \
                 Use read-only tools or explain what you would change instead",
                req.tool
            )),
        }
    }
}

#[async_trait]
impl ToolGate for PermissionGate {
    async fn authorize(&self, tool: &str, input: &Value, ctx: &ToolContext) -> Result<(), String> {
        let lookup = |path: &str| self.lsp_command.as_ref().and_then(|f| f(path));
        let mut request = describe_with(tool, input, &ctx.workspace_root, &lookup);
        // what a prompt tells the user about the sandbox this call would run under
        request.sandbox = Some(self.policy.containment().describe());
        self.check(&request, &ctx.cancel).await
    }

    fn path_filter(&self, tool: &str) -> Arc<dyn PathFilter> {
        self.policy.path_filter(tool)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{Mode, PermissionsConfig};
    use serde_json::json;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// Answers from a script and records overlapping prompts.
    struct Scripted {
        answers: StdMutex<Vec<Answer>>,
        active: AtomicUsize,
        max_active: AtomicUsize,
        asked: StdMutex<Vec<String>>,
        scopes: StdMutex<Vec<Option<String>>>,
        sandboxes: StdMutex<Vec<Option<String>>>,
    }

    impl Scripted {
        fn new(answers: Vec<Answer>) -> Arc<Scripted> {
            Arc::new(Scripted {
                answers: StdMutex::new(answers),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                asked: StdMutex::default(),
                scopes: StdMutex::default(),
                sandboxes: StdMutex::default(),
            })
        }
    }

    #[async_trait]
    impl Prompter for Scripted {
        async fn ask(
            &self,
            request: &Request,
            always: Option<&str>,
            _: &CancellationToken,
        ) -> Answer {
            self.scopes.lock().unwrap().push(always.map(str::to_string));
            self.sandboxes.lock().unwrap().push(request.sandbox.clone());
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            self.asked.lock().unwrap().push(request.summary.clone());
            self.answers.lock().unwrap().remove(0)
        }
    }

    fn gate(p: Arc<dyn Prompter>, mode: Mode) -> PermissionGate {
        PermissionGate::new(Policy::new(PermissionsConfig::default(), mode).unwrap(), p)
    }

    fn ctx() -> ToolContext {
        ToolContext::new("/ws")
    }

    #[tokio::test]
    async fn outcomes() {
        let edit = json!({"path": "a", "old_string": "x", "new_string": "y"});
        for (answer, ok, needle) in [
            (Answer::Yes, true, ""),
            (Answer::Always, true, ""),
            (Answer::No, false, "declined"),
            (Answer::Unavailable, false, "no terminal"),
        ] {
            let g = gate(Scripted::new(vec![answer]), Mode::Normal);
            let r = g.authorize("edit", &edit, &ctx()).await;
            assert_eq!(r.is_ok(), ok, "{answer:?}");
            if !ok {
                let e = r.unwrap_err();
                assert!(
                    e.starts_with("permission denied") && e.contains(needle),
                    "{e}"
                );
            }
        }
        // read-only tools never prompt
        let p = Scripted::new(vec![]);
        let g = gate(p.clone(), Mode::Normal);
        g.authorize("read_file", &json!({"path": "a"}), &ctx())
            .await
            .unwrap();
        assert!(p.asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn always_is_remembered_within_its_scope() {
        let p = Scripted::new(vec![
            Answer::Always,
            Answer::Yes,
            Answer::Always,
            Answer::No,
        ]);
        let g = gate(p.clone(), Mode::Normal);
        let bash = |c: &str| json!({"command": c});
        g.authorize("bash", &bash("cargo test"), &ctx())
            .await
            .unwrap();
        g.authorize("bash", &bash("cargo test --release"), &ctx())
            .await
            .unwrap();
        assert_eq!(p.asked.lock().unwrap().len(), 1);
        // another subcommand is a new question, and the prompt says what "always" covers
        g.authorize("bash", &bash("cargo build"), &ctx())
            .await
            .unwrap();
        // a compound command is asked every time and offers no "always" at all
        g.authorize("bash", &bash("cargo test; rm x"), &ctx())
            .await
            .unwrap();
        g.authorize("bash", &bash("cargo test; rm x"), &ctx())
            .await
            .unwrap_err();
        assert_eq!(
            *p.scopes.lock().unwrap(),
            [
                Some("simple `cargo test ...` commands, but not with `--config`, `-Z`".to_string()),
                Some(
                    "simple `cargo build ...` commands, but not with `--config`, `-Z`".to_string()
                ),
                None,
                None
            ]
        );
    }

    #[tokio::test]
    async fn config_deny_beats_always() {
        let policy = Policy::new(
            PermissionsConfig {
                default: crate::rules::Action::Ask,
                rules: vec![crate::rules::Rule {
                    tool: "edit".into(),
                    pattern: Some("secrets/**".into()),
                    action: crate::rules::Action::Deny,
                }],
                ..PermissionsConfig::default()
            },
            Mode::Normal,
        )
        .unwrap();
        let p = Scripted::new(vec![Answer::Always]);
        let g = PermissionGate::new(policy, p.clone());
        let edit = |path: &str| json!({"path": path, "old_string": "x", "new_string": "y"});
        g.authorize("edit", &edit("a.rs"), &ctx()).await.unwrap();
        g.authorize("edit", &edit("b.rs"), &ctx()).await.unwrap();
        let e = g
            .authorize("edit", &edit("secrets/k"), &ctx())
            .await
            .unwrap_err();
        assert!(e.contains("permissions rule"), "{e}");
        assert_eq!(p.asked.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn cancelled_prompt_denies() {
        let g = gate(Scripted::new(vec![Answer::Cancelled]), Mode::Normal);
        let e = g
            .authorize("bash", &json!({"command": "make"}), &ctx())
            .await
            .unwrap_err();
        assert!(e.contains("interrupted"), "{e}");
    }

    #[tokio::test]
    async fn prompts_are_serialized_and_rechecked() {
        // Three concurrent identical calls: the first prompt answers "always", so the
        // other two must not prompt at all, and prompts never overlap.
        let p = Scripted::new(vec![Answer::Always, Answer::No, Answer::No]);
        let g = Arc::new(gate(p.clone(), Mode::Normal));
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let g = g.clone();
            tasks.push(tokio::spawn(async move {
                g.authorize("bash", &json!({"command": "make"}), &ctx())
                    .await
            }));
        }
        for t in tasks {
            t.await.unwrap().unwrap();
        }
        assert_eq!(p.asked.lock().unwrap().len(), 1);
        // distinct commands do prompt separately, but one at a time
        let p = Scripted::new(vec![Answer::Yes; 4]);
        let g = Arc::new(gate(p.clone(), Mode::Normal));
        let mut tasks = Vec::new();
        for i in 0..4 {
            let g = g.clone();
            tasks.push(tokio::spawn(async move {
                g.authorize(
                    "write",
                    &json!({"path": format!("f{i}"), "content": ""}),
                    &ctx(),
                )
                .await
            }));
        }
        for t in tasks {
            t.await.unwrap().unwrap();
        }
        assert_eq!(p.asked.lock().unwrap().len(), 4);
        assert_eq!(p.max_active.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn contained_calls_skip_the_prompt_and_are_reported() {
        use crate::containment::{Containment, SandboxBackend};
        let contained = Containment {
            backend: SandboxBackend::Namespace,
            agent_confined: true,
            shell_network: true,
            ..Containment::default()
        };
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let p = Scripted::new(vec![Answer::Yes]);
        let sink = seen.clone();
        let g = PermissionGate::new(
            Policy::new(PermissionsConfig::default(), Mode::Normal)
                .unwrap()
                .with_containment(contained),
            p.clone(),
        )
        .with_fast_path_notice(Arc::new(move |r, why| {
            sink.lock().unwrap().push((r.summary.clone(), why));
        }));
        let edit = json!({"path": "a", "old_string": "x", "new_string": "y"});
        g.authorize("edit", &edit, &ctx()).await.unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [("edit a".to_string(), FastPath::CheckpointedEdit)]
        );
        // shell network is on in this containment, so the shell still asks, and the
        // prompt names the sandbox
        g.authorize("bash", &json!({"command": "make"}), &ctx())
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(p.asked.lock().unwrap().len(), 1);
        assert_eq!(
            p.sandboxes.lock().unwrap()[0].as_deref(),
            Some("namespace; agent confined; shell network on")
        );
    }

    #[tokio::test]
    async fn yes_mode_skips_prompts_but_not_hard_denies() {
        let p = Scripted::new(vec![]);
        let g = gate(p.clone(), Mode::AutoYes);
        g.authorize("bash", &json!({"command": "make"}), &ctx())
            .await
            .unwrap();
        let e = g
            .authorize("bash", &json!({"command": "rm -rf /"}), &ctx())
            .await
            .unwrap_err();
        assert!(e.contains("blocked"), "{e}");
        let e = g
            .authorize(
                "write",
                &json!({"path": ".git/HEAD", "content": ""}),
                &ctx(),
            )
            .await
            .unwrap_err();
        assert!(e.contains(".git"), "{e}");
        assert!(p.asked.lock().unwrap().is_empty());
    }
}
