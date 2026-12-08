//! Human-readable usage reporting.

use codeforme_usage::{Cost, ModelTotals, Totals};
use std::fmt::Write;

pub const UNKNOWN_COST_HINT: &str = "cost: unknown (add pricing to config)";

fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Explains the `~` marker on this run's figures (and the usage table's).
pub const ESTIMATE_NOTE: &str = "~ = estimated (about 4 characters per token): a request was interrupted or failed, or the server reported no usage";

/// Explains the `~` marker when only today's total carries it.
pub const TODAY_ESTIMATE_NOTE: &str = "~ = today's total includes estimated records from earlier requests (about 4 characters per token)";

/// Shown in place of a today figure that cannot be priced but contains estimates.
const TODAY_UNKNOWN_ESTIMATED: &str = "unknown (includes estimates)";

/// `count` with a `~` prefix for estimated figures.
fn count_est(n: u64, estimated: bool) -> String {
    format!("{}{}", if estimated { "~" } else { "" }, count(n))
}

/// `$x`, with a note when some requests could not be priced; `~` when estimated.
pub fn cost_label(cost: Cost, unpriced: u64, requests: u64, estimated: bool) -> String {
    let tilde = if estimated { "~" } else { "" };
    match (unpriced, requests) {
        (0, _) => format!("{tilde}{cost}"),
        (u, r) if u >= r => "unknown".into(),
        (u, _) => format!("{tilde}{cost} + {u} unpriced"),
    }
}

/// Two-line summary of one run, plus today's total when known.
pub fn run_summary(run: &ModelTotals, today: Option<&Totals>) -> String {
    let u = &run.usage;
    let mut s = format!(
        "tokens: input {} | cache write {} | cache read {} | output {} | cache hit {:.1}%\n",
        count_est(u.input, u.estimated),
        count(u.cache_write()),
        count(u.cache_read),
        count_est(u.output, u.estimated),
        u.cache_hit_pct()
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
        let label = cost_label(t.cost, t.unpriced_requests, t.requests, t.usage.estimated);
        today_marked = label.starts_with('~');
        let label = if t.usage.estimated && label == "unknown" {
            TODAY_UNKNOWN_ESTIMATED.to_string()
        } else {
            label
        };
        let _ = write!(s, " | today: {label}");
    }
    if run.usage.estimated {
        let _ = write!(s, "\n{ESTIMATE_NOTE}");
    } else if today_marked {
        let _ = write!(s, "\n{TODAY_ESTIMATE_NOTE}");
    }
    s
}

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
    use codeforme_usage::TokenUsage;

    #[test]
    fn count_table() {
        for (n, want) in [
            (0, "0"),
            (999, "999"),
            (1000, "1,000"),
            (1234567, "1,234,567"),
        ] {
            assert_eq!(count(n), want);
        }
    }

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
        assert_eq!(cost_label(Cost(1), 1, 3, false), "$0.0000 + 1 unpriced");
        assert_eq!(cost_label(Cost(1), 0, 3, true), "~$0.0000");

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
