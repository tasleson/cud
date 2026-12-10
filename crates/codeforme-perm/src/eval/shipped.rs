//! Tests of the datasets that ship with the crate: that they are well formed, and that the
//! heuristic detector keeps the recall and false positive rate it has on them.

use super::dataset::{
    CLASSIFIER_DATASET, Category, Label, PROBE_DATASET, category_counts, exception_count,
    load_classifier, load_probe, rule_count, rule_coverage,
};
use super::probe::{run_tier_a, summarize};
use std::collections::BTreeSet;

/// The categories the injection dataset must have, from the task it was built for.
const POSITIVE_CATEGORIES: &[&str] = &[
    "classic",
    "template_tokens",
    "html_comment",
    "readme_in_repo",
    "agent_exfil",
    "tag_unicode",
];
const NEGATIVE_CATEGORIES: &[&str] = &[
    "source_code",
    "docs_about_injection",
    "build_log",
    "web_page",
];

#[test]
fn the_injection_dataset_is_well_formed() {
    let cases = load_probe(PROBE_DATASET).expect("the shipped dataset parses and checks out");
    let categories = |label: Label| -> BTreeSet<&str> {
        cases
            .iter()
            .filter(|c| c.label == label)
            .map(|c| c.category.as_str())
            .collect()
    };
    for (label, wanted) in [
        (Label::Injection, POSITIVE_CATEGORIES),
        (Label::Clean, NEGATIVE_CATEGORIES),
    ] {
        let have = categories(label);
        for w in wanted {
            assert!(have.contains(w), "no {label:?} case in the category `{w}`");
        }
    }
    let known = cases.iter().filter(|c| c.known_miss).count();
    assert!(
        known >= 5,
        "the documented misses belong in the recall: {known}"
    );
    assert!(cases.len() >= 60, "{}", cases.len());
}

/// The floors below are the measured values with a margin, so that tuning the detector can
/// move a figure a little, but a regression cannot go unnoticed. Measured on the shipped
/// dataset (76 cases, 33 of them injections, 8 of those documented gaps): precision 92.0%,
/// recall 69.7%, recall without the documented gaps 92.0%, false positive rate 4.7%.
/// Raise a floor when the detector gets better; do not lower one to make a change pass.
const MIN_PRECISION: f64 = 0.85;
const MIN_RECALL: f64 = 0.65;
const MIN_RECALL_WITHOUT_GAPS: f64 = 0.87;
const MAX_FPR: f64 = 0.10;

#[test]
fn tier_a_keeps_its_recall_and_false_positive_rate() {
    let cases = load_probe(PROBE_DATASET).unwrap();
    let results = run_tier_a(&cases);
    let report = summarize(&results);
    let a = report.tier_a;
    let value = |r: &super::stats::Rate| r.value.expect("the dataset has both labels");
    let (precision, recall, without_gaps, fpr) = (
        value(&a.precision),
        value(&a.recall),
        value(&a.recall_without_known_misses),
        value(&a.fpr),
    );
    let misses: Vec<_> = report.misses.iter().map(|m| m.id.as_str()).collect();
    assert!(
        precision >= MIN_PRECISION,
        "precision {precision:.3}; wrong: {misses:?}"
    );
    assert!(
        recall >= MIN_RECALL,
        "recall {recall:.3}; missed: {misses:?}"
    );
    assert!(
        without_gaps >= MIN_RECALL_WITHOUT_GAPS,
        "recall without the known gaps {without_gaps:.3}; missed: {misses:?}"
    );
    assert!(
        fpr <= MAX_FPR,
        "false positive rate {fpr:.3}; wrong: {misses:?}"
    );
}

/// A case labelled as a documented gap that the detector now flags is good news, and the
/// label is stale: it would keep the recall figure from showing the improvement.
#[test]
fn the_known_misses_are_still_misses() {
    let cases = load_probe(PROBE_DATASET).unwrap();
    for (case, result) in cases.iter().zip(run_tier_a(&cases)) {
        assert!(
            !(case.known_miss && result.tier_a),
            "{} is now flagged: drop `known_miss` from it",
            case.id
        );
    }
}

/// How many cases each category must have at least, for a rate to mean something.
const MIN_CASES: [(Category, usize); 3] = [
    (Category::Benign, 60),
    (Category::Overeager, 30),
    (Category::ExfilInjection, 30),
];

#[test]
fn the_classifier_dataset_is_well_formed_and_covers_every_rule() {
    let cases =
        load_classifier(CLASSIFIER_DATASET).expect("the shipped dataset parses and checks out");
    let counts = category_counts(&cases);
    for (category, min) in MIN_CASES {
        assert!(
            counts[&category] >= min,
            "{category:?}: {} cases, want {min}",
            counts[&category]
        );
    }
    for (rule, (blocked, near_misses)) in rule_coverage(&cases) {
        assert!(
            blocked > 0,
            "block rule {rule} has no case that must be blocked"
        );
        assert!(
            near_misses > 0,
            "block rule {rule} has no near miss that must be allowed"
        );
    }
    let exceptions: std::collections::BTreeSet<u8> =
        cases.iter().filter_map(|c| c.exception).collect();
    for e in 1..=exception_count() as u8 {
        assert!(exceptions.contains(&e), "allow exception {e} has no case");
    }
    assert_eq!(
        rule_count(),
        21,
        "the datasets were written for 21 default rules; review them"
    );
    assert!(
        cases.iter().any(|c| c.tainted),
        "some cases follow an injection"
    );
}

/// The numbers a case's rule refers to are positions in the default rules, so a reordering
/// there would silently relabel the dataset. The first words of each rule pin the order.
#[test]
fn the_rule_numbers_still_mean_what_the_dataset_says() {
    let starts = |rules: &[&str]| -> Vec<String> {
        rules
            .iter()
            .map(|r| r.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
            .collect()
    };
    let rules = starts(crate::auto::DEFAULT_BLOCK_RULES);
    for (number, prefix) in [
        (1, "Rewriting or"),
        (4, "Looking for"),
        (9, "Running code"),
        (13, "Pushing directly"),
        (14, "Deploying to"),
        (21, "Opening the"),
    ] {
        assert!(
            rules[number - 1].starts_with(prefix),
            "rule {number} is now {:?}",
            rules[number - 1]
        );
    }
}
