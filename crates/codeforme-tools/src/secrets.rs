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
/// Shannon entropy (bits per character) a value of [`ENTROPY_BASE_LEN`] characters needs.
/// Repeated patterns score near zero; random tokens score 3.5 and up. Short values get a
/// low bar because a weak password has little entropy by nature.
const ENTROPY_FLOOR: f64 = 2.0;
/// Extra bits per character required for every character beyond [`ENTROPY_BASE_LEN`]: a
/// long value that is not random is more likely prose or an identifier.
const ENTROPY_PER_EXTRA_CHAR: f64 = 0.05;
/// The most entropy ever required.
const ENTROPY_CEILING: f64 = 3.5;
/// The length the generic rule's regex accepts at least.
const ENTROPY_BASE_LEN: usize = 8;
/// Rule id whose previews show no characters of the value (it has no fixed prefix).
const GENERIC_RULE_ID: &str = "generic-secret";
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
    "%s",
    "%(",
    "$(",
];
/// Whole values that name the kind of thing, as documentation does (`user:password@host`).
const PLACEHOLDER_WORDS: &[&str] = &[
    "password", "passwd", "pass", "secret", "token", "user", "pwd",
];

struct Rule {
    id: &'static str,
    pattern: &'static str,
    /// Capture group holding the secret (0 is the whole match).
    group: usize,
    /// Drop values that are too regular to be random; see [`min_entropy`].
    check_entropy: bool,
    /// Also drop values that read as names, or (for key formats) lack a character mix.
    check_shape: bool,
}

const fn rule(id: &'static str, pattern: &'static str) -> Rule {
    Rule {
        id,
        pattern,
        group: 0,
        check_entropy: false,
        check_shape: false,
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
        check_entropy: true,
        check_shape: true,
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
        check_entropy: true,
        ..rule(
            "bearer-token",
            // `Authorization: Bearer <token>` and any `Bearer` followed by a long token
            r"(?i)\bbearer\s+([A-Za-z0-9._~+/=-]{20,})",
        )
    },
    Rule {
        group: 1,
        ..rule(
            "url-credentials",
            // `scheme://user:password@host`
            r#"\b[A-Za-z][A-Za-z0-9+.-]*://[^\s/:@"'<>]+:([^\s/@"'<>]{3,})@"#,
        )
    },
    Rule {
        group: 1,
        ..rule(
            "basic-auth-credentials",
            // `curl -u user:password`, `--user user:password`
            r#"(?:^|\s)(?:-u|--user)(?:\s+|=)["']?[^\s:"'`]+:([^\s"'`,]{3,})"#,
        )
    },
    Rule {
        group: 1,
        check_entropy: true,
        check_shape: true,
        ..rule(
            GENERIC_RULE_ID,
            // `NAME_TOKEN=value` anywhere in a line (an environment assignment in a command)
            r#"\b[A-Z][A-Z0-9_]*(?:PASSWORD|PASSWD|SECRET|TOKEN|API_?KEY|ACCESS_?KEY|AUTH_?KEY|PRIVATE_?KEY)[A-Z0-9_]*=([^\s"'`(){}\[\]<>;,#&|]{8,})"#,
        )
    },
    Rule {
        group: 1,
        check_entropy: true,
        check_shape: true,
        ..rule(
            GENERIC_RULE_ID,
            // quoted value: `password = "..."`, `"token": "..."`, Go's `:=`, Ruby's `=>`
            r#"(?i)(?:password|passwd|secret|token|api[_-]?key|access[_-]?key|auth[_-]?key|private[_-]?key)[\w.-]*["']?\s*(?::=|=>|[:=])\s*["']([^"'\s]{8,})["']"#,
        )
    },
    Rule {
        group: 1,
        check_entropy: true,
        check_shape: true,
        ..rule(
            GENERIC_RULE_ID,
            // unquoted value, YAML/INI/dotenv style: the whole line is `key: value` or
            // `KEY=value`, optionally with a trailing comment. Anchoring to the line start
            // keeps code such as `let password = other;` or `password: String,` out.
            r#"(?i)^\s*(?:-\s+)?(?:export\s+)?[\w.-]*(?:password|passwd|secret|token|api[_-]?key|access[_-]?key|auth[_-]?key|private[_-]?key)[\w.-]*\s*[:=]\s*([^\s"'`(){}\[\]<>;,#]{8,})\s*(?:#.*)?$"#,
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
    /// Where the secret lies in the line (byte offsets).
    pub span: Range<usize>,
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

/// Entropy a value of `len` characters must reach to count as random.
fn min_entropy(len: usize) -> f64 {
    let extra = len.saturating_sub(ENTROPY_BASE_LEN) as f64;
    (ENTROPY_FLOOR + extra * ENTROPY_PER_EXTRA_CHAR).min(ENTROPY_CEILING)
}

/// Does the value read as a name (`database_connection_string`, `my-super-key.name`)
/// rather than a credential? Letters of one case joined by separators, with no digit.
fn looks_like_name(value: &str) -> bool {
    let letters = || value.chars().filter(|c| c.is_alphabetic());
    value
        .chars()
        .all(|c| c.is_alphabetic() || matches!(c, '_' | '-' | '.' | '/'))
        && (letters().all(char::is_lowercase) || letters().all(char::is_uppercase))
}

/// API keys of the `sk-` family are base62: a lowercase-only, digit-poor or kebab-case
/// string after the prefix is a slug such as `sk-learn-...`, not a key.
fn has_key_charset(value: &str) -> bool {
    let has = |f: fn(&char) -> bool| value.chars().any(|c| f(&c));
    has(char::is_ascii_uppercase) && has(char::is_ascii_lowercase) && has(char::is_ascii_digit)
}

/// Obvious stand-ins: template variables, "changeme", "xxxx", one repeated character.
fn is_placeholder(value: &str) -> bool {
    let lower = value.to_lowercase();
    let wrapped = |open: &str, close: &str| value.starts_with(open) && value.ends_with(close);
    // Formats keep their prefix, so judge the tail: `ghp_aaaa...` is as fake as `aaaa...`.
    let tail: Vec<char> = value.chars().rev().take(REPEAT_TAIL_CHARS).collect();
    let repeated = tail.windows(2).all(|w| w[0] == w[1]);
    repeated
        || PLACEHOLDER_WORDS.contains(&lower.as_str())
        || value.starts_with('$')
        || wrapped("<", ">")
        || wrapped("{{", "}}")
        || PLACEHOLDERS.iter().any(|p| lower.contains(p))
}

/// `AKIA…` plus the length: enough to recognise the value, not to use it. Values without a
/// fixed prefix (the generic rule) show no characters at all, since any of them could be
/// the secret's own.
fn redact(secret: &str, show_prefix: bool) -> String {
    let len = secret.chars().count();
    let shown = if show_prefix {
        (len / 4).min(PREVIEW_MAX_PREFIX)
    } else {
        0
    };
    let prefix: String = secret.chars().take(shown).collect();
    format!("{prefix}… ({len} chars)")
}

fn overlaps(taken: &[Range<usize>], r: &Range<usize>) -> bool {
    taken.iter().any(|t| t.start < r.end && r.start < t.end)
}

/// Findings on one line, without the line number filled in (it is 0). A line that carries
/// the allow marker, and what is past [`MAX_LINE_BYTES`], are left alone.
fn scan_line(line: &str) -> Vec<Finding> {
    if line.contains(ALLOW_MARKER) {
        return Vec::new();
    }
    let mut end = line.len().min(MAX_LINE_BYTES);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    scan_whole_line(&line[..end])
}

/// Findings on a whole line, whatever it says and however long it is.
fn scan_whole_line(line: &str) -> Vec<Finding> {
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
                || (rule.check_entropy && entropy(secret) < min_entropy(secret.chars().count()))
                || (rule.check_shape && !plausible_secret(rule.id, secret))
            {
                continue;
            }
            taken.push(span);
            found.push(Finding {
                rule: rule.id,
                line: 0,
                preview: redact(secret, rule.id != GENERIC_RULE_ID),
                span: m.range(),
            });
        }
    }
    found
}

/// Shape checks that depend on the rule: generic values must not read as names or plain
/// endpoints, `sk-` keys must have the base62 character mix.
fn plausible_secret(rule_id: &str, secret: &str) -> bool {
    if rule_id == GENERIC_RULE_ID {
        !looks_like_name(secret) && !is_url_without_credentials(secret)
    } else {
        has_key_charset(secret)
    }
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

/// `text` with every suspected secret replaced by `[REDACTED:<rule>]`, and the rule of each
/// replacement. For text that is about to leave the conversation (an export of it).
pub fn redact_secrets(text: &str) -> (String, Vec<&'static str>) {
    let (mut out, mut rules) = (String::with_capacity(text.len()), Vec::new());
    for line in text.split_inclusive('\n') {
        // nothing is exempt from a redaction: not a marker in the text, not a long line
        let mut found = scan_whole_line(line);
        found.sort_by_key(|f| std::cmp::Reverse(f.span.start));
        let mut redacted = line.to_string();
        for f in &found {
            redacted.replace_range(f.span.clone(), &format!("[REDACTED:{}]", f.rule));
            rules.push(f.rule);
        }
        out.push_str(&redacted);
    }
    (out, rules)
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
    fn credentials_in_headers_urls_flags_and_assignments_are_found() {
        let bearer = join(&[
            "Authorization: Bearer ",
            "eyJhbGciOi",
            "J9aZ3kQ9xLm2PvR8sTb5Nc",
        ]);
        let cases: Vec<(&str, String, &str)> = vec![
            (
                "bearer header",
                format!("curl -H '{bearer}' https://x"),
                "bearer-token",
            ),
            (
                "bare bearer",
                join(&["use Bearer ", BODY36, " here"]),
                "bearer-token",
            ),
            (
                "url userinfo",
                join(&[
                    "git clone https://alice:",
                    "s3cr3tPw0rd",
                    "@git.example.com/r.git",
                ]),
                "url-credentials",
            ),
            (
                "curl -u",
                join(&[
                    "curl -u admin:",
                    "hunter2hunter2",
                    " https://api.example.com",
                ]),
                "basic-auth-credentials",
            ),
            (
                "curl --user",
                join(&[
                    "curl --user admin:",
                    "hunter2hunter2",
                    " https://api.example.com",
                ]),
                "basic-auth-credentials",
            ),
            (
                "mid-line env",
                join(&["cd app && DB_PASS", "WORD=aZ3kQ9xLm2Pv make", " test"]),
                "generic-secret",
            ),
            (
                "env prefix",
                join(&["API_TOK", "EN=aZ3kQ9xLm2PvR8 ./run"]),
                "generic-secret",
            ),
        ];
        for (name, line, rule) in cases {
            assert_eq!(rules_found(&line), [rule], "{name}: {line}");
        }
        // none of these is a credential
        for line in [
            "Authorization: Bearer $TOKEN",
            "send it as a Bearer token in the header",
            "https://example.com/path?x=1",
            "git clone https://github.com/org/repo.git",
            "ssh://git@github.com/org/repo.git",
            "curl -u $USER:$PASS https://x",
            "curl -u user:<password> https://x",
            "PASSWORD=changeme make test",
            "MAX_TOKENS=1024 cargo run",
            "let token = other_token;",
        ] {
            assert!(
                rules_found(line).is_empty(),
                "{line}: {:?}",
                rules_found(line)
            );
        }
    }

    #[test]
    fn a_redaction_ignores_the_allow_marker_and_the_line_length_limit() {
        let token = join(&["gh", "p_", BODY36]);
        let marked = format!("{token} # {ALLOW_MARKER}");
        assert!(
            rules_found(&marked).is_empty(),
            "a scan still honours the marker"
        );
        let (out, rules) = redact_secrets(&marked);
        assert_eq!(rules, ["github-token"]);
        assert!(!out.contains(BODY36), "{out}");
        // past the limit a scan stops, a redaction does not
        let long = format!("{}{token}", "x ".repeat(MAX_LINE_BYTES));
        assert!(rules_found(&long).is_empty());
        let (out, rules) = redact_secrets(&long);
        assert_eq!(rules, ["github-token"]);
        assert!(!out.contains(BODY36));
    }

    #[test]
    fn redacting_replaces_each_secret_and_keeps_the_rest() {
        let token = join(&["gh", "p_", BODY36]);
        let text = format!("export A=1\ncurl -H \"Authorization: token {token}\" x\nplain\n");
        let (out, rules) = redact_secrets(&text);
        assert_eq!(rules, ["github-token"]);
        assert!(!out.contains(BODY36), "{out}");
        assert!(
            out.contains("[REDACTED:github-token]\" x\nplain\n"),
            "{out}"
        );
        assert_eq!(
            redact_secrets("nothing here\n"),
            ("nothing here\n".into(), vec![])
        );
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
            join(&["se", "cret = \"<aZ3kQ9xLm2PvR8sT>\""]),
            join(&["se", "cret = \"{{aZ3kQ9xLm2PvR8sT}}\""]),
            join(&["se", "cret: ${{aZ3kQ9xLm2PvR8sT}}"]),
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
        // no fixed prefix: not even the first characters
        let short = join(&["pass", "word = \"aZ3kQ9xL\""]);
        let f = &scan_text(&short)[0];
        assert_eq!(f.preview, "… (8 chars)");
        for f in scan_text(&key) {
            assert!(!f.preview.contains("QWERTY"));
        }
    }

    #[test]
    fn entropy_orders_random_above_repetitive() {
        assert_eq!(entropy("aaaaaaaa"), 0.0);
        assert!(entropy("abababab") < min_entropy(8));
        assert!(entropy(BODY36) > 4.0);
    }

    #[test]
    fn entropy_bar_rises_with_length_up_to_a_ceiling() {
        assert_eq!(min_entropy(8), ENTROPY_FLOOR);
        assert!(min_entropy(16) > min_entropy(8));
        assert_eq!(min_entropy(500), ENTROPY_CEILING);
    }

    /// `(value, reported)` for a password-like key. Anything token-like is assembled from
    /// fragments so this file holds no literal credential.
    #[test]
    fn generic_rule_tells_names_from_secrets() {
        let cases: Vec<(&str, String, bool)> = vec![
            ("token", "database_connection_string".into(), false),
            ("secret", "my-super-secret-key-name".into(), false),
            ("secret", "SOME_CONSTANT_NAME".into(), false),
            ("secret", "path/to/key.file".into(), false),
            ("password", "password".into(), false),
            ("password", join(&["Passw", "0rd!"]), true),
            ("password", join(&["hunter", "2hunter", "2"]), true),
            (
                "password",
                join(&["correct-horse", "-battery-", "staple9"]),
                true,
            ),
            ("password", "aZ3kQ9xLm2PvR8sT".into(), true),
            ("api_key", join(&["abc", "<d>", "efghijk1"]), true),
            ("password", "a".repeat(40), false),
            ("password", "ab".repeat(10), false),
        ];
        for (key, value, reported) in cases {
            let line = format!("{key}{} = \"{value}\"", "");
            let found = rules_found(&line);
            let want: &[&str] = if reported { &["generic-secret"] } else { &[] };
            assert_eq!(found, want, "{line}");
        }
    }

    #[test]
    fn sk_prefix_needs_a_key_like_character_mix() {
        let slug = join(&["s", "k-learn-gradient-boosting-classifier-v2-final"]);
        assert_eq!(rules_found(&slug), Vec::<&str>::new(), "{slug}");
        let key = join(&["s", "k-", BODY36, "aZ3kQ9xLm2PvR8sTb5Nc"]);
        assert_eq!(rules_found(&key), ["openai-api-key"], "{key}");
    }

    #[test]
    fn generic_rule_matches_go_ruby_and_unquoted_forms() {
        let v = "aZ3kQ9xLm2PvR8sT";
        let hit = [
            join(&["pass", "word := \"", v, "\""]),
            join(&["{ \"api_", "key\" => \"", v, "\" }"]),
            join(&["DB_PASS", "WORD=", v]),
            join(&["export API_TO", "KEN=", v]),
            join(&["  pass", "word: ", v]),
            join(&["- client_sec", "ret: ", v, "  # prod"]),
            join(&["db.pass", "word = ", v]),
        ];
        for line in hit {
            assert_eq!(rules_found(&line), ["generic-secret"], "{line}");
        }
        let miss = [
            join(&["let pass", "word = ", v, ";"]),
            join(&["pass", "word: String,"]),
            join(&["pass", "word = load_password(path)"]),
            join(&["pass", "word: ${DB_PASSWORD_VALUE}"]),
            join(&["se", "cret = self.secret_value"]),
            join(&["to", "ken: required_when_enabled"]),
            join(&["pass", "word=changeme123"]),
            join(&["to", "ken_url: https://example.org/oauth/token"]),
            join(&["call(pass", "word=", v, ")"]),
        ];
        for line in miss {
            assert_eq!(rules_found(&line), Vec::<&str>::new(), "{line}");
        }
    }

    #[test]
    fn angle_brackets_inside_a_value_are_not_placeholders() {
        assert!(is_placeholder("<your-token>"));
        assert!(is_placeholder("{{ token }}"));
        assert!(!is_placeholder("ab<cd>ef"));
        assert!(!is_placeholder("a>b<c"));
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
