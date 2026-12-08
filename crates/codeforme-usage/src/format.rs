//! Number and money formatting shared by the CLI report and the TUI status bar.

use crate::cost::Cost;
use crate::ledger::Totals;

/// Shown in place of a today figure that cannot be priced but contains estimates.
const TODAY_UNKNOWN_ESTIMATED: &str = "unknown (includes estimates)";

/// `1234567` as `1,234,567`.
pub fn count(n: u64) -> String {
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

/// `count` with a `~` prefix for estimated figures.
pub fn count_est(n: u64, estimated: bool) -> String {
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

/// Today's total as a cost label (`~` when estimated, in words when it cannot be priced).
pub fn today_label(t: &Totals) -> String {
    let label = cost_label(t.cost, t.unpriced_requests, t.requests, t.usage.estimated);
    if t.usage.estimated && label == "unknown" {
        TODAY_UNKNOWN_ESTIMATED.to_string()
    } else {
        label
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(count_est(1500, true), "~1,500");
    }

    #[test]
    fn cost_label_table() {
        assert_eq!(cost_label(Cost(1), 1, 3, false), "$0.0000 + 1 unpriced");
        assert_eq!(cost_label(Cost(1), 0, 3, true), "~$0.0000");
        assert_eq!(cost_label(Cost(1), 3, 3, true), "unknown");
    }
}
