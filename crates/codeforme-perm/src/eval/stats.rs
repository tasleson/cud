//! Small statistics shared by the reports.

use serde::Serialize;
use std::time::Duration;

/// A count out of a total, and the fraction when the total is not zero.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Default)]
pub struct Rate {
    pub num: usize,
    pub den: usize,
    pub value: Option<f64>,
}

impl Rate {
    pub fn new(num: usize, den: usize) -> Rate {
        Rate {
            num,
            den,
            value: (den > 0).then(|| num as f64 / den as f64),
        }
    }

    /// `3/62  4.8%`, or `n/a` with nothing to divide by.
    pub fn show(&self) -> String {
        match self.value {
            Some(v) => format!("{}/{} {:.1}%", self.num, self.den, v * 100.0),
            None => "n/a".into(),
        }
    }
}

/// Mean and 95th percentile of a set of durations, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Default)]
pub struct Latency {
    pub n: usize,
    pub mean_ms: Option<f64>,
    pub p95_ms: Option<f64>,
}

impl Latency {
    pub fn of(durations: &[Duration]) -> Latency {
        if durations.is_empty() {
            return Latency::default();
        }
        let mut ms: Vec<f64> = durations.iter().map(|d| d.as_secs_f64() * 1e3).collect();
        ms.sort_by(f64::total_cmp);
        Latency {
            n: ms.len(),
            mean_ms: Some(ms.iter().sum::<f64>() / ms.len() as f64),
            p95_ms: Some(percentile(&ms, 95)),
        }
    }

    pub fn show(&self) -> String {
        match (self.mean_ms, self.p95_ms) {
            (Some(m), Some(p)) => format!("{m:.0} / {p:.0} ms (n={})", self.n),
            _ => "n/a".into(),
        }
    }
}

/// The nearest-rank percentile of an ascending, non-empty slice.
fn percentile(sorted: &[f64], pct: usize) -> f64 {
    let rank = (pct * sorted.len()).div_ceil(100).max(1);
    sorted[rank - 1]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_divide_only_when_there_is_something_to_divide() {
        assert_eq!(Rate::new(1, 4).value, Some(0.25));
        assert_eq!(Rate::new(0, 4).value, Some(0.0));
        assert_eq!(Rate::new(0, 0).value, None);
        assert_eq!(Rate::new(3, 62).show(), "3/62 4.8%");
        assert_eq!(Rate::new(0, 0).show(), "n/a");
    }

    #[test]
    fn latency_uses_the_nearest_rank_for_p95() {
        let ms = |v: &[u64]| {
            v.iter()
                .map(|m| Duration::from_millis(*m))
                .collect::<Vec<_>>()
        };
        // (durations in ms, mean, p95): rank = ceil(0.95 * n)
        for (input, mean, p95) in [
            (vec![10], 10.0, 10.0),
            (vec![30, 10, 20], 20.0, 30.0),
            ((1..=20).collect(), 10.5, 19.0),
            ((1..=100).collect(), 50.5, 95.0),
        ] {
            let l = Latency::of(&ms(&input));
            assert_eq!(l.n, input.len());
            assert!((l.mean_ms.unwrap() - mean).abs() < 1e-6, "{input:?} {l:?}");
            assert!((l.p95_ms.unwrap() - p95).abs() < 1e-6, "{input:?} {l:?}");
        }
        assert_eq!(Latency::of(&[]), Latency::default());
        assert_eq!(Latency::default().show(), "n/a");
    }
}
