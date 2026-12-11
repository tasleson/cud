//! Human-readable usage reporting.

use codeforme_core::{LlmCheck, VerdictOutcome, VerdictReport, clip};
use codeforme_usage::{ModelTotals, Totals, cost_label, count, count_est, today_label};
use std::fmt::Write;

pub const UNKNOWN_COST_HINT: &str = "cost: unknown (add pricing to config)";

/// Explains the `~` marker on this run's figures (and the usage table's).
pub const ESTIMATE_NOTE: &str = "~ = estimated (about 4 characters per token): a request was interrupted or failed, or the server reported no usage";

/// Explains the `~` marker when only today's total carries it.
pub const TODAY_ESTIMATE_NOTE: &str = "~ = today's total includes estimated records from earlier requests (about 4 characters per token)";

/// Explains the `~` on cache read and hit when the server reported no cached tokens.
pub const CACHE_ESTIMATE_NOTE: &str = "~ cache = estimated from the prompt prefix shared with a recent request; the server reported no cached tokens";

/// Two-line summary of one run, plus today's total when known.
pub fn run_summary(run: &ModelTotals, today: Option<&Totals>) -> String {
    let u = &run.usage;
    let (read, hit) = match u.approx_cache_hit_pct() {
        Some(pct) => (count_est(u.cache_read_est, true), format!("~{pct:.1}%")),
        None => (count(u.cache_read), format!("{:.1}%", u.cache_hit_pct())),
    };
    let mut s = format!(
        "tokens: input {} | cache write {} | cache read {read} | output {} | cache hit {hit}\n",
        count_est(u.input, u.estimated),
        count(u.cache_write()),
        count_est(u.output, u.estimated),
    );
    if run.requests > 0 && run.unpriced_requests >= run.requests {
        s.push_str(UNKNOWN_COST_HINT);
    } else {
        let _ = write!(
            s,
            "cost: {}",
            cost_label(
                run.cost,
                run.unpriced_requests,
                run.requests,
                run.usage.estimated
            )
        );
    }
    // The note is only for a `~` that was actually printed. Run tokens always get one when
    // estimated; today's figure only when it is a price (an unpriced one says so in words).
    let mut today_marked = false;
    if let Some(t) = today {
        let label = today_label(t);
        today_marked = label.starts_with('~');
        let _ = write!(s, " | today: {label}");
    }
    if u.approx_cache_hit_pct().is_some() {
        let _ = write!(s, "\n{CACHE_ESTIMATE_NOTE}");
    }
    if run.usage.estimated {
        let _ = write!(s, "\n{ESTIMATE_NOTE}");
    } else if today_marked {
        let _ = write!(s, "\n{TODAY_ESTIMATE_NOTE}");
    }
    s
}

/// One line about a classifier verdict, for `run`.
pub fn verdict_line(v: &VerdictReport) -> String {
    let what = clip(&v.summary, VERDICT_SUMMARY_CHARS);
    let stage = v.stage.map_or(String::new(), |s| format!("stage {s}: "));
    let reason = clip(&v.reason, VERDICT_REASON_CHARS);
    match v.outcome {
        VerdictOutcome::Allow => format!("[auto] allow {what} ({stage}{reason})"),
        VerdictOutcome::Block => format!("[auto] BLOCK {what} ({stage}{reason})"),
        VerdictOutcome::Error => format!("[auto] could not decide {what}: {reason}"),
        VerdictOutcome::Escalated => format!("[auto] asking you about {what}: {reason}"),
    }
}

/// The line `run` prints when a tool result looked like a prompt injection: short by default,
/// with the score and the model check's outcome under `--verbose`.
pub fn injection_line(
    tool: &str,
    signals: &[String],
    score: u32,
    llm: &LlmCheck,
    verbose: bool,
) -> String {
    let mut line = format!(
        "[probe] {tool}: possible prompt injection ({}); the agent was told to treat it as data",
        signals.join(", ")
    );
    if verbose {
        let check = match llm {
            LlmCheck::NotRun => "not run".to_string(),
            LlmCheck::Confirmed => "confirmed".to_string(),
            LlmCheck::Failed { reason } => format!("failed ({})", clip(reason, 120)),
        };
        line.push_str(&format!(" [score {score}, model check: {check}]"));
    }
    line
}

const VERDICT_SUMMARY_CHARS: usize = 120;
const VERDICT_REASON_CHARS: usize = 200;

/// One row of the `usage` table.
pub fn usage_row(date: &str, model: &str, t: &Totals) -> String {
    format!(
        "{date:<10}  {model:<28} {:>5} {:>12} {:>12} {:>12} {:>10}  {}",
        t.requests,
        count_est(t.usage.input, t.usage.estimated),
        count(t.usage.cache_write()),
        count(t.usage.cache_read),
        count_est(t.usage.output, t.usage.estimated),
        cost_label(t.cost, t.unpriced_requests, t.requests, t.usage.estimated),
    )
}

pub fn usage_header() -> String {
    format!(
        "{:<10}  {:<28} {:>5} {:>12} {:>12} {:>12} {:>10}  {}",
        "date", "model", "reqs", "input", "cache write", "cache read", "output", "cost"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use codeforme_usage::{Cost, TokenUsage};

    #[test]
    fn summary_known_and_unknown_cost() {
        let usage = TokenUsage {
            input: 100,
            cache_read: 900,
            output: 5,
            ..Default::default()
        };
        let known = ModelTotals {
            requests: 1,
            usage,
            cost: Cost(1_500_000_000),
            unpriced_requests: 0,
        };
        let today = Totals {
            requests: 3,
            cost: Cost(2_000_000_000_000),
            ..Default::default()
        };
        let s = run_summary(&known, Some(&today));
        assert!(s.contains("cache hit 90.0%"), "{s}");
        assert!(s.contains("cost: $0.0015 | today: $2.0000"), "{s}");

        let unknown = ModelTotals {
            requests: 2,
            usage,
            cost: Cost::ZERO,
            unpriced_requests: 2,
        };
        let s = run_summary(&unknown, None);
        assert!(s.contains("cost: unknown (add pricing to config)"), "{s}");

        let guessed = ModelTotals {
            usage: TokenUsage {
                input: 1000,
                cache_read_est: 800,
                ..Default::default()
            },
            ..known
        };
        let s = run_summary(&guessed, None);
        assert!(
            s.contains("cache read ~800") && s.contains("cache hit ~80.0%"),
            "{s}"
        );
        assert!(s.contains(CACHE_ESTIMATE_NOTE), "{s}");

        let est = TokenUsage {
            input: 7,
            output: 3,
            estimated: true,
            ..Default::default()
        };
        let run = ModelTotals {
            requests: 1,
            usage: est,
            cost: Cost::ZERO,
            unpriced_requests: 1,
        };
        let s = run_summary(&run, None);
        assert!(
            s.contains("input ~7") && s.contains("output ~3") && s.contains(ESTIMATE_NOTE),
            "{s}"
        );
        let exact = ModelTotals {
            usage: TokenUsage {
                input: 7,
                ..Default::default()
            },
            ..run
        };
        assert!(!run_summary(&exact, None).contains('~'));
    }

    #[test]
    fn summary_marks_and_explains_only_what_it_printed() {
        let run = |estimated| ModelTotals {
            requests: 1,
            usage: TokenUsage {
                input: 100,
                output: 5,
                estimated,
                ..Default::default()
            },
            cost: Cost(1_500_000_000),
            unpriced_requests: 0,
        };
        let today = |estimated, unpriced| Totals {
            requests: 3,
            usage: TokenUsage {
                input: 300,
                estimated,
                ..Default::default()
            },
            cost: Cost(2_000_000_000_000),
            unpriced_requests: if unpriced { 3 } else { 0 },
        };
        // (run estimated, today estimated, today unpriced) -> (fragments, note shown)
        type Case = (
            bool,
            bool,
            bool,
            &'static [&'static str],
            Option<&'static str>,
        );
        let cases: [Case; 6] = [
            (
                false,
                false,
                false,
                &["input 100", "cost: $0.0015 | today: $2.0000"],
                None,
            ),
            (false, false, true, &["today: unknown"], None),
            (
                false,
                true,
                false,
                &["input 100", "cost: $0.0015 | today: ~$2.0000"],
                Some(TODAY_ESTIMATE_NOTE),
            ),
            (
                false,
                true,
                true,
                &[
                    "input 100",
                    "cost: $0.0015 | today: unknown (includes estimates)",
                ],
                None,
            ),
            (
                true,
                false,
                false,
                &["input ~100", "cost: ~$0.0015 | today: $2.0000"],
                Some(ESTIMATE_NOTE),
            ),
            (
                true,
                true,
                false,
                &["input ~100", "cost: ~$0.0015 | today: ~$2.0000"],
                Some(ESTIMATE_NOTE),
            ),
        ];
        for (run_est, today_est, unpriced, fragments, note) in cases {
            let s = run_summary(&run(run_est), Some(&today(today_est, unpriced)));
            for f in fragments {
                assert!(s.contains(f), "missing {f:?} in:\n{s}");
            }
            for n in [ESTIMATE_NOTE, TODAY_ESTIMATE_NOTE] {
                assert_eq!(s.contains(n), note == Some(n), "note {n:?} in:\n{s}");
            }
            // No note without a printed `~`, and never a `~` outside the cases above.
            assert_eq!(s.contains('~'), run_est || note.is_some(), "{s}");
        }
    }
}
