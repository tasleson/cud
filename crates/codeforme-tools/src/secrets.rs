//! Secret detection: a curated set of well-known token formats plus a generic
//! `password = "..."` rule, filtered by entropy and placeholder checks.

use regex::{Regex, RegexSet};
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::LazyLock;

/// A line containing this marker is never reported.
pub(crate) const ALLOW_MARKER: &str = "codeforme:allow-secret";
/// Lines longer than this (minified bundles, data blobs) are only scanned up to here.
const MAX_LINE_BYTES: usize = 10_000;
/// Minimum Shannon entropy (bits per character) for the generic assignment rule. Words and
/// repeated patterns score lower; random tokens score above 3.5.
const GENERIC_MIN_ENTROPY: f64 = 3.0;
/// Entropy floor for formats whose prefix is short enough to occur in ordinary words.
const PREFIX_MIN_ENTROPY: f64 = 3.0;
/// A value whose last this many characters are all the same is a placeholder.
const REPEAT_TAIL_CHARS: usize = 12;
/// Characters of a secret shown at most in the preview.
const PREVIEW_MAX_PREFIX: usize = 4;
/// Case-insensitive substrings that mark a value as a placeholder, not a credential.
const PLACEHOLDERS: &[&str] = &[
    "changeme",
    "change_me",
    "change-me",
    "example",
    "placeholder",
    "your_",
    "your-",
    "yourkey",
    "dummy",
    "redacted",
    "todo",
    "xxxx",
    "****",
    "<",
    ">",
    "${",
    "{{",
    "%s",
    "%(",
    "$(",
];

struct Rule {
    id: &'static str,
    pattern: &'static str,
    /// Capture group holding the secret (0 is the whole match).
    group: usize,
    min_entropy: Option<f64>,
}

const fn rule(id: &'static str, pattern: &'static str) -> Rule {
    Rule {
        id,
        pattern,
        group: 0,
        min_entropy: None,
    }
}

/// In priority order: when matches overlap the earlier rule wins, so the specific
/// formats come before the broad ones.
const RULES: &[Rule] = &[
    rule(
        "aws-access-key-id",
        r"\b(?:AKIA|ASIA|ABIA|ACCA)[A-Z0-9]{16}\b",
    ),
    rule("github-token", r"\bgh[pousr]_[A-Za-z0-9]{36,255}\b"),
    rule(
        "github-fine-grained-token",
        r"\bgithub_pat_[A-Za-z0-9_]{50,255}\b",
    ),
    rule("gitlab-token", r"\bglpat-[A-Za-z0-9_-]{20,}"),
    rule("slack-token", r"\bxox[abeprs]-[A-Za-z0-9-]{10,}"),
    rule("stripe-live-key", r"\b[rs]k_live_[A-Za-z0-9]{20,}\b"),
    rule("google-api-key", r"\bAIza[0-9A-Za-z_-]{35}\b"),
    rule("anthropic-api-key", r"\bsk-ant-[A-Za-z0-9_-]{20,}"),
    Rule {
        min_entropy: Some(PREFIX_MIN_ENTROPY),
        ..rule(
            "openai-api-key",
            r"\bsk-(?:proj-|svcacct-)?[A-Za-z0-9_-]{32,}",
        )
    },
    rule(
        "private-key",
        r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----",
    ),
    rule(
        "jwt",
        r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
    ),
    Rule {
        group: 1,
        min_entropy: Some(GENERIC_MIN_ENTROPY),
        ..rule(
            "generic-secret",
            r#"(?i)(?:password|passwd|secret|token|api[_-]?key|access[_-]?key|auth[_-]?key|private[_-]?key)[\w.-]*["']?\s*[:=]>?\s*["']([^"'\s]{8,})["']"#,
        )
    },
];

struct Compiled {
    set: RegexSet,
    regexes: Vec<Regex>,
}

static COMPILED: LazyLock<Compiled> = LazyLock::new(|| {
    let patterns = RULES.iter().map(|r| r.pattern);
    Compiled {
        set: RegexSet::new(patterns.clone()).expect("secret rule patterns are valid"),
        regexes: patterns
            .map(|p| Regex::new(p).expect("secret rule patterns are valid"))
            .collect(),
    }
});

/// One suspected secret on a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finding {
    pub rule: &'static str,
    /// 1-based line number.
    pub line: usize,
    /// First characters and length only; never the whole secret.
    pub preview: String,
}

/// Shannon entropy of `s` in bits per character.
pub(crate) fn entropy(s: &str) -> f64 {
    let mut counts: BTreeMap<char, usize> = BTreeMap::new();
    for c in s.chars() {
        *counts.entry(c).or_default() += 1;
    }
    let total = s.chars().count() as f64;
    counts
        .values()
        .map(|&n| {
            let p = n as f64 / total;
            -p * p.log2()
        })
        .sum()
}

/// Obvious stand-ins: template variables, "changeme", "xxxx", one repeated character.
fn is_placeholder(value: &str) -> bool {
    let lower = value.to_lowercase();
    // Formats keep their prefix, so judge the tail: `ghp_aaaa...` is as fake as `aaaa...`.
    let tail: Vec<char> = value.chars().rev().take(REPEAT_TAIL_CHARS).collect();
    let repeated = tail.windows(2).all(|w| w[0] == w[1]);
    repeated || value.starts_with('$') || PLACEHOLDERS.iter().any(|p| lower.contains(p))
}

/// `AKIA…` plus the length: enough to recognise the value, not to use it.
fn redact(secret: &str) -> String {
    let len = secret.chars().count();
    let prefix: String = secret
        .chars()
        .take((len / 4).min(PREVIEW_MAX_PREFIX))
        .collect();
    format!("{prefix}… ({len} chars)")
}

fn overlaps(taken: &[Range<usize>], r: &Range<usize>) -> bool {
    taken.iter().any(|t| t.start < r.end && r.start < t.end)
}

/// Findings on one line, without the line number filled in (it is 0).
fn scan_line(line: &str) -> Vec<Finding> {
    if line.contains(ALLOW_MARKER) {
        return Vec::new();
    }
    let mut end = line.len().min(MAX_LINE_BYTES);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    let line = &line[..end];
    let compiled = &*COMPILED;
    let mut taken: Vec<Range<usize>> = Vec::new();
    let mut found = Vec::new();
    for idx in compiled.set.matches(line).iter() {
        let rule = &RULES[idx];
        for caps in compiled.regexes[idx].captures_iter(line) {
            let Some(m) = caps.get(rule.group) else {
                continue;
            };
            let secret = m.as_str();
            let span = m.range();
            if overlaps(&taken, &span)
                || is_placeholder(secret)
                || rule.min_entropy.is_some_and(|min| entropy(secret) < min)
                || (rule.id == "generic-secret" && is_url_without_credentials(secret))
            {
                continue;
            }
            taken.push(span);
            found.push(Finding {
                rule: rule.id,
                line: 0,
                preview: redact(secret),
            });
        }
    }
    found
}

/// Endpoints such as `token_url = "https://..."` are configuration, not credentials.
fn is_url_without_credentials(value: &str) -> bool {
    value
        .split_once("://")
        .is_some_and(|(_, rest)| !rest.split('/').next().unwrap_or("").contains('@'))
}

/// Scan `(line number, text)` pairs, for whole files and for the added lines of a diff.
pub(crate) fn scan_lines<'a>(lines: impl IntoIterator<Item = (usize, &'a str)>) -> Vec<Finding> {
    lines
        .into_iter()
        .flat_map(|(n, text)| {
            scan_line(text)
                .into_iter()
                .map(move |f| Finding { line: n, ..f })
        })
        .collect()
}

/// Scan a whole text.
#[cfg(test)]
pub(crate) fn scan_text(text: &str) -> Vec<Finding> {
    scan_lines(text.lines().enumerate().map(|(i, l)| (i + 1, l)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a test value at runtime so this file never contains a literal token (the
    /// scanner would flag its own source, and push protection would block the commit).
    fn join(parts: &[&str]) -> String {
        parts.concat()
    }

    /// 36 characters with high entropy.
    const BODY36: &str = "aZ3kQ9xLm2PvR8sTb5NcW7dYe4HfJ6gU1iOp";

    fn rules_found(line: &str) -> Vec<&'static str> {
        scan_text(line).into_iter().map(|f| f.rule).collect()
    }

    #[test]
    fn detects_known_token_formats() {
        let cases: Vec<(&str, String)> = vec![
            ("aws-access-key-id", join(&["AK", "IA", "QWERTYUIOPASDFGH"])),
            ("aws-access-key-id", join(&["AS", "IA", "QWERTYUIOP234567"])),
            ("github-token", join(&["gh", "p_", BODY36])),
            ("github-token", join(&["gh", "o_", BODY36])),
            (
                "github-fine-grained-token",
                join(&[
                    "github",
                    "_pat_",
                    "11ABCDEFG0aZ3kQ9xLm2PvR8sTb5NcW7dYe4HfJ6gU1iOpQrStUvWxYz",
                ]),
            ),
            (
                "gitlab-token",
                join(&["gl", "pat-", "aZ3kQ9xLm2PvR8sTb5Nc"]),
            ),
            (
                "slack-token",
                join(&["xo", "xb-", "1234567890-aZ3kQ9xLm2PvR8sTb5Nc"]),
            ),
            (
                "slack-token",
                join(&["xo", "xp-", "1234567890-1234567890-aZ3kQ9xL"]),
            ),
            (
                "stripe-live-key",
                join(&["sk", "_live_", "aZ3kQ9xLm2PvR8sTb5NcW7dY"]),
            ),
            (
                "google-api-key",
                join(&["AI", "za", "SyA-aZ3kQ9xLm2PvR8sTb5NcW7dYe4HfJ6g"]),
            ),
            (
                "openai-api-key",
                join(&["s", "k-", BODY36, "aZ3kQ9xLm2PvR8sTb5Nc"]),
            ),
            (
                "openai-api-key",
                join(&["s", "k-proj-", BODY36, "aZ3kQ9xLm2P"]),
            ),
            (
                "anthropic-api-key",
                join(&["sk", "-ant-", "api03-", BODY36]),
            ),
            (
                "private-key",
                join(&["-----BEGIN ", "RSA PRIVATE", " KEY-----"]),
            ),
            (
                "private-key",
                join(&["-----BEGIN ", "PRIVATE", " KEY-----"]),
            ),
            (
                "private-key",
                join(&["-----BEGIN ", "OPENSSH PRIVATE", " KEY-----"]),
            ),
            (
                "jwt",
                join(&[
                    "ey",
                    "JhbGciOiJIUzI1NiJ9",
                    ".",
                    "ey",
                    "JzdWIiOiIxMjM0NTY3ODkwIn0",
                    ".",
                    "dBjftJeZ4CVPmB92K27uhbUJ",
                ]),
            ),
        ];
        for (rule, text) in cases {
            for line in [text.clone(), format!("let k = \"{text}\"; // use it")] {
                let found = rules_found(&line);
                assert_eq!(found, [rule], "{rule}: {line}");
            }
        }
    }

    #[test]
    fn detects_generic_assignments() {
        let value = "aZ3kQ9xLm2PvR8sT";
        let cases = [
            join(&["pass", "word = \"", value, "\""]),
            join(&["DB_PASS", "WORD: '", value, "'"]),
            join(&["api", "_key = \"", value, "\""]),
            join(&["\"client", "_secret\": \"", value, "\""]),
            join(&["const AUTH_TO", "KEN: &str = \"", value, "\""]),
            join(&["api", "Key: \"", value, "\","]),
            join(&["secret_access", "_key = '", value, "'"]),
        ];
        for line in cases {
            // `const X: &str = ` has a type between name and value, so only the
            // plain forms are expected to match
            let expected = usize::from(!line.contains("&str"));
            assert_eq!(rules_found(&line).len(), expected, "{line}");
        }
    }

    #[test]
    fn ignores_look_alikes_and_placeholders() {
        let long_word = "a".repeat(40);
        let cases = [
            // generic rule: placeholders, low entropy, URLs, templates
            join(&["pass", "word = \"changeme\""]),
            join(&["pass", "word = \"xxxxxxxxxxxx\""]),
            join(&["pass", "word = \"********\""]),
            join(&["to", "ken = \"${API_TOKEN}\""]),
            join(&["to", "ken = \"$API_TOKEN_VALUE\""]),
            join(&["se", "cret = \"<your secret here>\""]),
            join(&["api", "_key = \"your_api_key_here\""]),
            join(&["pass", "word = \"password\""]),
            join(&["pass", "word = \"", &long_word, "\""]),
            join(&["to", "ken_url = \"https://example.org/oauth/token\""]),
            join(&["to", "ken = \"short\""]),
            join(&["pass", "word = get_password()"]),
            join(&["let pass", "word = String::new();"]),
            // known formats: documented example key, repeated characters
            join(&["AK", "IA", "IOSFODNN7EXAMPLE"]),
            join(&["gh", "p_", &"a".repeat(36)]),
            join(&["sk", "_live_", &"x".repeat(24)]),
            // ordinary text that merely resembles a prefix
            "the risk-assessment-for-the-new-deployment-process-is-done".to_string(),
            "task-aZ3kQ9xLm2PvR8sTb5NcW7dYe4HfJ6gU1iOpQrStUv".to_string(),
            "-----BEGIN CERTIFICATE-----".to_string(),
            "eyJhbGciOiJIUzI1NiJ9 is a header".to_string(),
        ];
        for line in cases {
            assert_eq!(rules_found(&line), Vec::<&str>::new(), "{line}");
        }
    }

    #[test]
    fn allow_marker_suppresses_a_line() {
        let key = join(&["AK", "IA", "QWERTYUIOPASDFGH"]);
        let text = format!("a = \"{key}\" # {ALLOW_MARKER}\nb = \"{key}\"\n");
        let found = scan_text(&text);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].line, 2);
    }

    #[test]
    fn overlapping_rules_report_the_specific_one() {
        let key = join(&["sk", "-ant-", "api03-", BODY36]);
        let line = format!("{}_token = \"{key}\"", "my");
        assert_eq!(rules_found(&line), ["anthropic-api-key"]);
    }

    #[test]
    fn previews_never_contain_the_whole_secret() {
        let key = join(&["AK", "IA", "QWERTYUIOPASDFGH"]);
        let f = &scan_text(&key)[0];
        assert_eq!(f.preview, "AKIA… (20 chars)");
        let short = join(&["pass", "word = \"aZ3kQ9xL\""]);
        let f = &scan_text(&short)[0];
        assert_eq!(f.preview, "aZ… (8 chars)");
        for f in scan_text(&key) {
            assert!(!f.preview.contains("QWERTY"));
        }
    }

    #[test]
    fn entropy_orders_random_above_repetitive() {
        assert_eq!(entropy("aaaaaaaa"), 0.0);
        assert!(entropy("abababab") < GENERIC_MIN_ENTROPY);
        assert!(entropy(BODY36) > 4.0);
    }

    #[test]
    fn line_numbers_and_long_lines() {
        let key = join(&["AK", "IA", "QWERTYUIOPASDFGH"]);
        let found = scan_text(&format!("one\ntwo\n  {key}\n"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].line, 3);
        // a huge line is clipped without splitting a character
        let line = format!("{}{key}", "é".repeat(MAX_LINE_BYTES));
        assert!(scan_text(&line).is_empty());
    }
}
