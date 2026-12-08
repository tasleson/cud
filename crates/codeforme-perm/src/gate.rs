//! The [`ToolGate`] that applies a [`Policy`] and asks the user when needed.

use crate::request::{Request, describe};
use crate::rules::{Decision, Policy};
use async_trait::async_trait;
use codeforme_core::{ToolContext, ToolGate};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    /// Allow this and similar calls for the rest of the session.
    Always,
    /// Nobody can be asked (no terminal).
    Unavailable,
}

#[async_trait]
pub trait Prompter: Send + Sync {
    async fn ask(&self, request: &Request) -> Answer;
}

/// Used when there is no terminal: every question is unanswerable.
pub struct UnavailablePrompter;

#[async_trait]
impl Prompter for UnavailablePrompter {
    async fn ask(&self, _request: &Request) -> Answer {
        Answer::Unavailable
    }
}

pub struct PermissionGate {
    policy: Policy,
    prompter: Arc<dyn Prompter>,
    /// Calls of one turn run concurrently; prompts must not interleave.
    prompt_lock: Mutex<()>,
}

impl PermissionGate {
    pub fn new(policy: Policy, prompter: Arc<dyn Prompter>) -> PermissionGate {
        PermissionGate {
            policy,
            prompter,
            prompt_lock: Mutex::new(()),
        }
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    async fn check(&self, req: &Request) -> Result<(), String> {
        match self.policy.decide(req) {
            Decision::Allow => return Ok(()),
            Decision::Deny(why) => return Err(format!("permission denied: {why}")),
            Decision::Ask => {}
        }
        let _one_prompt_at_a_time = self.prompt_lock.lock().await;
        // An "always" answer to an earlier prompt may already cover this call.
        if self.policy.decide(req) == Decision::Allow {
            return Ok(());
        }
        match self.prompter.ask(req).await {
            Answer::Yes => Ok(()),
            Answer::Always => {
                self.policy.allow_always(req);
                Ok(())
            }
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
        self.check(&describe(tool, input, &ctx.workspace_root))
            .await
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
    }

    impl Scripted {
        fn new(answers: Vec<Answer>) -> Arc<Scripted> {
            Arc::new(Scripted {
                answers: StdMutex::new(answers),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                asked: StdMutex::default(),
            })
        }
    }

    #[async_trait]
    impl Prompter for Scripted {
        async fn ask(&self, request: &Request) -> Answer {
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
    async fn always_is_remembered() {
        let p = Scripted::new(vec![Answer::Always]);
        let g = gate(p.clone(), Mode::Normal);
        let bash = |c: &str| json!({"command": c});
        g.authorize("bash", &bash("cargo test"), &ctx())
            .await
            .unwrap();
        g.authorize("bash", &bash("cargo build"), &ctx())
            .await
            .unwrap();
        assert_eq!(p.asked.lock().unwrap().len(), 1);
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
