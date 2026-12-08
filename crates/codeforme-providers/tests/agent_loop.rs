//! Agent loop behavior, driven by the scripted mock provider.

use async_trait::async_trait;
use codeforme_core::{
    Agent, AgentConfig, AgentEvent, AllowAllGate, AllowAllPaths, CancellationToken, ContentBlock,
    FinishReason, Message, PathFilter, Role, StopReason, StreamEvent, Tool, ToolContext, ToolError,
    ToolGate, ToolOutput, ToolRegistry,
};
use codeforme_providers::MockProvider;
use codeforme_usage::{Cost, PricingTable, TokenUsage, UsageTracker};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Barrier;

const MODEL: &str = "claude-opus-5-5";

/// Returns `echo:<text>`; fails when asked to.
struct Echo;

#[async_trait]
impl Tool for Echo {
    fn name(&self) -> &str {
        "echo"
    }
    fn description(&self) -> &str {
        "echo"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]})
    }
    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        #[derive(serde::Deserialize)]
        struct In {
            text: String,
        }
        let In { text } = ToolError::parse_input(input)?;
        if text == "denied?" {
            return Ok(ToolOutput::text(format!(
                "denied:{}",
                ctx.path_filter.is_denied("secrets/k")
            )));
        }
        if text == "fail" {
            return Err(ToolError::Failed("it failed".into()));
        }
        Ok(ToolOutput::text(format!("echo:{text}")))
    }
}

/// Only completes once two calls are in flight at the same time.
struct Rendezvous(Arc<Barrier>);

#[async_trait]
impl Tool for Rendezvous {
    fn name(&self) -> &str {
        "rendezvous"
    }
    fn description(&self) -> &str {
        "waits for a peer"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, _input: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.0.wait().await;
        Ok(ToolOutput::text("met"))
    }
}

fn usage(output: u64) -> TokenUsage {
    TokenUsage {
        input: 10,
        output,
        ..Default::default()
    }
}

fn agent(provider: Arc<MockProvider>, budget: Option<f64>, max_iterations: usize) -> Agent {
    agent_gated(provider, budget, max_iterations, Arc::new(AllowAllGate))
}

fn agent_gated(
    provider: Arc<MockProvider>,
    budget: Option<f64>,
    max_iterations: usize,
    gate: Arc<dyn ToolGate>,
) -> Agent {
    let mut tools = ToolRegistry::new();
    tools
        .register(Echo)
        .register(Rendezvous(Arc::new(Barrier::new(2))));
    let mut config = AgentConfig::new(MODEL, "sys");
    config.max_iterations = max_iterations;
    let tracker =
        UsageTracker::new("test", PricingTable::builtin()).with_budget(budget.map(Cost::from_usd));
    Agent::new(
        provider,
        tools,
        ToolContext::new("."),
        config,
        tracker,
        gate,
    )
}

async fn run(
    agent: &mut Agent,
    prompt: &str,
) -> (Vec<Message>, codeforme_core::RunOutcome, Vec<AgentEvent>) {
    let mut messages = vec![Message::user_text(prompt)];
    let mut events = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        agent.run(&mut messages, &mut |e| events.push(e)),
    )
    .await
    .expect("agent loop hung")
    .expect("agent run failed");
    (messages, outcome, events)
}

fn results(m: &Message) -> Vec<(&str, &str, bool)> {
    m.content
        .iter()
        .map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => (tool_use_id.as_str(), content.as_str(), *is_error),
            other => panic!("expected tool_result, got {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn multiple_tool_calls_yield_one_user_message_with_all_results() {
    let provider = Arc::new(MockProvider::new(vec![
        MockProvider::tool_turn(
            &[
                ("t1", "echo", r#"{"text":"a"}"#),
                ("t2", "echo", r#"{"text":"b"}"#),
                ("t3", "echo", r#"{"text":"fail"}"#),
            ],
            usage(5),
        ),
        MockProvider::text_turn("all done", usage(7)),
    ]));
    let mut a = agent(provider.clone(), None, 10);
    let (messages, outcome, events) = run(&mut a, "go").await;

    assert_eq!(outcome.finish, FinishReason::EndTurn);
    assert_eq!(outcome.iterations, 2);
    // user, assistant(3 tool_use), user(3 results), assistant(text)
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[2].role, Role::User);
    assert_eq!(
        results(&messages[2]),
        vec![
            ("t1", "echo:a", false),
            ("t2", "echo:b", false),
            ("t3", "it failed", true)
        ]
    );
    assert_eq!(messages[3].text(), "all done");
    // The second request carried the results back.
    assert_eq!(provider.requests()[1].messages.len(), 3);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Text { text } if text == "all done"))
    );
    assert_eq!(a.usage().total().usage.output, 12);
}

#[tokio::test]
async fn tool_calls_run_concurrently() {
    // Completes only if both calls are in flight at once (timeout in `run` otherwise).
    let provider = Arc::new(MockProvider::new(vec![
        MockProvider::tool_turn(
            &[("a", "rendezvous", "{}"), ("b", "rendezvous", "{}")],
            usage(1),
        ),
        MockProvider::text_turn("ok", usage(1)),
    ]));
    let (messages, outcome, _) = run(&mut agent(provider, None, 10), "go").await;
    assert_eq!(outcome.finish, FinishReason::EndTurn);
    assert_eq!(
        results(&messages[2]),
        vec![("a", "met", false), ("b", "met", false)]
    );
}

#[tokio::test]
async fn bad_tool_calls_become_error_results() {
    // (tool name, raw input JSON, expected substring of the error)
    let cases = [
        ("echo", r#"{"text": "unterminated"#, "invalid JSON"),
        ("echo", "[1,2]", "must be a JSON object"),
        ("echo", r#"{"wrong":1}"#, "invalid input"),
        ("nope", "{}", "unknown tool"),
    ];
    for (name, raw, want) in cases {
        let provider = Arc::new(MockProvider::new(vec![
            MockProvider::tool_turn(&[("t", name, raw)], usage(1)),
            MockProvider::text_turn("recovered", usage(1)),
        ]));
        let (messages, outcome, _) = run(&mut agent(provider, None, 10), "go").await;
        assert_eq!(outcome.finish, FinishReason::EndTurn, "{raw}");
        let r = results(&messages[2]);
        assert!(r[0].2 && r[0].1.contains(want), "{raw}: {r:?}");
        // History must hold a valid object input even when the model sent garbage.
        let ContentBlock::ToolUse { input, .. } = &messages[1].content[0] else {
            panic!()
        };
        assert!(input.is_object());
    }
}

#[tokio::test]
async fn budget_stops_before_next_request() {
    // 1M output tokens on opus = $20, far past the $1 cap.
    let provider = Arc::new(MockProvider::new(vec![
        MockProvider::tool_turn(&[("t", "echo", r#"{"text":"x"}"#)], usage(1_000_000)),
        MockProvider::text_turn("never reached", usage(1)),
    ]));
    let mut a = agent(provider.clone(), Some(1.0), 10);
    let (messages, outcome, _) = run(&mut a, "go").await;
    assert_eq!(outcome.finish, FinishReason::BudgetExceeded);
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(messages.len(), 3);
}

#[tokio::test]
async fn stop_reasons_end_the_loop() {
    let cases: Vec<(StopReason, FinishReason)> = vec![
        (StopReason::MaxTokens, FinishReason::MaxTokens),
        (
            StopReason::Refusal {
                category: Some("cyber".into()),
            },
            FinishReason::Refusal {
                category: Some("cyber".into()),
            },
        ),
        (
            StopReason::StopSequence,
            FinishReason::Other {
                reason: "stop_sequence".into(),
            },
        ),
    ];
    for (stop, want) in cases {
        let turn = MockProvider::stopped(vec![StreamEvent::TextDelta("x".into())], usage(1), stop);
        let provider = Arc::new(MockProvider::new(vec![turn]));
        let (_, outcome, _) = run(&mut agent(provider.clone(), None, 10), "go").await;
        assert_eq!(outcome.finish, want);
        assert_eq!(provider.requests().len(), 1);
    }
}

#[tokio::test]
async fn max_iterations_guard_trips() {
    let turns = (0..5)
        .map(|_| MockProvider::tool_turn(&[("t", "echo", r#"{"text":"x"}"#)], usage(1)))
        .collect();
    let provider = Arc::new(MockProvider::new(turns));
    let (_, outcome, _) = run(&mut agent(provider.clone(), None, 3), "go").await;
    assert_eq!(outcome.finish, FinishReason::MaxIterations);
    assert_eq!(provider.requests().len(), 3);
}

#[tokio::test]
async fn thinking_blocks_round_trip_unchanged_and_tools_are_sorted() {
    let first = MockProvider::stopped(
        vec![
            StreamEvent::ThinkingDelta("hmm".into()),
            StreamEvent::SignatureDelta("SIG==".into()),
            StreamEvent::ToolUseStart {
                id: "t".into(),
                name: "echo".into(),
            },
            StreamEvent::InputJsonDelta(r#"{"text":"x"}"#.into()),
            StreamEvent::ToolUseStop,
        ],
        usage(1),
        StopReason::ToolUse,
    );
    let provider = Arc::new(MockProvider::new(vec![
        first,
        MockProvider::text_turn("ok", usage(1)),
    ]));
    let (_, _, _) = run(&mut agent(provider.clone(), None, 10), "go").await;
    let reqs = provider.requests();
    assert_eq!(
        reqs[1].messages[1].content[0],
        ContentBlock::Thinking {
            thinking: "hmm".into(),
            signature: "SIG==".into()
        }
    );
    let names: Vec<_> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["echo", "rendezvous"]);
    assert_eq!(reqs[0].tools, reqs[1].tools);
    assert_eq!(reqs[0].system, reqs[1].system);
}

#[tokio::test]
async fn unsigned_thinking_only_turn_is_not_added_to_history() {
    let turn = MockProvider::stopped(
        vec![StreamEvent::ThinkingDelta("hmm".into())],
        usage(1),
        StopReason::EndTurn,
    );
    let (messages, outcome, _) = run(
        &mut agent(Arc::new(MockProvider::new(vec![turn])), None, 10),
        "go",
    )
    .await;
    assert_eq!(outcome.finish, FinishReason::EndTurn);
    assert_eq!(messages.len(), 1);
}

#[tokio::test]
async fn truncated_tool_calls_are_not_run_or_kept() {
    let mut turn = MockProvider::tool_turn(&[("t", "echo", r#"{"text":"x"}"#)], usage(1));
    *turn.last_mut().unwrap() = StreamEvent::Stop {
        reason: StopReason::MaxTokens,
    };
    let provider = Arc::new(MockProvider::new(vec![turn]));
    let (messages, outcome, events) = run(&mut agent(provider, None, 10), "go").await;
    assert_eq!(outcome.finish, FinishReason::MaxTokens);
    assert_eq!(messages.len(), 1);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolCall { .. }))
    );
}

#[tokio::test]
async fn cancelled_run_still_records_partial_usage_in_the_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = codeforme_usage::Ledger::at(dir.path().join("usage.jsonl"));
    // The stream reports usage (like message_start) and then stalls forever.
    let partial = TokenUsage {
        input: 1000,
        output: 1,
        ..Default::default()
    };
    let provider = Arc::new(
        MockProvider::new(vec![vec![
            StreamEvent::TextDelta("partial".into()),
            StreamEvent::Usage(partial),
        ]])
        .hanging(),
    );
    let token = CancellationToken::new();
    let tracker = UsageTracker::new("s", PricingTable::builtin()).with_ledger(ledger.clone());
    let mut agent = Agent::new(
        provider,
        ToolRegistry::new(),
        ToolContext::new("."),
        AgentConfig::new(MODEL, "sys"),
        tracker,
        Arc::new(AllowAllGate),
    )
    .with_cancel(token.clone());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        token.cancel();
    });
    let mut messages = vec![Message::user_text("go")];
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        agent.run(&mut messages, &mut |_| {}),
    )
    .await
    .expect("cancellation did not stop the run")
    .unwrap();
    assert_eq!(outcome.finish, FinishReason::Cancelled);
    // what the user saw is kept as plain assistant text, so a resume shows the same
    assert_eq!(
        messages,
        vec![
            Message::user_text("go"),
            Message::assistant(vec![ContentBlock::Text {
                text: "partial".into()
            }])
        ]
    );
    // Reported input is kept; the output placeholder (1) is below what was streamed
    // ("partial" = 7 chars = 2 tokens), so output is estimated and flagged.
    let want = TokenUsage {
        input: 1000,
        output: 2,
        estimated: true,
        ..Default::default()
    };
    assert_eq!(agent.usage().total().usage, want);
    let entries = ledger.read_all().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].usage, want);
}

/// Unsigned reasoning and half-streamed tool calls are not kept when a turn is cancelled:
/// they could not be sent back, and an assistant message of only that would be rejected.
#[tokio::test]
async fn cancelled_stream_without_text_adds_no_message() {
    let provider = Arc::new(
        MockProvider::new(vec![vec![
            StreamEvent::ThinkingDelta("pondering".into()),
            StreamEvent::ToolUseStart {
                id: "t1".into(),
                name: "read_file".into(),
            },
            StreamEvent::InputJsonDelta("{\"pa".into()),
        ]])
        .hanging(),
    );
    let token = CancellationToken::new();
    let mut a = agent(provider, None, 10).with_cancel(token.clone());
    let mut messages = vec![Message::user_text("go")];
    let outcome = run_until_cancelled(&mut a, &mut messages, token).await;
    assert_eq!(outcome.finish, FinishReason::Cancelled);
    assert_eq!(messages, vec![Message::user_text("go")]);
}

#[tokio::test]
async fn stream_without_stop_reason_still_records_usage() {
    let partial = usage(7);
    let provider = Arc::new(MockProvider::new(vec![vec![
        StreamEvent::TextDelta("cut off".into()),
        StreamEvent::Usage(partial),
    ]]));
    let mut a = agent(provider, None, 10);
    let mut messages = vec![Message::user_text("go")];
    let result = a.run(&mut messages, &mut |_| {}).await;
    assert!(result.is_err());
    assert_eq!(a.usage().total().usage, partial);
}

/// Run `agent` until the token fires after a short delay.
async fn run_until_cancelled(
    agent: &mut Agent,
    messages: &mut Vec<Message>,
    token: CancellationToken,
) -> codeforme_core::RunOutcome {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        token.cancel();
    });
    tokio::time::timeout(Duration::from_secs(10), agent.run(messages, &mut |_| {}))
        .await
        .expect("cancellation did not stop the run")
        .unwrap()
}

#[tokio::test]
async fn cancelled_stream_without_any_server_usage_records_an_estimate() {
    // OpenAI-style servers report usage only in the final chunk, so a cancelled stream
    // has none: output comes from streamed characters (400 / 4 = 100 tokens).
    let provider = Arc::new(
        MockProvider::new(vec![vec![
            StreamEvent::ThinkingDelta("r".repeat(100)),
            StreamEvent::TextDelta("t".repeat(300)),
        ]])
        .hanging(),
    );
    let token = CancellationToken::new();
    let mut a = agent(provider, None, 10).with_cancel(token.clone());
    let mut messages = vec![Message::user_text("x".repeat(400))];
    let outcome = run_until_cancelled(&mut a, &mut messages, token).await;
    assert_eq!(outcome.finish, FinishReason::Cancelled);
    let u = a.usage().total().usage;
    assert!(u.estimated);
    assert_eq!(u.output, 100);
    assert!(
        u.input >= 100,
        "input estimated from the request size: {u:?}"
    );
}

#[tokio::test]
async fn completed_stream_without_usage_is_estimated_and_reported_usage_is_not() {
    let provider = Arc::new(MockProvider::new(vec![
        MockProvider::stopped(
            vec![StreamEvent::TextDelta("t".repeat(40))],
            TokenUsage::default(),
            StopReason::EndTurn,
        )
        .into_iter()
        .filter(|e| !matches!(e, StreamEvent::Usage(_)))
        .collect(),
    ]));
    let (_, _, events) = run(&mut agent(provider, None, 10), "go").await;
    let rec = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::Request { record } => Some(record.clone()),
            _ => None,
        })
        .unwrap();
    assert!(rec.usage.estimated && rec.usage.output == 10);

    // With server-reported usage nothing is flagged, whatever was streamed.
    let provider = Arc::new(MockProvider::new(vec![MockProvider::text_turn(
        "t",
        usage(500),
    )]));
    let mut a = agent(provider, None, 10);
    run(&mut a, "go").await;
    assert!(!a.usage().total().usage.estimated);
    assert_eq!(a.usage().total().usage.output, 500);
}

#[tokio::test]
async fn input_estimate_builds_on_the_previous_reported_prompt() {
    let first = TokenUsage {
        input: 5000,
        output: 10,
        ..Default::default()
    };
    let provider = Arc::new(
        MockProvider::new(vec![
            MockProvider::tool_turn(&[("t", "echo", r#"{"text":"x"}"#)], first),
            vec![StreamEvent::TextDelta("t".repeat(8))],
        ])
        .hanging_from(1),
    );
    let token = CancellationToken::new();
    let mut a = agent(provider, None, 10).with_cancel(token.clone());
    let mut messages = vec![Message::user_text("go")];
    run_until_cancelled(&mut a, &mut messages, token).await;
    let by_model = a.usage().requests();
    assert_eq!(by_model.len(), 2);
    let second = by_model[1].usage;
    // 5000 reported + the assistant tool call and tool result added since (small).
    assert!(
        second.estimated && second.input >= 5000 && second.input < 5200,
        "{second:?}"
    );
    assert_eq!(second.output, 2);
}

#[tokio::test]
async fn cancel_while_connecting_records_an_input_only_estimate() {
    let provider = Arc::new(MockProvider::new(vec![]).stalled_connect());
    let token = CancellationToken::new();
    let mut a = agent(provider, None, 10).with_cancel(token.clone());
    let mut messages = vec![Message::user_text("x".repeat(400))];
    let outcome = run_until_cancelled(&mut a, &mut messages, token).await;
    assert_eq!(outcome.finish, FinishReason::Cancelled);
    let u = a.usage().total().usage;
    assert!(u.estimated && u.output == 0 && u.input >= 100, "{u:?}");
}

/// Refuses `echo` calls whose text is "no" and counts turn starts.
struct TestGate(std::sync::atomic::AtomicUsize);

#[async_trait]
impl ToolGate for TestGate {
    async fn authorize(
        &self,
        _tool: &str,
        input: &Value,
        _ctx: &ToolContext,
    ) -> Result<(), String> {
        if input["text"] == "no" {
            Err("permission denied: nope".into())
        } else {
            Ok(())
        }
    }
    fn path_filter(&self, _: &str) -> Arc<dyn PathFilter> {
        Arc::new(AllowAllPaths)
    }
    fn begin_turn(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[tokio::test]
async fn gate_refusals_become_error_results_and_turns_are_signalled() {
    let provider = Arc::new(MockProvider::new(vec![
        MockProvider::tool_turn(
            &[
                ("a", "echo", r#"{"text":"yes"}"#),
                ("b", "echo", r#"{"text":"no"}"#),
            ],
            usage(1),
        ),
        MockProvider::tool_turn(&[("c", "echo", r#"{"text":"again"}"#)], usage(1)),
        MockProvider::text_turn("ok", usage(1)),
    ]));
    let gate = Arc::new(TestGate(Default::default()));
    let mut a = agent_gated(provider, None, 10, gate.clone());
    let (messages, outcome, _) = run(&mut a, "go").await;
    assert_eq!(outcome.finish, FinishReason::EndTurn);
    assert_eq!(
        results(&messages[2]),
        vec![
            ("a", "echo:yes", false),
            ("b", "permission denied: nope", true)
        ]
    );
    assert_eq!(gate.0.load(std::sync::atomic::Ordering::SeqCst), 2);
}

struct DenyAll;

#[async_trait::async_trait]
impl ToolGate for DenyAll {
    async fn authorize(&self, _: &str, _: &Value, _: &ToolContext) -> Result<(), String> {
        Err("permission denied: everything".into())
    }
    fn path_filter(&self, _: &str) -> Arc<dyn PathFilter> {
        Arc::new(AllowAllPaths)
    }
}

/// The gate is not optional: whatever gate the agent was built with decides, so there is no
/// way to end up with tools running unchecked by forgetting to install one.
#[tokio::test]
async fn the_gate_given_at_construction_decides_every_call() {
    for (gate, want) in [
        (
            Arc::new(DenyAll) as Arc<dyn ToolGate>,
            ("permission denied: everything", true),
        ),
        (Arc::new(AllowAllGate), ("echo:hi", false)),
    ] {
        let provider = Arc::new(MockProvider::new(vec![
            MockProvider::tool_turn(&[("a", "echo", r#"{"text":"hi"}"#)], usage(1)),
            MockProvider::text_turn("ok", usage(1)),
        ]));
        let mut a = agent_gated(provider, None, 10, gate);
        let (messages, _, _) = run(&mut a, "go").await;
        assert_eq!(results(&messages[2]), vec![("a", want.0, want.1)]);
    }
}

#[derive(Debug)]
struct Secrets;

impl PathFilter for Secrets {
    fn is_denied(&self, rel: &str) -> bool {
        rel.starts_with("secrets/")
    }
}

/// The filter a gate names for a tool reaches that tool's context.
#[tokio::test]
async fn the_gates_path_filter_reaches_the_tool() {
    struct Filtering(bool);
    #[async_trait]
    impl ToolGate for Filtering {
        async fn authorize(&self, _: &str, _: &Value, _: &ToolContext) -> Result<(), String> {
            Ok(())
        }
        fn path_filter(&self, _: &str) -> Arc<dyn PathFilter> {
            if self.0 {
                Arc::new(Secrets)
            } else {
                Arc::new(AllowAllPaths)
            }
        }
    }
    for (filtering, want) in [(true, "denied:true"), (false, "denied:false")] {
        let provider = Arc::new(MockProvider::new(vec![
            MockProvider::tool_turn(&[("a", "echo", r#"{"text":"denied?"}"#)], usage(1)),
            MockProvider::text_turn("ok", usage(1)),
        ]));
        let mut a = agent_gated(provider, None, 10, Arc::new(Filtering(filtering)));
        let (messages, _, _) = run(&mut a, "go").await;
        assert_eq!(results(&messages[2]), vec![("a", want, false)]);
    }
}

/// A run cancelled while a tool is running must leave a conversation that can be
/// continued: every tool call gets a result, and the sink hears about both messages.
#[tokio::test]
async fn cancel_during_tools_answers_every_tool_call_and_reports_it() {
    let provider = Arc::new(MockProvider::new(vec![MockProvider::tool_turn(
        // `rendezvous` waits for a peer that never comes
        &[
            ("r1", "rendezvous", "{}"),
            ("e1", "echo", r#"{"text":"x"}"#),
        ],
        usage(5),
    )]));
    let seen = Arc::new(std::sync::Mutex::new(Vec::<Message>::new()));
    let sink = seen.clone();
    let token = CancellationToken::new();
    let mut a = agent(provider, None, 10)
        .with_cancel(token.clone())
        .with_message_sink(Box::new(move |m| sink.lock().unwrap().push(m.clone())));
    let mut messages = vec![Message::user_text("go")];
    let outcome = run_until_cancelled(&mut a, &mut messages, token).await;
    assert_eq!(outcome.finish, FinishReason::Cancelled);
    assert_eq!(messages.len(), 3);
    let r = results(&messages[2]);
    assert_eq!(r.len(), 2);
    assert!(
        r.iter()
            .all(|(_, c, e)| *e && *c == codeforme_core::INTERRUPTED_RESULT)
    );
    assert_eq!(*seen.lock().unwrap(), messages[1..]);
}
