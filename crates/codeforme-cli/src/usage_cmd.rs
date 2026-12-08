//! `codeforme usage`.

use crate::UsageArgs;
use crate::report::{ESTIMATE_NOTE, usage_header, usage_row};
use anyhow::{Context, Result, anyhow};
use codeforme_usage::{Ledger, Totals, today};

pub fn usage(args: &UsageArgs) -> Result<()> {
    let ledger =
        Ledger::default_location().ok_or_else(|| anyhow!("cannot determine the data directory"))?;
    let rows = ledger
        .totals_by_model()
        .with_context(|| format!("reading {}", ledger.path().display()))?;
    let today = today();
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|((date, _), _)| args.all || *date == today)
        .collect();
    if rows.is_empty() {
        println!(
            "no usage recorded{} (ledger: {})",
            if args.all { "" } else { " today" },
            ledger.path().display()
        );
        return Ok(());
    }
    println!("{}", usage_header());
    let mut grand = Totals::default();
    for ((date, model), t) in &rows {
        println!("{}", usage_row(date, model, t));
        grand.requests += t.requests;
        grand.usage += t.usage;
        grand.cost += t.cost;
        grand.unpriced_requests += t.unpriced_requests;
    }
    if rows.len() > 1 {
        println!("{}", usage_row("total", "", &grand));
    }
    if grand.usage.estimated {
        println!("{ESTIMATE_NOTE}");
    }
    Ok(())
}
