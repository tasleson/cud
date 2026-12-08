//! Pricing table: data, not code. Built-ins come from `pricing.toml`.

use crate::cost::{Cost, PICO_PER_TOKEN_PER_USD_MTOK, TokenUsage};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const BUILTIN_PRICING: &str = include_str!("pricing.toml");

/// Cache write multipliers over the input price, in basis points.
const CACHE_WRITE_5M_BPS: u64 = 12_500;
const CACHE_WRITE_1H_BPS: u64 = 20_000;
const BPS: u64 = 10_000;

#[derive(Debug, thiserror::Error)]
pub enum PricingError {
    #[error("invalid pricing table: {0}")]
    Parse(#[from] toml::de::Error),
}

/// USD per million tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    /// Overrides the derived 5 minute cache write price (1.25x input).
    #[serde(default)]
    pub cache_write_5m: Option<f64>,
    /// Overrides the derived 1 hour cache write price (2.0x input).
    #[serde(default)]
    pub cache_write_1h: Option<f64>,
}

fn pico_per_token(usd_per_mtok: f64) -> u64 {
    (usd_per_mtok.max(0.0) * PICO_PER_TOKEN_PER_USD_MTOK).round() as u64
}

impl ModelPrice {
    /// Exact integer cost of `usage`.
    pub fn cost(&self, usage: &TokenUsage) -> Cost {
        let input = pico_per_token(self.input);
        let w5 = self.cache_write_5m.map_or(
            input.saturating_mul(CACHE_WRITE_5M_BPS) / BPS,
            pico_per_token,
        );
        let w1 = self.cache_write_1h.map_or(
            input.saturating_mul(CACHE_WRITE_1H_BPS) / BPS,
            pico_per_token,
        );
        // Saturating: absurd token counts must not wrap around to a tiny cost.
        let parts = [
            usage.input.saturating_mul(input),
            usage.cache_write_5m.saturating_mul(w5),
            usage.cache_write_1h.saturating_mul(w1),
            usage
                .cache_read
                .saturating_mul(pico_per_token(self.cache_read)),
            usage.output.saturating_mul(pico_per_token(self.output)),
        ];
        Cost(parts.into_iter().fold(0u64, u64::saturating_add))
    }
}

/// One `[models."id"]` table of the built-in data: a price plus optional model facts.
#[derive(Debug, Clone, Deserialize)]
struct ModelEntry {
    #[serde(flatten)]
    price: ModelPrice,
    /// Maximum prompt size in tokens.
    #[serde(default)]
    context_window: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PricingFile {
    #[serde(default)]
    models: BTreeMap<String, ModelEntry>,
}

#[derive(Debug, Clone, Default)]
pub struct PricingTable {
    models: BTreeMap<String, ModelPrice>,
    context_windows: BTreeMap<String, u64>,
}

impl PricingTable {
    pub fn builtin() -> PricingTable {
        Self::from_toml(BUILTIN_PRICING).expect("embedded pricing.toml is valid")
    }

    pub fn from_toml(text: &str) -> Result<PricingTable, PricingError> {
        let file: PricingFile = toml::from_str(text)?;
        let mut table = PricingTable::default();
        for (name, entry) in file.models {
            if let Some(w) = entry.context_window {
                table.context_windows.insert(name.clone(), w);
            }
            table.models.insert(name, entry.price);
        }
        Ok(table)
    }

    /// Add or replace context window sizes in tokens (user config overrides). A size of
    /// zero is meaningless and ignored.
    pub fn extend_context_windows(&mut self, windows: impl IntoIterator<Item = (String, u64)>) {
        self.context_windows
            .extend(windows.into_iter().filter(|(_, w)| *w > 0));
    }

    /// The model's context window in tokens, when known.
    pub fn context_window(&self, model: &str) -> Option<u64> {
        self.context_windows.get(model).copied()
    }

    /// Add or replace prices (user config overrides).
    pub fn extend(&mut self, overrides: impl IntoIterator<Item = (String, ModelPrice)>) {
        self.models.extend(overrides);
    }

    pub fn get(&self, model: &str) -> Option<&ModelPrice> {
        self.models.get(model)
    }

    /// `None` when the model has no known price.
    pub fn cost(&self, model: &str, usage: &TokenUsage) -> Option<Cost> {
        self.get(model).map(|p| p.cost(usage))
    }

    pub fn len(&self) -> usize {
        self.models.len()
    }

    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: u64 = 1_000_000;

    fn usage(input: u64, w5: u64, w1: u64, read: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input,
            cache_write_5m: w5,
            cache_write_1h: w1,
            cache_read: read,
            output,
            ..Default::default()
        }
    }

    #[test]
    fn cost_table() {
        // (model, usage, expected micro-dollars)
        let cases = [
            ("claude-opus-5-5", usage(M, 0, 0, 0, 0), 4_000_000),
            ("claude-opus-5-5", usage(0, 0, 0, 0, M), 20_000_000),
            ("claude-opus-5-5", usage(0, 0, 0, M, 0), 200_000),
            ("claude-opus-5-5", usage(0, M, 0, 0, 0), 5_000_000),
            ("claude-opus-5-5", usage(0, 0, M, 0, 0), 8_000_000),
            (
                "claude-opus-5-5",
                usage(1000, 2000, 500, 10_000, 300),
                4000 + 10_000 + 4_000 + 2_000 + 6_000,
            ),
            (
                "claude-sonnet-5-5",
                usage(M, M, M, M, M),
                2_000_000 + 2_500_000 + 4_000_000 + 100_000 + 10_000_000,
            ),
            (
                "claude-haiku-5-5",
                usage(M, 0, 0, M, M),
                100_000 + 10_000 + 500_000,
            ),
            (
                "claude-fable-5-2",
                usage(M, 0, 0, M, M),
                8_000_000 + 200_000 + 40_000_000,
            ),
        ];
        let table = PricingTable::builtin();
        for (model, u, micros) in cases {
            let cost = table.cost(model, &u).unwrap();
            assert_eq!(cost.0, micros * 1_000_000, "{model} {u:?}");
        }
    }

    #[test]
    fn tiny_usage_is_exact_in_picodollars() {
        let table = PricingTable::builtin();
        let cost = table
            .cost("claude-haiku-5-5", &usage(0, 0, 0, 1, 0))
            .unwrap();
        assert_eq!(cost, Cost(10_000));
    }

    #[test]
    fn huge_usage_saturates() {
        let u = usage(u64::MAX, u64::MAX, u64::MAX, u64::MAX, u64::MAX);
        assert_eq!(
            PricingTable::builtin().cost("claude-opus-5-5", &u),
            Some(Cost(u64::MAX))
        );
    }

    #[test]
    fn unknown_model_has_no_cost() {
        assert!(
            PricingTable::builtin()
                .cost("gpt-x", &usage(1, 0, 0, 0, 1))
                .is_none()
        );
    }

    #[test]
    fn builtin_has_only_seeded_models() {
        assert_eq!(PricingTable::builtin().len(), 4);
    }

    #[test]
    fn context_windows_are_builtin_for_claude_and_overridable() {
        let mut t = PricingTable::builtin();
        for m in [
            "claude-opus-5-5",
            "claude-sonnet-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
        ] {
            assert_eq!(t.context_window(m), Some(1_000_000), "{m}");
        }
        assert_eq!(t.context_window("qwen3-coder"), None);
        t.extend_context_windows([
            ("qwen3-coder".to_string(), 262_144),
            ("claude-opus-5-5".to_string(), 200_000),
            ("zero".to_string(), 0),
        ]);
        assert_eq!(t.context_window("qwen3-coder"), Some(262_144));
        assert_eq!(t.context_window("claude-opus-5-5"), Some(200_000));
        assert_eq!(t.context_window("zero"), None);
        // a price override leaves the window alone
        t.extend([(
            "claude-sonnet-5-5".to_string(),
            ModelPrice {
                input: 1.0,
                output: 1.0,
                cache_read: 1.0,
                cache_write_5m: None,
                cache_write_1h: None,
            },
        )]);
        assert_eq!(t.context_window("claude-sonnet-5-5"), Some(1_000_000));
    }

    #[test]
    fn overrides_replace_and_explicit_write_price_wins() {
        let mut t = PricingTable::builtin();
        t.extend([(
            "claude-opus-5-5".to_string(),
            ModelPrice {
                input: 1.0,
                output: 2.0,
                cache_read: 0.5,
                cache_write_5m: Some(3.0),
                cache_write_1h: None,
            },
        )]);
        let p = t.get("claude-opus-5-5").unwrap();
        assert_eq!(p.cost(&usage(0, M, 0, 0, 0)).0, 3_000_000 * 1_000_000);
        assert_eq!(p.cost(&usage(0, 0, M, 0, 0)).0, 2_000_000 * 1_000_000);
    }
}
