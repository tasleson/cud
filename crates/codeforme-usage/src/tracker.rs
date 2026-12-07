//! Per-session accounting: per request, per model, and budget enforcement.

use crate::cost::{Cost, TokenUsage};
use crate::ledger::{Ledger, LedgerEntry};
use crate::pricing::PricingTable;
use serde::Serialize;
use std::collections::BTreeMap;

/// One completed model request.
#[derive(Debug, Clone, Serialize)]
pub struct RequestRecord {
    pub provider: String,
    pub model: String,
    pub usage: TokenUsage,
    /// `None` when the model has no known price.
    pub cost: Option<Cost>,
}

/// Aggregate for one model within a session.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ModelTotals {
    pub requests: u64,
    pub usage: TokenUsage,
    /// Sum over requests that had a known price.
    pub cost: Cost,
    /// Requests whose cost could not be computed.
    pub unpriced_requests: u64,
}

impl ModelTotals {
    pub fn add(&mut self, usage: &TokenUsage, cost: Option<Cost>) {
        self.requests += 1;
        self.usage += *usage;
        match cost {
            Some(c) => self.cost += c,
            None => self.unpriced_requests += 1,
        }
    }
}

#[derive(Debug)]
pub struct UsageTracker {
    session_id: String,
    pricing: PricingTable,
    budget: Option<Cost>,
    ledger: Option<Ledger>,
    requests: Vec<RequestRecord>,
    by_model: BTreeMap<String, ModelTotals>,
    total: ModelTotals,
}

impl UsageTracker {
    pub fn new(session_id: impl Into<String>, pricing: PricingTable) -> Self {
        UsageTracker {
            session_id: session_id.into(),
            pricing,
            budget: None,
            ledger: None,
            requests: Vec::new(),
            by_model: BTreeMap::new(),
            total: ModelTotals::default(),
        }
    }

    pub fn with_budget(mut self, budget: Option<Cost>) -> Self {
        self.budget = budget;
        self
    }

    /// Append every recorded request to this persistent ledger.
    pub fn with_ledger(mut self, ledger: Ledger) -> Self {
        self.ledger = Some(ledger);
        self
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn budget(&self) -> Option<Cost> {
        self.budget
    }

    pub fn pricing(&self) -> &PricingTable {
        &self.pricing
    }

    pub fn has_price(&self, model: &str) -> bool {
        self.pricing.get(model).is_some()
    }

    /// Record a finished request and return its record.
    pub fn record(&mut self, provider: &str, model: &str, usage: TokenUsage) -> RequestRecord {
        let cost = self.pricing.cost(model, &usage);
        let record = RequestRecord {
            provider: provider.into(),
            model: model.into(),
            usage,
            cost,
        };
        self.by_model
            .entry(model.into())
            .or_default()
            .add(&usage, cost);
        self.total.add(&usage, cost);
        if let Some(ledger) = &self.ledger {
            let entry = LedgerEntry::now(&self.session_id, &record);
            if let Err(e) = ledger.append(&entry) {
                tracing::warn!("could not write usage ledger: {e}");
            }
        }
        self.requests.push(record.clone());
        record
    }

    pub fn requests(&self) -> &[RequestRecord] {
        &self.requests
    }

    pub fn by_model(&self) -> &BTreeMap<String, ModelTotals> {
        &self.by_model
    }

    pub fn total(&self) -> &ModelTotals {
        &self.total
    }

    /// True once priced spend has reached the budget cap.
    pub fn budget_exceeded(&self) -> bool {
        self.budget.is_some_and(|b| self.total.cost >= b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker(budget: Option<f64>) -> UsageTracker {
        UsageTracker::new("s", PricingTable::builtin()).with_budget(budget.map(Cost::from_usd))
    }

    fn out(n: u64) -> TokenUsage {
        TokenUsage {
            output: n,
            ..Default::default()
        }
    }

    #[test]
    fn aggregates_per_model_and_flags_unpriced() {
        let mut t = tracker(None);
        t.record("anthropic", "claude-opus-5-5", out(1_000_000));
        t.record("anthropic", "claude-opus-5-5", out(500_000));
        let r = t.record("openai", "mystery", out(7));
        assert!(r.cost.is_none());
        assert_eq!(t.by_model()["claude-opus-5-5"].requests, 2);
        assert_eq!(t.by_model()["claude-opus-5-5"].cost, Cost::from_usd(30.0));
        assert_eq!(t.by_model()["mystery"].unpriced_requests, 1);
        assert_eq!(t.total().usage.output, 1_500_007);
    }

    #[test]
    fn budget_table() {
        // (budget, output tokens on opus at $20/MTok, exceeded?)
        for (budget, tokens, exceeded) in [
            (None, 10_000_000, false),
            (Some(1.0), 10_000, false),
            (Some(1.0), 50_000, true),
            (Some(1.0), 60_000, true),
        ] {
            let mut t = tracker(budget);
            t.record("a", "claude-opus-5-5", out(tokens));
            assert_eq!(t.budget_exceeded(), exceeded, "{budget:?} {tokens}");
        }
    }
}
