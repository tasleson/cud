//! Scripted provider for tests: each `stream` call replays the next scripted turn.

use async_trait::async_trait;
use codeforme_core::{ChatRequest, EventStream, Provider, ProviderError, StopReason, StreamEvent};
use codeforme_usage::TokenUsage;
use futures::{StreamExt, stream};
use std::collections::VecDeque;
use std::sync::Mutex;

#[derive(Debug, Default)]
pub struct MockProvider {
    turns: Mutex<VecDeque<Vec<StreamEvent>>>,
    requests: Mutex<Vec<ChatRequest>>,
    /// Turns from this index on never end after their scripted events.
    hang_from: Option<usize>,
    /// `stream()` itself never returns (a stalled connect or header wait).
    stall_connect: bool,
}

impl MockProvider {
    pub fn new(turns: Vec<Vec<StreamEvent>>) -> Self {
        MockProvider {
            turns: Mutex::new(turns.into()),
            requests: Mutex::default(),
            hang_from: None,
            stall_connect: false,
        }
    }

    /// Make `stream()` hang before yielding anything, like a stalled connection.
    pub fn stalled_connect(mut self) -> Self {
        self.stall_connect = true;
        self
    }

    /// After replaying its scripted events, every turn never ends (simulates a stalled
    /// connection, for cancellation tests).
    pub fn hanging(self) -> Self {
        self.hanging_from(0)
    }

    /// Like `hanging`, but only turns with index >= `turn` stall.
    pub fn hanging_from(mut self, turn: usize) -> Self {
        self.hang_from = Some(turn);
        self
    }

    /// Every request seen so far.
    pub fn requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().unwrap().clone()
    }

    /// A turn that streams `text` and ends normally.
    pub fn text_turn(text: &str, usage: TokenUsage) -> Vec<StreamEvent> {
        Self::stopped(
            vec![StreamEvent::TextDelta(text.into())],
            usage,
            StopReason::EndTurn,
        )
    }

    /// A turn that calls tools: `(id, name, raw input json)`. The raw JSON is
    /// split in two deltas to mimic streaming.
    pub fn tool_turn(calls: &[(&str, &str, &str)], usage: TokenUsage) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        for (id, name, raw) in calls {
            events.push(StreamEvent::ToolUseStart {
                id: (*id).into(),
                name: (*name).into(),
            });
            let mid = raw.len() / 2;
            events.push(StreamEvent::InputJsonDelta(raw[..mid].into()));
            events.push(StreamEvent::InputJsonDelta(raw[mid..].into()));
            events.push(StreamEvent::ToolUseStop);
        }
        Self::stopped(events, usage, StopReason::ToolUse)
    }

    pub fn stopped(
        mut events: Vec<StreamEvent>,
        usage: TokenUsage,
        reason: StopReason,
    ) -> Vec<StreamEvent> {
        events.push(StreamEvent::Usage(usage));
        events.push(StreamEvent::Stop { reason });
        events
    }
}

#[async_trait]
impl Provider for MockProvider {
    fn name(&self) -> &str {
        "mock"
    }

    async fn stream(&self, request: ChatRequest) -> Result<EventStream, ProviderError> {
        let index = {
            let mut reqs = self.requests.lock().unwrap();
            reqs.push(request);
            reqs.len() - 1
        };
        if self.stall_connect {
            std::future::pending::<()>().await;
        }
        let turn = self
            .turns
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| ProviderError::Stream("mock provider script exhausted".into()))?;
        let events = stream::iter(turn.into_iter().map(Ok));
        if self.hang_from.is_some_and(|from| index >= from) {
            Ok(events.chain(stream::pending()).boxed())
        } else {
            Ok(events.boxed())
        }
    }
}
