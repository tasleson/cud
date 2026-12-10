//! The permission [`Prompter`] for the TUI: questions become modals.
//!
//! The agent loop calls [`TuiPrompter::ask`] from its own task. The question is sent to the
//! UI as an [`Event::Permission`] and the call waits for the answer, which the I/O loop
//! delivers through [`Replies::answer`] when the app produces an
//! [`Effect::AnswerPermission`](crate::app::Effect::AnswerPermission). If the turn is cancelled
//! first, the question is withdrawn ([`Event::PermissionClosed`]) and the call returns
//! [`Answer::Cancelled`] at once. The permission gate already serializes questions.

use crate::app::{Event, PermissionPrompt};
use async_trait::async_trait;
use codeforme_core::CancellationToken;
use codeforme_perm::{Answer, Prompter, Request};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

/// Sends an event to the UI.
pub type Emit = Arc<dyn Fn(Event) + Send + Sync>;

/// Open questions, waiting for their answers.
#[derive(Default)]
pub struct Replies {
    open: Mutex<HashMap<u64, oneshot::Sender<Answer>>>,
}

impl Replies {
    /// Deliver the user's answer to question `id`. Unknown (already withdrawn) ids are
    /// ignored.
    pub fn answer(&self, id: u64, answer: Answer) {
        if let Some(tx) = self.open.lock().unwrap().remove(&id) {
            let _ = tx.send(answer);
        }
    }
}

pub struct TuiPrompter {
    emit: Emit,
    next_id: AtomicU64,
    replies: Arc<Replies>,
}

impl TuiPrompter {
    pub fn new(emit: Emit) -> TuiPrompter {
        TuiPrompter {
            emit,
            next_id: AtomicU64::new(1),
            replies: Arc::default(),
        }
    }

    /// Where answers go.
    pub fn replies(&self) -> Arc<Replies> {
        self.replies.clone()
    }
}

#[async_trait]
impl Prompter for TuiPrompter {
    async fn ask(
        &self,
        request: &Request,
        always: Option<&str>,
        cancel: &CancellationToken,
    ) -> Answer {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.replies.open.lock().unwrap().insert(id, tx);
        (self.emit)(Event::Permission(PermissionPrompt {
            id,
            tool: request.tool.clone(),
            summary: request.summary.clone(),
            preview: request.preview.clone(),
            always: always.map(str::to_string),
            sandbox: request.sandbox.clone(),
        }));
        tokio::select! {
            answer = rx => answer.unwrap_or(Answer::Unavailable),
            () = cancel.cancelled() => {
                self.replies.open.lock().unwrap().remove(&id);
                (self.emit)(Event::PermissionClosed(id));
                Answer::Cancelled
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codeforme_core::{ToolContext, ToolGate};
    use codeforme_perm::{Mode, PermissionGate, PermissionsConfig, Policy, describe};
    use serde_json::json;
    use std::path::Path;
    use std::time::Duration;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    fn prompter() -> (Arc<TuiPrompter>, UnboundedReceiver<Event>) {
        let (tx, rx) = unbounded_channel();
        let emit: Emit = Arc::new(move |e| {
            let _ = tx.send(e);
        });
        (Arc::new(TuiPrompter::new(emit)), rx)
    }

    fn edit_request() -> Request {
        describe(
            "edit",
            &json!({"path": "a.rs", "old_string": "x", "new_string": "y"}),
            Path::new("/ws"),
        )
    }

    async fn next(rx: &mut UnboundedReceiver<Event>) -> Event {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("no event")
            .expect("channel closed")
    }

    #[tokio::test]
    async fn the_question_reaches_the_ui_and_the_answer_comes_back() {
        for answer in [Answer::Yes, Answer::No, Answer::Always] {
            let (p, mut rx) = prompter();
            let replies = p.replies();
            let cancel = CancellationToken::new();
            let p2 = p.clone();
            let asked = tokio::spawn(async move {
                p2.ask(&edit_request(), Some("`edit` under `./`"), &cancel)
                    .await
            });
            let Event::Permission(q) = next(&mut rx).await else {
                panic!("expected a permission event");
            };
            assert_eq!(q.tool, "edit");
            assert_eq!(q.summary, "edit a.rs");
            assert_eq!(q.preview.as_deref(), Some("- x\n+ y"));
            assert_eq!(q.always.as_deref(), Some("`edit` under `./`"));
            replies.answer(q.id, answer);
            assert_eq!(asked.await.unwrap(), answer);
        }
    }

    #[tokio::test]
    async fn cancelling_withdraws_the_question() {
        let (p, mut rx) = prompter();
        let cancel = CancellationToken::new();
        let (p2, c2) = (p.clone(), cancel.clone());
        let asked = tokio::spawn(async move { p2.ask(&edit_request(), None, &c2).await });
        let Event::Permission(q) = next(&mut rx).await else {
            panic!("expected a permission event");
        };
        cancel.cancel();
        assert_eq!(asked.await.unwrap(), Answer::Cancelled);
        assert!(matches!(next(&mut rx).await, Event::PermissionClosed(id) if id == q.id));
        // a late answer is harmless
        p.replies().answer(q.id, Answer::Yes);
    }

    /// Through the real permission gate: two edits in one turn ask one question at a time.
    #[tokio::test]
    async fn the_gate_asks_one_question_at_a_time() {
        let (p, mut rx) = prompter();
        let replies = p.replies();
        let gate = Arc::new(PermissionGate::new(
            Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap(),
            p,
        ));
        let input = |path: &str| json!({"path": path, "old_string": "x", "new_string": "y"});
        let ctx = ToolContext::new("/ws");
        let (g1, c1, i1) = (gate.clone(), ctx.clone(), input("a/one.rs"));
        let (g2, c2, i2) = (gate.clone(), ctx.clone(), input("b/two.rs"));
        let first = tokio::spawn(async move { g1.authorize("edit", &i1, &c1).await });
        let second = tokio::spawn(async move { g2.authorize("edit", &i2, &c2).await });
        let Event::Permission(q1) = next(&mut rx).await else {
            panic!("expected a question");
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(150), rx.recv())
                .await
                .is_err(),
            "the second question must wait for the first"
        );
        replies.answer(q1.id, Answer::Yes);
        let Event::Permission(q2) = next(&mut rx).await else {
            panic!("expected the second question");
        };
        replies.answer(q2.id, Answer::No);
        let mut results = [first.await.unwrap(), second.await.unwrap()];
        results.sort_by_key(Result::is_ok);
        assert!(results[0].as_ref().unwrap_err().contains("declined"));
        assert!(results[1].is_ok());
    }
}
