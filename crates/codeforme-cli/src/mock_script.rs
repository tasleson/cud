//! A scripted provider for end-to-end tests of the TUI (`chat --mock-script FILE`).
//!
//! Only built with the `test-support` feature.
//!
//! The file is a JSON array with one object per model turn:
//! `{"text": "reply"}` or `{"tools": [["id", "tool", "{\"json\":\"input\"}"]]}`, optionally
//! with `"text"` before the tool calls. Not meant for users.

use anyhow::{Context, Result};
use async_trait::async_trait;
use codeforme_core::{ChatRequest, EventStream, Provider, ProviderError, StopReason, StreamEvent};
use codeforme_providers::MockProvider;
use codeforme_usage::TokenUsage;
use serde::Deserialize;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const MOCK_INPUT_TOKENS: u64 = 120;
const MOCK_OUTPUT_TOKENS: u64 = 30;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    tools: Vec<(String, String, String)>,
    /// Never finish this turn (for cancellation tests).
    #[serde(default)]
    hang: bool,
    /// Panic instead of answering (for tests of a turn that dies).
    #[serde(default)]
    panic: bool,
}

/// Panics on the request numbers (counting from 0) it was told to, and otherwise answers
/// from the inner provider, whose script has no entries for the panicking requests.
struct PanicOn {
    inner: MockProvider,
    panics: Vec<usize>,
    requests: AtomicUsize,
}

#[async_trait]
impl Provider for PanicOn {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn stream(&self, request: ChatRequest) -> Result<EventStream, ProviderError> {
        let n = self.requests.fetch_add(1, Ordering::SeqCst);
        if self.panics.contains(&n) {
            panic!("scripted panic in request {n}");
        }
        self.inner.stream(request).await
    }
}

pub fn load(path: &Path) -> Result<Arc<dyn Provider>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read mock script {}", path.display()))?;
    let turns: Vec<Turn> = serde_json::from_str(&text)
        .with_context(|| format!("invalid mock script {}", path.display()))?;
    let usage = TokenUsage {
        input: MOCK_INPUT_TOKENS,
        output: MOCK_OUTPUT_TOKENS,
        ..Default::default()
    };
    let panics: Vec<usize> = (0..turns.len()).filter(|&i| turns[i].panic).collect();
    // The inner provider only has the turns that answer.
    let hang_from = turns.iter().filter(|t| !t.panic).position(|t| t.hang);
    let scripted = turns
        .into_iter()
        .filter(|t| !t.panic)
        .map(|t| {
            let calls: Vec<(&str, &str, &str)> = t
                .tools
                .iter()
                .map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str()))
                .collect();
            let mut events = Vec::new();
            if let Some(text) = &t.text {
                events.push(StreamEvent::TextDelta(text.clone()));
            }
            if calls.is_empty() {
                MockProvider::stopped(events, usage, StopReason::EndTurn)
            } else {
                let mut tool_turn = MockProvider::tool_turn(&calls, usage);
                events.append(&mut tool_turn);
                events
            }
        })
        .collect();
    let mock = MockProvider::new(scripted);
    let mock = match hang_from {
        Some(n) => mock.hanging_from(n),
        None => mock,
    };
    if panics.is_empty() {
        return Ok(Arc::new(mock));
    }
    Ok(Arc::new(PanicOn {
        inner: mock,
        panics,
        requests: AtomicUsize::new(0),
    }))
}
