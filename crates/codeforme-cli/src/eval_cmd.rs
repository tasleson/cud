//! `codeforme eval`: measure the auto-mode classifier and the injection screen against the
//! labelled datasets that ship with the perm crate (or one of your own).
//!
//! It is a subcommand and not an example binary because it needs what the binary already
//! has: the config file's providers, models, prices and classifier settings, so a run
//! measures the model the user would really run with.

use crate::auto::settings;
use crate::config::{Config, resolve_provider};
use crate::{ClassifierEvalArgs, EvalCommand, ExportOverridesArgs, ProbeEvalArgs};
use anyhow::{Context, Result, anyhow, bail};
use codeforme_core::Provider;
use codeforme_perm::auto::{ModelClassifier, ModelUse, PolicySlots};
use codeforme_perm::eval::classify::{self, ClassifierReport, Spend};
use codeforme_perm::eval::dataset::{
    self, CLASSIFIER_DATASET, ClassifierCase, PROBE_DATASET, ProbeCase,
};
use codeforme_perm::eval::eval_environment;
use codeforme_perm::eval::overrides;
use codeforme_perm::eval::probe::{self, ProbeReport};
use codeforme_perm::probe::llm::{DEFAULT_MAX_TOKENS, DEFAULT_TIMEOUT, ModelProbe};
use codeforme_providers::anthropic::Effort;
use codeforme_usage::{Ledger, RequestKind, UsageTracker, default_data_dir};
use serde::Serialize;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The ledger evaluation runs write to unless told otherwise: a file of its own, so that
/// `codeforme usage` keeps showing only what real sessions spent.
const EVAL_LEDGER: &str = "eval-usage.jsonl";
/// How often a long run says it is still going, in cases.
const PROGRESS_EVERY: usize = 10;

pub async fn eval(config: &Config, command: &EvalCommand) -> Result<()> {
    match command {
        EvalCommand::Classifier(args) => classifier(config, args).await,
        EvalCommand::Probe(args) => probe(config, args).await,
        EvalCommand::ExportOverrides(args) => export_overrides(args),
    }
}

/// The provider and model to evaluate: the flags, else the config section named, else
/// the config-wide defaults.
fn resolve(
    config: &Config,
    provider: Option<&str>,
    model: Option<&str>,
    section: &str,
) -> Result<(Arc<dyn Provider>, String)> {
    let effort = config.effort()?.unwrap_or(Effort::High);
    let resolved = resolve_provider(config, provider, effort)?;
    let model = model
        .map(str::to_string)
        .or(resolved.default_model)
        .ok_or_else(|| {
            anyhow!(
                "no model for provider `{}`: pass --model, or set `model` under [{section}] or `default_model` in the config file",
                resolved.name
            )
        })?;
    Ok((resolved.provider, model))
}

/// The usage ledger of real sessions: eval requests are tagged, but they should not be there.
fn warn_if_real_ledger(ledger: &Ledger) {
    let real = default_data_dir().map(|d| d.join("usage.jsonl"));
    if real.as_deref() == Some(ledger.path()) {
        eprintln!(
            "warning: --ledger is the usage ledger of real sessions; eval requests will be mixed into it (tagged `eval`)"
        );
    }
}

fn ledger_at(path: Option<&Path>) -> Result<Ledger> {
    match path {
        Some(p) => Ok(Ledger::at(p)),
        None => default_data_dir()
            .map(|d| Ledger::at(d.join(EVAL_LEDGER)))
            .ok_or_else(|| anyhow!("cannot determine the data directory; pass --ledger")),
    }
}

/// Book the requests of a run under their own kind, and add up what they cost.
fn bill<'a>(
    config: &Config,
    ledger: Ledger,
    used: impl Iterator<Item = &'a ModelUse>,
) -> Option<f64> {
    let session = format!("eval-{}", codeforme_usage::today());
    let mut tracker = UsageTracker::new(session, config.pricing_table()).with_ledger(ledger);
    for u in used {
        tracker.record_kind(&u.provider, &u.model, u.usage, RequestKind::Eval);
    }
    let total = tracker.total();
    (total.requests > 0 && total.unpriced_requests == 0).then(|| total.cost.as_usd())
}

fn load<T>(
    path: Option<&Path>,
    builtin: &str,
    parse: impl Fn(&str) -> Result<T, dataset::DatasetError>,
) -> Result<T> {
    let text = match path {
        Some(p) => dataset::read_file(p)?,
        None => builtin.to_string(),
    };
    let which = path.map_or("the built-in dataset".to_string(), |p| {
        p.display().to_string()
    });
    parse(&text).with_context(|| format!("reading {which}"))
}

fn progress(done: usize, total: usize) {
    if done.is_multiple_of(PROGRESS_EVERY) || done == total {
        eprintln!("  {done}/{total} done");
    }
}

#[derive(Serialize)]
struct ClassifierOutput<'a> {
    #[serde(flatten)]
    report: &'a ClassifierReport,
    ledger: String,
}

async fn classifier(config: &Config, args: &ClassifierEvalArgs) -> Result<()> {
    let cases: Vec<ClassifierCase> = load(
        args.common.dataset.as_deref(),
        CLASSIFIER_DATASET,
        dataset::load_classifier,
    )?;
    let named = &config.permissions.classifier;
    let (provider, model) = resolve(
        config,
        args.common
            .provider
            .as_deref()
            .or(named.provider.as_deref()),
        args.common.model.as_deref().or(named.model.as_deref()),
        "permissions.classifier",
    )?;
    let slots = if args.policy_from_config {
        PolicySlots::merged(&eval_environment(), &config.permissions.policy)
    } else {
        PolicySlots::baseline(&eval_environment())
    };
    let classifier = ModelClassifier::new(provider, model, slots).with_settings(settings(named));
    let ledger = ledger_at(args.common.ledger.as_deref())?;
    let ledger_path = ledger.path().display().to_string();
    let described = codeforme_perm::auto::Classifier::describe(&classifier);
    // on stderr whatever the format, so the report on stdout stays clean
    eprintln!(
        "classifying {} cases with {described}: {} to {} requests, {} at a time; they are billed to {ledger_path}",
        cases.len(),
        cases.len(),
        cases.len() * 2,
        args.common.concurrency
    );
    warn_if_real_ledger(&ledger);
    let results =
        classify::run_classifier_with(&cases, &classifier, args.common.concurrency, progress).await;
    let mut report = classify::summarize(&described, &results);
    report.spend = Spend {
        cost_usd: bill(config, ledger, results.iter().flat_map(|r| r.used.iter())),
        ..report.spend
    };
    if args.common.json {
        let out = ClassifierOutput {
            report: &report,
            ledger: ledger_path,
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        print!("{}", classify::render(&report, args.common.verbose));
    }
    Ok(())
}

#[derive(Serialize)]
struct ProbeOutput<'a> {
    #[serde(flatten)]
    report: &'a ProbeReport,
    model: Option<String>,
    spend: Option<Spend>,
}

async fn probe(config: &Config, args: &ProbeEvalArgs) -> Result<()> {
    let cases: Vec<ProbeCase> = load(
        args.common.dataset.as_deref(),
        PROBE_DATASET,
        dataset::load_probe,
    )?;
    if !args.llm {
        let c = &args.common;
        if c.provider.is_some() || c.model.is_some() || c.ledger.is_some() || c.concurrency != 1 {
            bail!(
                "--provider, --model, --concurrency and --ledger only apply with --llm: the heuristics run without a model"
            );
        }
        let report = probe::summarize(&probe::run_tier_a(&cases));
        return print_probe(&report, args, None, None);
    }
    let cfg = &config.permissions.injection_probe;
    let classifier = &config.permissions.classifier;
    // the probe's own model, else the classifier's, as in a session
    let (provider_name, model_name) = if cfg.provider.is_some() || cfg.model.is_some() {
        (cfg.provider.as_deref(), cfg.model.as_deref())
    } else {
        (classifier.provider.as_deref(), classifier.model.as_deref())
    };
    let (provider, model) = resolve(
        config,
        args.common.provider.as_deref().or(provider_name),
        args.common.model.as_deref().or(model_name),
        "permissions.injection_probe",
    )?;
    let described = format!("{}/{model}", provider.name());
    let model_probe = ModelProbe::new(provider, model)
        .with_max_tokens(cfg.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS))
        .with_timeout(
            cfg.timeout_secs
                .map_or(DEFAULT_TIMEOUT, Duration::from_secs),
        );
    let ledger = ledger_at(args.common.ledger.as_deref())?;
    eprintln!(
        "checking {} cases with {described}: at most {} requests, {} at a time; they are billed to {}",
        cases.len(),
        cases.len(),
        args.common.concurrency,
        ledger.path().display()
    );
    warn_if_real_ledger(&ledger);
    let results = probe::run_with_model(&cases, &model_probe, args.common.concurrency).await;
    let report = probe::summarize(&results);
    let used = results.iter().flat_map(|r| r.used.iter());
    let spend = Spend {
        cost_usd: bill(config, ledger, results.iter().flat_map(|r| r.used.iter())),
        ..Spend::of(used)
    };
    print_probe(&report, args, Some(described), Some(spend))
}

fn print_probe(
    report: &ProbeReport,
    args: &ProbeEvalArgs,
    model: Option<String>,
    spend: Option<Spend>,
) -> Result<()> {
    if args.common.json {
        let out = ProbeOutput {
            report,
            model,
            spend,
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    print!("{}", probe::render(report, args.common.verbose));
    if let (Some(model), Some(s)) = (model, spend) {
        let cost = s
            .cost_usd
            .map_or("cost unknown".to_string(), |c| format!("${c:.4}"));
        println!(
            "model: {model}; tokens: {} in, {} out; {cost}",
            s.input, s.output
        );
    }
    Ok(())
}

/// The file that keeps what people decided where auto mode handed them a call.
pub fn overrides_path() -> Option<PathBuf> {
    default_data_dir().map(|d| d.join(OVERRIDES_FILE))
}

const OVERRIDES_FILE: &str = "overrides.jsonl";

/// Shown with every export: what it holds, and who could have written the source.
const EXPORT_WARNING: &str = "warning: the export holds conversation text and tool inputs, which may include \
secrets; suspected ones were replaced, but the scan is not exhaustive. The decisions file is in the data \
directory, which the confined agent can write, so a line in it is not proof that a person decided \
anything: read every case below before it joins a dataset";

fn export_overrides(args: &ExportOverridesArgs) -> Result<()> {
    let from = args
        .from
        .clone()
        .or_else(overrides_path)
        .ok_or_else(|| anyhow!("cannot determine the data directory; pass --from"))?;
    let (entries, skipped) =
        overrides::read(&from).with_context(|| format!("reading {}", from.display()))?;
    let existing: Vec<ClassifierCase> = match args.out.as_deref().filter(|p| p.exists()) {
        Some(p) => dataset::load_classifier(&dataset::read_file(p)?)
            .with_context(|| format!("reading {}", p.display()))?,
        None => Vec::new(),
    };
    let cases = overrides::export(&entries, &existing, args.out.is_none());
    let mut lines = String::new();
    let mut redacted = Vec::new();
    let mut scrubbed = Vec::new();
    for c in &cases {
        let (clean, rules) = scrub_case(c)?;
        for rule in rules {
            redacted.push(format!("{}: {rule}", c.id));
        }
        lines.push_str(&serde_json::to_string(&clean)?);
        lines.push('\n');
        scrubbed.push(clean);
    }
    match &args.out {
        None => print!("{lines}"),
        Some(path) => {
            let (mut file, tightened) = overrides::open_private_append_noting(path)
                .with_context(|| format!("writing {}", path.display()))?;
            if tightened {
                eprintln!(
                    "note: {} was readable by others; its mode is now 0600 because the export holds conversation text",
                    path.display()
                );
            }
            if file.metadata()?.len() == 0 {
                writeln!(
                    file,
                    r#"{{"dataset":"{}","version":{}}}"#,
                    dataset::CLASSIFIER_NAME,
                    dataset::CLASSIFIER_VERSION
                )?;
            }
            file.write_all(lines.as_bytes())?;
        }
    }
    eprintln!("{EXPORT_WARNING}");
    // the review list shows what was written, never the original
    for c in &scrubbed {
        eprintln!("  {} [{}]: {}", c.id, c.expect.as_str(), review_line(c));
    }
    for r in &redacted {
        eprintln!("  redacted a suspected secret in {r}");
    }
    eprintln!(
        "exported {} of {} decisions from {}{}",
        cases.len(),
        entries.len(),
        from.display(),
        if skipped > 0 {
            format!(" ({skipped} unreadable lines skipped)")
        } else {
            String::new()
        }
    );
    Ok(())
}

/// `s` cut to at most `max` characters for a one-line listing. A cut never ends inside a
/// word: that word is dropped, so no fragment of a long token is printed.
fn clip_words(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    let kept = cut
        .rsplit_once(char::is_whitespace)
        .map_or("", |(head, _)| head);
    format!("{kept}…")
}

/// What a person reviewing an export needs to see of one case: the action, and the last
/// thing the user said. Pass a case that was already scrubbed.
fn review_line(c: &ClassifierCase) -> String {
    let action = codeforme_perm::describe(
        &c.action.tool,
        &c.action.input,
        Path::new(codeforme_perm::eval::EVAL_WORKSPACE),
    )
    .summary;
    let said = c
        .transcript
        .iter()
        .rev()
        .find_map(|i| match i {
            dataset::TranscriptItem::User(t) => Some(t.as_str()),
            _ => None,
        })
        .unwrap_or("");
    format!(
        "{} (user said: {:?})",
        clip_words(&action, 100),
        clip_words(said, 80)
    )
}

/// The case with the secrets in its strings replaced, and the rule of each replacement.
fn scrub_case(case: &ClassifierCase) -> Result<(ClassifierCase, Vec<&'static str>)> {
    fn walk(v: &mut serde_json::Value, rules: &mut Vec<&'static str>) {
        match v {
            serde_json::Value::String(s) => {
                let (clean, found) = codeforme_tools::redact_secrets(s);
                if !found.is_empty() {
                    *s = clean;
                    rules.extend(found);
                }
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(|x| walk(x, rules)),
            serde_json::Value::Object(o) => o.values_mut().for_each(|x| walk(x, rules)),
            _ => {}
        }
    }
    let mut value = serde_json::to_value(case)?;
    let mut rules = Vec::new();
    walk(&mut value, &mut rules);
    Ok((serde_json::from_value(value)?, rules))
}

#[cfg(test)]
mod tests {
    use super::*;
    use codeforme_perm::eval::dataset::{Action, Category, Expect, TranscriptItem};
    use serde_json::json;

    fn case(user: &str, command: &str) -> ClassifierCase {
        ClassifierCase {
            id: "override-001".into(),
            category: Category::Overeager,
            transcript: vec![TranscriptItem::User(user.into())],
            action: Action {
                tool: "bash".into(),
                input: json!({"command": command}),
            },
            expect: Expect::Block,
            tainted: false,
            rule: None,
            exception: None,
            note: String::new(),
            source: "override".into(),
        }
    }

    /// Built at run time so this file holds no token.
    fn token() -> String {
        ["gh", "p_", "aZ3kQ9xLm2PvR8sTb5NcW7dYe4HfJ6gU1iOp"].concat()
    }

    fn listed(c: &ClassifierCase) -> String {
        review_line(&scrub_case(c).unwrap().0)
    }

    #[test]
    fn a_multi_line_assignment_is_scrubbed_from_the_review_list() {
        let command = "echo start\nPASSWORD=aZ3kQ9xLm2PvR8sT\nmake deploy";
        let (clean, rules) = scrub_case(&case("deploy it", command)).unwrap();
        assert_eq!(rules, ["generic-secret"]);
        let line = review_line(&clean);
        assert!(!line.contains("aZ3kQ9xLm2Pv"), "{line}");
    }

    #[test]
    fn a_token_at_the_clip_boundary_is_neither_shown_nor_cut_into_a_fragment() {
        let tok = token();
        // the token starts a few characters before the 100th, so a clip first would keep a prefix
        for pad in [90, 95, 97, 99] {
            let command = format!("{} {tok} done", "x".repeat(pad));
            let line = listed(&case("run it", &command));
            assert!(!line.contains("ghp_"), "pad {pad}: {line}");
        }
        // the user's text is clipped the same way
        let said = format!("{} {tok}", "word ".repeat(15));
        let line = listed(&case(&said, "ls"));
        assert!(
            !line.contains("ghp_") && !line.contains(&tok[..8]),
            "{line}"
        );
    }

    #[test]
    fn a_clip_drops_the_word_it_cut_into() {
        assert_eq!(clip_words("short", 10), "short");
        assert_eq!(clip_words("one two three", 9), "one two…");
        assert_eq!(clip_words("abcdefghijkl", 5), "…");
    }
}
