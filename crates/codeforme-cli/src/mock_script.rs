//! A scripted provider for end-to-end tests of the TUI (`chat --mock-script FILE`).
//!
//! Only built with the `test-support` feature.
//!
//! The file is a JSON array with one object per model turn:
//! `{"text": "reply"}` or `{"tools": [["id", "tool", "{\"json\":\"input\"}"]]}`, optionally
//! with `"text"` before the tool calls. Not meant for users.

use anyhow::{Context, Result};
use codeforme_core::{Provider, StopReason, StreamEvent};
use codeforme_providers::MockProvider;
use codeforme_usage::TokenUsage;
use serde::Deserialize;
use std::path::Path;
use std::sync::Arc;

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
    let hang_from = turns.iter().position(|t| t.hang);
    let scripted = turns
        .into_iter()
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
    Ok(Arc::new(match hang_from {
        Some(n) => mock.hanging_from(n),
        None => mock,
    }))
}
