//! `codeforme run`.

use crate::RunArgs;
use crate::config::Config;
use crate::report::run_summary;
use crate::sessions_cmd::open_store;
use crate::setup::{Requested, Resume, SessionOptions, prepare};
use crate::wiring::TtyPrompter;
use anyhow::Result;
use codeforme_core::{AgentEvent, CancellationToken, FinishReason, clip, plural};
use codeforme_perm::{Mode, Prompter, UnavailablePrompter};
use serde_json::json;
use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;

const EXIT_NOT_FINISHED: u8 = 2;
/// Conventional exit status for termination by SIGINT.
const EXIT_INTERRUPTED: u8 = 130;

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

pub async fn run(config: Config, args: RunArgs) -> Result<ExitCode> {
    let requested = Requested {
        provider: args.provider.clone(),
        model: args.model.clone(),
        effort: args.effort,
    };
    let resume = Resume::from_flags(args.continue_latest, args.resume.as_deref());
    let prepared = prepare(&config, &requested, &resume)?;
    let model = prepared.choice.model.clone();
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
    let options = SessionOptions {
        budget: args.budget,
        max_tokens: args.max_tokens,
        mode,
        prompter,
    };
    let mut session = prepared.open(&config, &options, &args.prompt)?;
    let session_id = session.id.clone();
    if session.resumed_messages > 0 && !args.json {
        eprintln!(
            "resuming session {session_id} ({} message{})",
            session.resumed_messages,
            plural(session.resumed_messages)
        );
    }
    let cancel = CancellationToken::new();
    spawn_interrupt_handler(cancel.clone());
    session.set_cancel(cancel);
    let ledger = session.ledger.clone();

    let (json_mode, verbose) = (args.json, args.verbose);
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
                eprintln!("[tool result] {name} ({tag}): {}", clip(&content, 300));
            }
            _ => {}
        }
    };
    let outcome = session.run_turn(&args.prompt, &mut on_event).await;
    if let Some(e) = session.take_save_error() {
        eprintln!("warning: {e}");
    }
    if in_thinking && !json_mode {
        // The stream ended mid-reasoning (no text or tool call followed).
        eprintln!();
    }
    if wrote_text && !json_mode {
        println!();
    }
    // Usage is recorded even if the run failed mid-stream, so report it either way.
    let tracker = session.agent.usage();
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
            plural(s.files_changed)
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
}
