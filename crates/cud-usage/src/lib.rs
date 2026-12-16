//! Token and cost accounting.
//!
//! Money is integer picodollars ([`Cost`]), never accumulated as floats.
//! Prices are data ([`PricingTable`]); unknown models have no cost.

mod context;
mod cost;
mod format;
mod ledger;
mod pricing;
mod tracker;

pub use context::{CONTEXT_WARN_PCT, ContextUsage};
pub use cost::{Cost, TokenUsage};
pub use format::{cost_label, count, count_est, duration_label, today_label};
pub use ledger::{Ledger, LedgerEntry, LedgerError, Totals, default_data_dir, today};
pub use pricing::{ModelPrice, PricingError, PricingTable};
pub use tracker::{ModelTotals, RequestKind, RequestRecord, UsageTracker};
