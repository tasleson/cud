//! `codeforme run`.

use crate::RunArgs;
use crate::config::{Config, resolve_provider};
use crate::report::run_summary;
use crate::sessions_cmd::{open_store, sessions_dir};
use crate::wiring::{TtyPrompter, WiringOptions, wire};
use anyhow::{Context, Result, anyhow, bail};
use codeforme_core::{
    Agent, AgentConfig, AgentEvent, CancellationToken, FinishReason, Message, ToolContext,
};
use codeforme_perm::{Mode, Prompter, UnavailablePrompter};
use codeforme_providers::anthropic::Effort;
use codeforme_usage::{Cost, Ledger, PricingTable, UsageTracker};
use serde_json::json;
use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Byte-stable on purpose (no dates, paths or other per-run data) so provider-side prompt
/// caching keeps hitting.
const SYSTEM_PROMPT: &str = "You are codeforme, a coding agent running in a terminal, working in the user's workspace. \
Inspect the workspace with tools before answering questions about it. File paths are relative to the workspace root. \
Be concise and accurate.

Tools, and when to prefer each:
- grep: search file contents with a regex. Use it instead of grep in bash.
- glob: find files by name pattern. Use it instead of find or ls in bash.
- list_dir and read_file: look at directories and files. read_file takes offset and limit, and from_end to read the tail.
- edit: change an existing file by exact string replacement. Read the file first, and include enough surrounding text \
that old_string is unique. Prefer edit over write for existing files.
- multi_edit: several edits to one file, applied atomically.
- apply_patch: apply a unified diff, best for coordinated changes across files.
- write: create a new file or replace a whole file.
- diff: compare two files, or a file against proposed text.
- git_status, git_diff, git_log, git_blame: read-only repository inspection; use them instead of git in bash.
- bash: builds, tests and commands that have no dedicated tool. It is time-limited and its file changes cannot be undone, \
so never use it for searching or editing.

Working rules:
- Issue independent tool calls together in one message; they run concurrently.
- Never edit a file you have not read. If a tool says the file changed since you read it, read it again.
- If a call is refused with \"permission denied\", do not repeat it; explain what you wanted to do or take another approach.
- Verify your changes (build or run tests) when that is practical, and report what you did briefly.";
const EXIT_NOT_FINISHED: u8 = 2;
/// Conventional exit status for termination by SIGINT.
const EXIT_INTERRUPTED: u8 = 130;

fn session_id() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("{secs:x}-{}", std::process::id())
}

fn finish_notice(finish: &FinishReason) -> Option<String> {
    Some(match finish {
        FinishReason::EndTurn => return None,
        FinishReason::MaxTokens => "stopped: the model hit its output token limit".into(),
        FinishReason::Refusal { category } => format!(
            "the model refused this request (category: {})",
            category.as_deref().unwrap_or("unspecified")
        ),
        FinishReason::BudgetExceeded => "stopped: session budget reached".into(),
        FinishReason::Cancelled => "interrupted".into(),
        FinishReason::MaxIterations => "stopped: maximum number of agent iterations reached".into(),
        FinishReason::Other { reason } => format!("stopped: {reason}"),
    })
}

/// First Ctrl-C cancels the run gracefully (so partial usage is still recorded and
/// reported); a second one exits immediately.
fn spawn_interrupt_handler(cancel: CancellationToken) {
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_err() {
            return;
        }
        cancel.cancel();
        if tokio::signal::ctrl_c().await.is_ok() {
            std::process::exit(i32::from(EXIT_INTERRUPTED));
        }
    });
}

fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_string(),
    }
}

pub async fn run(config: Config, args: RunArgs) -> Result<ExitCode> {
    let effort = match args.effort {
        Some(e) => e,
        None => config.effort()?.unwrap_or(Effort::High),
    };
    let resolved = resolve_provider(&config, args.provider.as_deref(), effort)?;
    let model = args.model.clone().or(resolved.default_model.clone()).ok_or_else(|| {
        anyhow!("no model for provider `{}`: pass --model or set `default_model` in the config file", resolved.name)
    })?;

    let mut pricing = PricingTable::builtin();
    pricing.extend(config.pricing.clone());
    let budget = args.budget.or(config.budget_usd);
    if let Some(b) = budget.filter(|b| !b.is_finite() || *b < 0.0) {
        bail!("budget must be a non-negative number of USD, got {b}");
    }
    let ledger = Ledger::default_location();
    let mut tracker =
        UsageTracker::new(session_id(), pricing).with_budget(budget.map(Cost::from_usd));
    if let Some(l) = ledger.clone() {
        tracker = tracker.with_ledger(l);
    }
    if budget.is_some() && !tracker.has_price(&model) {
        eprintln!(
            "warning: no pricing for `{model}`, so the budget cannot be enforced (add pricing to config)"
        );
    }

    let mut agent_config = AgentConfig::new(&model, SYSTEM_PROMPT);
    if let Some(n) = config.max_iterations {
        agent_config.max_iterations = n;
    }
    // Unset unless asked for: only Anthropic has a built-in default; other servers
    // apply their own limits.
    agent_config.max_tokens = args.max_tokens.or(config.max_tokens);
    let workspace = std::env::current_dir()?;
    let mode = if args.yes {
        Mode::AutoYes
    } else if args.read_only {
        Mode::ReadOnly
    } else {
        Mode::Normal
    };
    let prompter: Arc<dyn Prompter> = if TtyPrompter::available() {
        Arc::new(TtyPrompter)
    } else {
        Arc::new(UnavailablePrompter)
    };
    let sessions = sessions_dir().context("cannot determine the data directory for sessions")?;
    let wiring = wire(WiringOptions {
        workspace_root: &workspace,
        sessions_dir: sessions,
        session_id: tracker.session_id().to_string(),
        prompt: args.prompt.clone(),
        model: model.clone(),
        mode,
        permissions: config.permissions.clone(),
        sandbox: config.sandbox,
        sandbox_write_paths: config.sandbox_write_paths.clone(),
        prompter,
    })?;
    let session_id = tracker.session_id().to_string();
    let cancel = CancellationToken::new();
    spawn_interrupt_handler(cancel.clone());
    let mut agent = Agent::new(
        resolved.provider,
        wiring.registry,
        ToolContext::new(workspace),
        agent_config,
        tracker,
    )
    .with_cancel(cancel)
    .with_gate(wiring.gate);

    let (json_mode, verbose) = (args.json, args.verbose);
    let mut messages = vec![Message::user_text(&args.prompt)];
    let mut wrote_text = false;
    let mut in_thinking = false;
    let mut on_event = |event: AgentEvent| {
        if json_mode {
            if let Ok(line) = serde_json::to_string(&event) {
                println!("{line}");
            }
            return;
        }
        match event {
            AgentEvent::Thinking { text } if verbose => {
                if !in_thinking {
                    eprint!("[thinking] ");
                    in_thinking = true;
                }
                eprint!("{text}");
            }
            AgentEvent::Text { text } => {
                if in_thinking {
                    eprintln!();
                    in_thinking = false;
                }
                wrote_text = true;
                print!("{text}");
                let _ = std::io::stdout().flush();
            }
            AgentEvent::ToolCall { name, input, .. } => {
                if in_thinking {
                    eprintln!();
                    in_thinking = false;
                }
                if wrote_text {
                    println!();
                    wrote_text = false;
                }
                if verbose {
                    eprintln!("[tool] {name} {input}");
                } else {
                    eprintln!("[tool] {name}");
                }
            }
            AgentEvent::ToolResult {
                name,
                is_error,
                content,
                ..
            } if verbose => {
                let tag = if is_error { "error" } else { "ok" };
                eprintln!("[tool result] {name} ({tag}): {}", truncate(&content, 300));
            }
            _ => {}
        }
    };
    let outcome = agent.run(&mut messages, &mut on_event).await;
    if in_thinking && !json_mode {
        // The stream ended mid-reasoning (no text or tool call followed).
        eprintln!();
    }
    if wrote_text && !json_mode {
        println!();
    }
    // Usage is recorded even if the run failed mid-stream, so report it either way.
    let tracker = agent.usage();
    let today = ledger.as_ref().and_then(|l| l.today_total().ok());
    let summary = run_summary(tracker.total(), today.as_ref());
    // Print the summary before surfacing a provider error: the failed request may
    // already have been billed.
    // On error there is no trustworthy request count (a failed request may have
    // reported no usage), so `iterations` is omitted rather than guessed.
    let (finish_json, iterations) = match &outcome {
        Ok(o) => (json!(o.finish), Some(o.iterations)),
        Err(e) => (json!({"type": "error", "message": e.to_string()}), None),
    };
    if json_mode {
        let total = tracker.total();
        let line = json!({
            "type": "summary",
            "finish": finish_json,
            "iterations": iterations,
            "session": tracker.session_id(),
            "model": model,
            "usage": total.usage,
            "estimated": total.usage.estimated,
            "cost_usd": (total.unpriced_requests == 0).then(|| total.cost.as_usd()),
            "unpriced_requests": total.unpriced_requests,
            "today_estimated": today.as_ref().is_some_and(|t| t.usage.estimated),
            "today_cost_usd": today.as_ref().filter(|t| t.unpriced_requests == 0).map(|t| t.cost.as_usd()),
        });
        println!("{line}");
    } else {
        eprintln!("{summary}");
    }
    if !json_mode
        && let Ok(store) = open_store()
        && let Some(s) = store.list().into_iter().find(|s| s.meta.id == session_id)
        && s.turns > 0
    {
        eprintln!(
            "{} file{} changed; undo with `codeforme undo` (session {session_id})",
            s.files_changed,
            if s.files_changed == 1 { "" } else { "s" }
        );
    }
    let outcome = outcome?;
    match finish_notice(&outcome.finish) {
        None => Ok(ExitCode::SUCCESS),
        Some(msg) if outcome.finish == FinishReason::Cancelled => {
            eprintln!("{msg}");
            Ok(ExitCode::from(EXIT_INTERRUPTED))
        }
        Some(msg) => {
            eprintln!("{msg}");
            Ok(ExitCode::from(EXIT_NOT_FINISHED))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finish_notice_table() {
        for (finish, want) in [
            (FinishReason::EndTurn, None),
            (
                FinishReason::Refusal {
                    category: Some("cyber".into()),
                },
                Some("category: cyber"),
            ),
            (
                FinishReason::Refusal { category: None },
                Some("unspecified"),
            ),
            (FinishReason::BudgetExceeded, Some("budget")),
            (FinishReason::MaxIterations, Some("iterations")),
            (FinishReason::MaxTokens, Some("token limit")),
            (FinishReason::Cancelled, Some("interrupted")),
        ] {
            let got = finish_notice(&finish);
            match want {
                None => assert!(got.is_none()),
                Some(w) => assert!(got.unwrap().contains(w), "{finish:?}"),
            }
        }
    }

    #[test]
    fn truncate_is_char_safe() {
        assert_eq!(truncate("h\u{e9}llo", 2), "h\u{e9}...");
        assert_eq!(truncate("abc", 5), "abc");
    }
}
