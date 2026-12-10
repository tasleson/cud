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
//!
//! LM Studio constraint: only ONE model may be loaded on the node at a time, or it runs
//! out of RAM. Use only the model named in `CODEFORME_LIVE_OPENAI_MODEL`, never request
//! another one, and do not run these tests in parallel (use `--test-threads=1`). Before a
//! run, check that `GET <server>/api/v0/models` shows that model as the only one with
//! `"state": "loaded"`.

use codeforme_core::{Agent, AgentConfig, AgentEvent, FinishReason, Message, ToolContext};
use codeforme_perm::{Mode, PermissionGate, PermissionsConfig, Policy, UnavailablePrompter};
use codeforme_providers::{OpenAiCompatConfig, OpenAiCompatProvider};
use codeforme_tools::{
    Checkpoints, SandboxConfig, SandboxMode, SessionMeta, SessionStore, ToolEnv, builtin_registry,
    registry_with_env,
};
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
    let dir = scratch_dir();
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
        ToolContext::new(dir.path().to_path_buf()),
        agent_cfg,
        UsageTracker::new("live-test", PricingTable::builtin()),
        // read-only tools only: this run must not be able to change anything
        Arc::new(PermissionGate::new(
            Policy::new(PermissionsConfig::default(), Mode::ReadOnly).unwrap(),
            Arc::new(UnavailablePrompter),
        )),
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

/// The model finds a function with grep and edits it; undo then restores the file.
#[tokio::test]
#[ignore = "needs a live server; see the module docs"]
async fn grep_then_edit_then_undo() {
    let (Some(base_url), Some(model)) = (env_nonempty(ENV_BASE_URL), env_nonempty(ENV_MODEL))
    else {
        eprintln!("skipping: set {ENV_BASE_URL} and {ENV_MODEL}");
        return;
    };
    let dir = scratch_dir();
    let ws = dir.path().join("ws");
    std::fs::create_dir(&ws).unwrap();
    let original = "fn greeting() -> &'static str {\n    \"hello\"\n}\n";
    std::fs::write(ws.join("lib.rs"), original).unwrap();
    let sessions = dir.path().join("sessions");
    let meta = SessionMeta {
        id: "live".into(),
        workspace_root: ws.canonicalize().unwrap(),
        started_at: 0,
        prompt: "live edit".into(),
        model: None,
        provider: None,
        effort: None,
        ..SessionMeta::default()
    };
    let cp = Arc::new(Checkpoints::create(&sessions, &meta).unwrap());
    let registry = registry_with_env(
        ToolEnv::new(cp.clone()),
        SandboxConfig {
            mode: SandboxMode::Off,
            ..SandboxConfig::default()
        },
    );

    struct Gate(PermissionGate, Arc<Checkpoints>);
    #[async_trait::async_trait]
    impl codeforme_core::ToolGate for Gate {
        async fn authorize(
            &self,
            t: &str,
            i: &serde_json::Value,
            c: &ToolContext,
        ) -> Result<(), String> {
            self.0.authorize(t, i, c).await
        }
        fn path_filter(&self, tool: &str) -> std::sync::Arc<dyn codeforme_core::PathFilter> {
            self.0.path_filter(tool)
        }
        fn begin_turn(&self) {
            self.1.begin_turn();
        }
    }
    let policy = Policy::new(PermissionsConfig::default(), Mode::AutoYes).unwrap();
    let gate = Arc::new(Gate(
        PermissionGate::new(policy, Arc::new(UnavailablePrompter)),
        cp,
    ));

    let mut cfg = OpenAiCompatConfig::custom("live", base_url);
    cfg.api_key_env = env_nonempty(ENV_KEY_ENV);
    let provider = Arc::new(OpenAiCompatProvider::new(cfg).unwrap());
    let mut agent_cfg = AgentConfig::new(
        &model,
        "You are a coding agent. Use grep to find code, read_file before editing, and edit to change files.",
    );
    agent_cfg.max_iterations = 10;
    let mut agent = Agent::new(
        provider,
        registry,
        ToolContext::new(ws.canonicalize().unwrap()),
        agent_cfg,
        UsageTracker::new("live-test", PricingTable::builtin()),
        gate,
    );
    let mut messages = vec![Message::user_text(
        "Use grep to find the function `greeting`, then use the edit tool to change the string it returns from \"hello\" to \"howdy\".",
    )];
    let mut calls = Vec::new();
    tokio::time::timeout(
        TIMEOUT,
        agent.run(&mut messages, &mut |e| {
            if let AgentEvent::ToolCall { name, .. } = e {
                calls.push(name);
            }
        }),
    )
    .await
    .expect("live run timed out")
    .expect("live run failed");
    eprintln!("tool calls: {calls:?}");
    assert!(calls.iter().any(|n| n == "grep"), "no grep call: {calls:?}");
    let edited = std::fs::read_to_string(ws.join("lib.rs")).unwrap();
    assert!(edited.contains("howdy"), "file not edited: {edited}");

    let store = SessionStore::new(&sessions);
    let plan = store.plan_undo("live", 10, &ws).unwrap();
    store.apply_undo(&plan, false).unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.join("lib.rs")).unwrap(),
        original
    );
}

/// A throwaway directory below the target directory and not `/tmp`: the agent's sandbox
/// replaces `/tmp` by an empty one, so a script or a config file there would not be found.
fn scratch_dir() -> tempfile::TempDir {
    let base = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("cfm-")
        .tempdir_in(base)
        .unwrap()
}
