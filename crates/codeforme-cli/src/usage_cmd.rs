//! `codeforme usage`.

use crate::UsageArgs;
use crate::report::{ESTIMATE_NOTE, usage_header, usage_row};
use anyhow::{Context, Result, anyhow};
use codeforme_usage::{Ledger, Totals, today};
use std::fmt::Write;

/// The usage table as text: today's rows, or every day with `all`.
pub fn usage_text(all: bool) -> Result<String> {
    let ledger =
        Ledger::default_location().ok_or_else(|| anyhow!("cannot determine the data directory"))?;
    let rows = ledger
        .totals_by_model()
        .with_context(|| format!("reading {}", ledger.path().display()))?;
    let today = today();
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|((date, _), _)| all || *date == today)
        .collect();
    if rows.is_empty() {
        return Ok(format!(
            "no usage recorded{} (ledger: {})",
            if all { "" } else { " today" },
            ledger.path().display()
        ));
    }
    let mut out = format!("{}\n", usage_header());
    let mut grand = Totals::default();
    for ((date, model), t) in &rows {
        let _ = writeln!(out, "{}", usage_row(date, model, t));
        grand.requests += t.requests;
        grand.usage += t.usage;
        grand.cost += t.cost;
        grand.unpriced_requests += t.unpriced_requests;
    }
    if rows.len() > 1 {
        let _ = writeln!(out, "{}", usage_row("total", "", &grand));
    }
    // Summary, classifier and probe requests are in the rows above; show how much of them they are.
    let kinds = [
        ("of which compaction", ledger.compaction_totals()),
        ("of which classifier", ledger.classifier_totals()),
        ("of which injection probe", ledger.injection_probe_totals()),
    ];
    for (label, days) in kinds {
        let mut part = Totals::default();
        for (_, t) in days
            .with_context(|| format!("reading {}", ledger.path().display()))?
            .into_iter()
            .filter(|(date, _)| all || *date == today)
        {
            part.requests += t.requests;
            part.usage += t.usage;
            part.cost += t.cost;
            part.unpriced_requests += t.unpriced_requests;
        }
        if part.requests > 0 {
            let _ = writeln!(out, "{}", usage_row("", label, &part));
        }
    }
    if grand.usage.estimated {
        let _ = writeln!(out, "{ESTIMATE_NOTE}");
    }
    Ok(out.trim_end().to_string())
}

pub fn usage(args: &UsageArgs) -> Result<()> {
    println!("{}", usage_text(args.all)?);
    Ok(())
}
