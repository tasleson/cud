//! Token and cost accounting.
//!
//! Money is integer picodollars ([`Cost`]), never accumulated as floats.
//! Prices are data ([`PricingTable`]); unknown models have no cost.

mod cost;
mod ledger;
mod pricing;
mod tracker;

pub use cost::{Cost, TokenUsage};
pub use ledger::{Ledger, LedgerEntry, LedgerError, Totals, default_data_dir, today};
pub use pricing::{ModelPrice, PricingError, PricingTable};
pub use tracker::{ModelTotals, RequestRecord, UsageTracker};
