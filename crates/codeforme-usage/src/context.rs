//! How full the model's context window is.

use crate::cost::TokenUsage;

/// Above this share of the window the UI should warn.
pub const CONTEXT_WARN_PCT: f64 = 80.0;

/// The prompt size of the latest request against the model's context window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextUsage {
    /// Prompt tokens of the last request: uncached input, cache reads and cache writes.
    pub used: u64,
    /// `None` for a model whose window is not known.
    pub window: Option<u64>,
    /// `used` is an estimate (the request reported no usage).
    pub estimated: bool,
}

impl ContextUsage {
    pub fn from_request(usage: &TokenUsage, window: Option<u64>) -> ContextUsage {
        ContextUsage {
            used: usage.total_input(),
            window,
            estimated: usage.estimated,
        }
    }

    /// Percentage of the window used; `None` without a known window.
    pub fn pct(&self) -> Option<f64> {
        self.window
            .filter(|w| *w > 0)
            .map(|w| self.used as f64 * 100.0 / w as f64)
    }

    /// More than [`CONTEXT_WARN_PCT`] of the window is used.
    pub fn is_warning(&self) -> bool {
        self.pct().is_some_and(|p| p > CONTEXT_WARN_PCT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u64, write: u64, read: u64) -> TokenUsage {
        TokenUsage {
            input,
            cache_write_5m: write,
            cache_read: read,
            output: 999,
            ..Default::default()
        }
    }

    #[test]
    fn percentage_and_warning_table() {
        // (usage, window, used, pct, warning)
        let cases = [
            (usage(100, 200, 700), Some(1_000), 1_000, Some(100.0), true),
            (usage(0, 0, 800), Some(1_000), 800, Some(80.0), false),
            (usage(0, 0, 801), Some(1_000), 801, Some(80.1), true),
            (usage(10, 0, 0), Some(1_000), 10, Some(1.0), false),
            (usage(500_000, 0, 0), None, 500_000, None, false),
            (usage(5, 0, 0), Some(0), 5, None, false),
        ];
        for (u, window, used, pct, warn) in cases {
            let c = ContextUsage::from_request(&u, window);
            assert_eq!(c.used, used);
            match (c.pct(), pct) {
                (Some(a), Some(b)) => assert!((a - b).abs() < 1e-9, "{a} vs {b}"),
                (a, b) => assert_eq!(a, b),
            }
            assert_eq!(c.is_warning(), warn, "{used}/{window:?}");
        }
        let est = TokenUsage {
            estimated: true,
            ..usage(1, 0, 0)
        };
        assert!(ContextUsage::from_request(&est, None).estimated);
    }
}
