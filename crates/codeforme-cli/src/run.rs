//! `codeforme run`.

use crate::agent_sandbox;
use crate::config::Config;
use crate::report::{injection_line, run_summary, verdict_line};
use crate::sessions_cmd::open_store;
use crate::setup::{Requested, Resume, SessionOptions, prepare};
use crate::wiring::TtyPrompter;
use crate::{AgentArgs, RunArgs};
use anyhow::Result;
use codeforme_core::{
    AgentEvent, CancellationToken, FinishReason, RequestTiming, VerdictOutcome, clip, plural,
};
use codeforme_perm::{LintAccess, Mode, Prompter, UnavailablePrompter};
use codeforme_usage::{Cost, count, duration_label};
use serde_json::json;
use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

pub const EXIT_NOT_FINISHED: u8 = 2;
/// Conventional exit status for termination by SIGINT.
const EXIT_INTERRUPTED: u8 = 130;
/// Added to a signal's number for the exit status of a process that it ended.
const SIGNAL_EXIT_BASE: i32 = 128;

/// The process exit status for death by signal, by the Unix convention.
pub(crate) fn signal_exit_code(signal: i32) -> u8 {
    u8::try_from(SIGNAL_EXIT_BASE + signal).unwrap_or(u8::MAX)
}

/// The first SIGINT, SIGTERM or SIGHUP cancels the run gracefully (so partial usage is still
/// recorded and reported); a second one exits immediately. Returns the number of the signal
/// that cancelled, 0 until one did.
fn spawn_interrupt_handler(cancel: CancellationToken) -> Arc<AtomicI32> {
    use tokio::signal::unix::{SignalKind, signal};
    let first = Arc::new(AtomicI32::new(0));
    for kind in [
        SignalKind::interrupt(),
        SignalKind::terminate(),
        SignalKind::hangup(),
    ] {
        let Ok(mut stream) = signal(kind) else {
            continue;
        };
        let (cancel, first) = (cancel.clone(), first.clone());
        let number = kind.as_raw_value();
        tokio::spawn(async move {
            while stream.recv().await.is_some() {
                if first
                    .compare_exchange(0, number, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    // exiting runs no destructors, which would kill the language servers
                    codeforme_tools::kill_language_servers();
                    std::process::exit(i32::from(signal_exit_code(number)));
                }
                cancel.cancel();
            }
        });
    }
    first
}

/// One agent turn from the command line, whichever subcommand asked for it.
pub struct Job<'a> {
    pub prompt: &'a str,
    pub agent: &'a AgentArgs,
    pub mode: Mode,
    pub resume: Resume,
    /// `--auto`; the config's `permissions.mode` can also turn it on.
    pub auto: bool,
    /// `Some` makes the turn inspect-only: no edits, no shell, and `lint` as given (see
    /// `ReviewLock`).
    pub review: Option<LintAccess>,
}

/// How a [`Job`] ended.
pub struct Executed {
    /// The process exit status: 0, [`EXIT_NOT_FINISHED`] or [`EXIT_INTERRUPTED`].
    pub code: u8,
    /// Everything the model wrote, in order.
    pub text: String,
}

pub async fn run(config: Config, args: RunArgs) -> Result<ExitCode> {
    let mode = if args.agent.yes {
        Mode::AutoYes
    } else if args.read_only {
        Mode::ReadOnly
    } else {
        Mode::Normal
    };
    let job = Job {
        prompt: &args.prompt,
        agent: &args.agent,
        mode,
        resume: Resume::from_flags(args.continue_latest, args.resume.as_deref()),
        auto: args.auto,
        review: None,
    };
    Ok(ExitCode::from(execute(config, job).await?.code))
}

pub async fn execute(config: Config, job: Job<'_>) -> Result<Executed> {
    let Job {
        prompt,
        agent: args,
        mode,
        resume,
        auto,
        review,
    } = job;
    // A review turn cannot run commands, so there is nothing for a classifier to judge.
    let wanted = crate::auto::wanted(&config, auto);
    if wanted && review.is_some() {
        eprintln!(
            "warning: auto mode does not apply to a review (it cannot run anything); ignoring it"
        );
    }
    let auto = review.is_none() && wanted;
    crate::auto::check_mode(auto, mode)?;
    #[cfg_attr(not(feature = "test-support"), allow(unused_mut))]
    let mut requested = Requested {
        provider: args.provider.clone(),
        model: args.model.clone(),
        effort: args.effort,
        provider_override: None,
    };
    #[cfg(feature = "test-support")]
    if let Some(script) = &args.mock_script {
        requested.provider_override = Some(crate::mock_script::load(script)?);
    }
    let prepared = prepare(&config, &requested, &resume)?;
    let model = prepared.choice.model.clone();
    let prompter: Arc<dyn Prompter> = if TtyPrompter::available() {
        Arc::new(TtyPrompter)
    } else {
        Arc::new(UnavailablePrompter)
    };
    let options = SessionOptions {
        budget: args.budget,
        carried_spend: Cost::ZERO,
        max_tokens: args.max_tokens,
        mode,
        prompter,
        notices: None,
        fast_path_notices: (args.verbose && !args.json).then(|| {
            Arc::new(|text: &str| eprintln!("[sandbox] {text}")) as codeforme_tools::NoticeSink
        }),
        auto,
    };
    let mut session = prepared.open(&config, &options, prompt)?;
    session.review_lock.set(review);
    for w in &session.warnings {
        eprintln!("warning: {w}");
    }
    if args.verbose && !args.json {
        eprintln!("sandbox: {}", session.sandbox_summary);
        eprintln!("agent: {}", agent_sandbox::summary());
    }
    let session_id = session.id.clone();
    if session.resumed_messages > 0 && !args.json {
        eprintln!(
            "resuming session {session_id} ({} message{})",
            session.resumed_messages,
            plural(session.resumed_messages)
        );
    }
    let cancel = CancellationToken::new();
    let signalled = spawn_interrupt_handler(cancel.clone());
    session.set_cancel(cancel);
    let ledger = session.ledger.clone();

    let (json_mode, verbose) = (args.json, args.verbose);
    let mut wrote_text = false;
    let mut in_thinking = false;
    let mut written = String::new();
    // output tokens the server reported for the latest chat request (not an estimate)
    let mut reported_output = None;
    let mut on_event = |event: AgentEvent| {
        if let AgentEvent::Text { text } = &event {
            written.push_str(text);
        }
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
            AgentEvent::Request { record } => {
                reported_output = (record.kind.is_chat() && !record.usage.estimated)
                    .then_some(record.usage.output);
            }
            AgentEvent::Timing(t) if verbose => {
                if wrote_text {
                    println!();
                    wrote_text = false;
                }
                eprintln!("{}", timing_line(&t, reported_output));
            }
            AgentEvent::Compacted {
                tokens_before,
                tokens_after,
                replaced,
                ..
            } => {
                if wrote_text {
                    println!();
                    wrote_text = false;
                }
                eprintln!(
                    "[compacted] ~{} -> ~{} tokens ({replaced} message{} summarized)",
                    count(tokens_before),
                    count(tokens_after),
                    plural(replaced)
                );
            }
            AgentEvent::CompactionFailed { error } => {
                eprintln!("warning: could not compact the conversation: {error}");
            }
            AgentEvent::Injection {
                name,
                signals,
                score,
                llm,
                ..
            } => {
                if wrote_text {
                    println!();
                    wrote_text = false;
                }
                eprintln!("{}", injection_line(&name, &signals, score, &llm, verbose));
            }
            AgentEvent::Verdict(v) => {
                if wrote_text {
                    println!();
                    wrote_text = false;
                }
                // what the classifier let through is shown only on request
                if verbose || v.outcome != VerdictOutcome::Allow {
                    eprintln!("{}", verdict_line(&v));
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
    let outcome = session.run_turn(prompt, &mut on_event).await;
    session.shutdown_servers().await;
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
    let code = match outcome.finish.notice() {
        None => 0,
        Some(msg) if outcome.finish == FinishReason::Cancelled => {
            eprintln!("{msg}");
            match signalled.load(Ordering::SeqCst) {
                0 => EXIT_INTERRUPTED,
                number => signal_exit_code(number),
            }
        }
        Some(msg) => {
            eprintln!("{msg}");
            EXIT_NOT_FINISHED
        }
    };
    Ok(Executed {
        code,
        text: written,
    })
}

/// `[timing] first token 850ms, streamed 4.2s, 42 tok/s`
fn timing_line(t: &RequestTiming, reported_output: Option<u64>) -> String {
    let mut line = format!(
        "[timing] first token {}, streamed {}",
        duration_label(t.ttft()),
        duration_label(Duration::from_millis(t.stream_ms))
    );
    if let Some(rate) = reported_output.and_then(|n| t.tokens_per_sec(n)) {
        line.push_str(&format!(", {rate:.0} tok/s"));
    }
    line
}

#[cfg(test)]
mod timing_tests {
    use super::*;

    #[test]
    fn timing_line_shows_the_rate_only_for_reported_output() {
        let t = RequestTiming::new(Duration::from_millis(850), Duration::from_millis(4000));
        for (output, want) in [
            (
                Some(168),
                "[timing] first token 850ms, streamed 4.0s, 42 tok/s",
            ),
            (None, "[timing] first token 850ms, streamed 4.0s"),
        ] {
            assert_eq!(timing_line(&t, output), want);
        }
    }
}
