//! Exact money and token arithmetic.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::iter::Sum;
use std::ops::{Add, AddAssign};

/// Picodollars (1e-12 USD) per USD. Integer money avoids float accumulation error.
const PICO_PER_USD: u64 = 1_000_000_000_000;
/// Picodollars per token for a price of $1/MTok.
pub(crate) const PICO_PER_TOKEN_PER_USD_MTOK: f64 = 1_000_000.0;

/// An amount of money in picodollars.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cost(pub u64);

impl Cost {
    pub const ZERO: Cost = Cost(0);

    /// Convert a (configured) dollar amount; negative or non-finite values become zero.
    pub fn from_usd(usd: f64) -> Cost {
        if !usd.is_finite() || usd <= 0.0 {
            return Cost::ZERO;
        }
        Cost((usd * PICO_PER_USD as f64).round() as u64)
    }

    pub fn as_usd(self) -> f64 {
        self.0 as f64 / PICO_PER_USD as f64
    }
}

impl Add for Cost {
    type Output = Cost;
    fn add(self, rhs: Cost) -> Cost {
        Cost(self.0.saturating_add(rhs.0))
    }
}

impl AddAssign for Cost {
    fn add_assign(&mut self, rhs: Cost) {
        *self = *self + rhs;
    }
}

impl Sum for Cost {
    fn sum<I: Iterator<Item = Cost>>(iter: I) -> Cost {
        iter.fold(Cost::ZERO, |a, b| a + b)
    }
}

impl fmt::Display for Cost {
    /// `$1.2346`, at least 4 and at most 6 decimals (rounded to micro-dollars).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let micros = self.0.saturating_add(500_000) / 1_000_000;
        let (whole, frac) = (micros / 1_000_000, micros % 1_000_000);
        let frac = format!("{frac:06}");
        let trimmed = frac.trim_end_matches('0');
        let digits = if trimmed.len() < 4 {
            &frac[..4]
        } else {
            trimmed
        };
        write!(f, "${whole}.{digits}")
    }
}

/// Token counts for one or more requests.
///
/// `input` is the uncached remainder only; cache reads/writes are separate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub cache_write_5m: u64,
    #[serde(default)]
    pub cache_write_1h: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub output: u64,
    /// Some or all of these counts are estimates (chars/4), not server-reported: the
    /// request was interrupted or failed, or the server sent no usage. Old ledger
    /// records lack the field, which means `false`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub estimated: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl TokenUsage {
    pub fn cache_write(&self) -> u64 {
        self.cache_write_5m.saturating_add(self.cache_write_1h)
    }

    /// All prompt-side tokens.
    pub fn total_input(&self) -> u64 {
        self.input
            .saturating_add(self.cache_write())
            .saturating_add(self.cache_read)
    }

    /// Fraction of prompt tokens served from cache, as a percentage.
    pub fn cache_hit_pct(&self) -> f64 {
        match self.total_input() {
            0 => 0.0,
            total => self.cache_read as f64 * 100.0 / total as f64,
        }
    }

    /// Merge a cumulative snapshot into this one by taking the per-field max.
    ///
    /// Streaming APIs report usage in several events, each cumulative for the
    /// fields it contains.
    pub fn merge_max(&mut self, other: &TokenUsage) {
        self.input = self.input.max(other.input);
        // The cache-write fields are one group (a per-TTL split of a single total), so
        // they are replaced together; a per-field max would double count when the
        // split changes between snapshots. Totals are cumulative, so the larger wins,
        // and the newer snapshot wins a tie.
        if other.cache_write() >= self.cache_write() {
            self.cache_write_5m = other.cache_write_5m;
            self.cache_write_1h = other.cache_write_1h;
        }
        self.cache_read = self.cache_read.max(other.cache_read);
        self.output = self.output.max(other.output);
        self.estimated = self.estimated || other.estimated;
    }
}

impl AddAssign for TokenUsage {
    fn add_assign(&mut self, rhs: TokenUsage) {
        self.input = self.input.saturating_add(rhs.input);
        self.cache_write_5m = self.cache_write_5m.saturating_add(rhs.cache_write_5m);
        self.cache_write_1h = self.cache_write_1h.saturating_add(rhs.cache_write_1h);
        self.cache_read = self.cache_read.saturating_add(rhs.cache_read);
        self.output = self.output.saturating_add(rhs.output);
        self.estimated = self.estimated || rhs.estimated;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_table() {
        for (pico, want) in [
            (0, "$0.0000"),
            (1_000_000_000_000, "$1.0000"),
            (12_345_678_000, "$0.012346"),
            (1_500_000_000, "$0.0015"),
            (4_000_000_000_000 * 3, "$12.0000"),
        ] {
            assert_eq!(Cost(pico).to_string(), want, "{pico}");
        }
    }

    #[test]
    fn from_usd_table() {
        for (usd, want) in [(5.0, 5_000_000_000_000), (0.0, 0), (-1.0, 0), (f64::NAN, 0)] {
            assert_eq!(Cost::from_usd(usd), Cost(want));
        }
    }

    #[test]
    fn cache_hit_pct() {
        let u = TokenUsage {
            input: 10,
            cache_read: 90,
            ..Default::default()
        };
        assert!((u.cache_hit_pct() - 90.0).abs() < 1e-9);
        assert_eq!(TokenUsage::default().cache_hit_pct(), 0.0);
    }

    #[test]
    fn arithmetic_saturates_instead_of_overflowing() {
        let big = TokenUsage {
            input: u64::MAX,
            cache_write_5m: u64::MAX,
            cache_write_1h: 1,
            ..Default::default()
        };
        let mut sum = big;
        sum += big;
        assert_eq!(sum.input, u64::MAX);
        assert_eq!(big.cache_write(), u64::MAX);
        assert_eq!(big.total_input(), u64::MAX);
        assert_eq!(Cost(u64::MAX) + Cost(1), Cost(u64::MAX));
    }

    #[test]
    fn merge_max_takes_fields() {
        let mut a = TokenUsage {
            input: 5,
            output: 1,
            ..Default::default()
        };
        a.merge_max(&TokenUsage {
            output: 9,
            cache_read: 3,
            ..Default::default()
        });
        assert_eq!((a.input, a.output, a.cache_read), (5, 9, 3));
    }

    #[test]
    fn merge_keeps_cache_write_split_atomic() {
        let w = |w5, w1| TokenUsage {
            cache_write_5m: w5,
            cache_write_1h: w1,
            ..Default::default()
        };
        // (current, incoming, expected (5m, 1h))
        for (cur, new, want) in [
            (w(60, 40), w(0, 0), (60, 40)),
            (w(60, 40), w(100, 0), (100, 0)),
            (w(100, 0), w(70, 30), (70, 30)),
            (w(60, 40), w(10, 10), (60, 40)),
            (w(0, 0), w(5, 7), (5, 7)),
        ] {
            let mut a = cur;
            a.merge_max(&new);
            assert_eq!(
                (a.cache_write_5m, a.cache_write_1h),
                want,
                "{cur:?} + {new:?}"
            );
        }
    }
}
