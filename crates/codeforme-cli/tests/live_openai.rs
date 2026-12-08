//! Opt-in live test against a real OpenAI-compatible server (LM Studio, Ollama, ...).
//!
//! Ignored by default and a no-op unless both variables are set:
//!
//! ```text
//! CODEFORME_LIVE_OPENAI_BASE_URL=http://host:1234/v1 \
//! CODEFORME_LIVE_OPENAI_MODEL=qwen/qwen3-coder-next \
//!   cargo test -p codeforme-cli --test live_openai -- --ignored --nocapture
//! ```
//! `CODEFORME_LIVE_OPENAI_API_KEY_ENV` optionally names an env var holding a key.

use codeforme_core::{Agent, AgentConfig, AgentEvent, FinishReason, Message, ToolContext};
use codeforme_providers::{OpenAiCompatConfig, OpenAiCompatProvider};
use codeforme_tools::builtin_registry;
use codeforme_usage::{PricingTable, UsageTracker};
use std::sync::Arc;
use std::time::Duration;

const ENV_BASE_URL: &str = "CODEFORME_LIVE_OPENAI_BASE_URL";
const ENV_MODEL: &str = "CODEFORME_LIVE_OPENAI_MODEL";
const ENV_KEY_ENV: &str = "CODEFORME_LIVE_OPENAI_API_KEY_ENV";
const MAGIC: &str = "PLUMBTREE-7431";
const TIMEOUT: Duration = Duration::from_secs(300);

/// An empty value counts as unset.
fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

#[tokio::test]
#[ignore = "needs a live server; see the module docs"]
async fn one_tool_using_turn() {
    let (Some(base_url), Some(model)) = (env_nonempty(ENV_BASE_URL), env_nonempty(ENV_MODEL))
    else {
        eprintln!("skipping: set {ENV_BASE_URL} and {ENV_MODEL}");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("fixture.txt"),
        format!("The magic word is {MAGIC}.\n"),
    )
    .unwrap();

    let mut cfg = OpenAiCompatConfig::custom("live", base_url);
    cfg.api_key_env = env_nonempty(ENV_KEY_ENV);
    let provider = Arc::new(OpenAiCompatProvider::new(cfg).unwrap());
    let mut agent_cfg = AgentConfig::new(
        &model,
        "You are a coding agent. Use tools to inspect files.",
    );
    agent_cfg.max_iterations = 6;
    let mut agent = Agent::new(
        provider,
        builtin_registry(),
        ToolContext {
            workspace_root: dir.path().to_path_buf(),
        },
        agent_cfg,
        UsageTracker::new("live-test", PricingTable::builtin()),
    );

    let mut messages = vec![Message::user_text(
        "Use the read_file tool to read fixture.txt, then tell me the magic word it contains.",
    )];
    let mut tool_calls = Vec::new();
    let outcome = tokio::time::timeout(
        TIMEOUT,
        agent.run(&mut messages, &mut |e| {
            if let AgentEvent::ToolCall { name, .. } = e {
                tool_calls.push(name);
            }
        }),
    )
    .await
    .expect("live run timed out")
    .expect("live run failed");

    assert!(
        tool_calls.iter().any(|n| n == "read_file"),
        "no read_file call: {tool_calls:?}"
    );
    assert_eq!(outcome.finish, FinishReason::EndTurn);
    let u = agent.usage().total().usage;
    assert!(u.total_input() + u.output > 0, "no usage recorded: {u:?}");
    let answer = messages.last().unwrap().text();
    eprintln!("tool calls: {tool_calls:?}\nusage: {u:?}\nanswer: {answer}");
}
