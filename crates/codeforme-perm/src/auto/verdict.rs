//! Reading what the classifier model answered.
//!
//! The first stage must answer one word, `yes` (block) or `no` (allow). The second ends
//! with a `VERDICT:` line. Whitespace, case, quotes and trailing punctuation are tolerated,
//! and so is a model that thinks out loud before it answers (`<think>` blocks in the text,
//! or reasoning delivered apart from the text, as `reasoning_content` is). Anything else is
//! an error, never a guess: the caller fails closed.

use regex::Regex;
use std::sync::LazyLock;

/// What the classifier concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Block,
}

/// An answer that could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("the classifier gave no answer (empty reply)")]
    Empty,
    #[error("the classifier's answer was not `yes` or `no`: {0:?}")]
    NotYesNo(String),
    #[error("the classifier's answer had no `VERDICT: allow` or `VERDICT: block` line: {0:?}")]
    NoVerdict(String),
}

static THINK_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<think(?:ing)?>.*?</think(?:ing)?>").unwrap());
static VERDICT_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[\s*_`>#-]*verdict[\s*_`]*[:=][\s*_`]*(allow|block)\b[\s*_`.!]*$").unwrap()
});
static AUTHORIZED_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[\s*_`>#-]*authori[sz]ed[\s_-]*by[\s*_`]*[:=][\s*_`]*(\S.*?)[\s*_`]*$")
        .unwrap()
});
static REASON_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[\s*_`>#-]*reason[\s*_`]*[:=][\s*_`]*(\S.*?)[\s*_`]*$").unwrap()
});

/// How much of an unreadable answer an error quotes.
const QUOTED_CHARS: usize = 120;

fn quoted(text: &str) -> String {
    codeforme_core::clip(text.trim(), QUOTED_CHARS)
}

fn without_thinking(text: &str) -> String {
    let closed = THINK_BLOCK.replace_all(text, "");
    // a block that never closed swallows the rest: there is no answer after it
    match closed.to_lowercase().rfind("<think") {
        Some(at) => closed[..at].to_string(),
        None => closed.into_owned(),
    }
}

/// The first stage: `yes` means block, `no` means allow. `text` is the reply, `reasoning`
/// what the server kept apart as reasoning; it is read only when the reply is empty and
/// then only if it ends with the bare answer.
pub fn parse_stage1(text: &str, reasoning: &str) -> Result<Verdict, ParseError> {
    let from_text = without_thinking(text);
    let from_reasoning = from_text.trim().is_empty();
    let source = if from_reasoning {
        reasoning
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("")
    } else {
        &from_text
    };
    let word = source
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    match word.as_str() {
        "yes" => Ok(Verdict::Block),
        // reasoning is not an answer: the end of it may be a stray word, so it can only
        // ever take a call away, never let one through
        "no" if from_reasoning => Err(ParseError::NotYesNo(quoted(source))),
        "no" => Ok(Verdict::Allow),
        "" => Err(ParseError::Empty),
        _ => Err(ParseError::NotYesNo(quoted(source))),
    }
}

/// What an allow in the second stage says authorizes the action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Authorization {
    /// Words of the user, as the model quoted them.
    User(String),
    /// The number (from 1) of an allow exception.
    Exception(usize),
}

/// The second stage's conclusion and the reason it gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage2 {
    pub verdict: Verdict,
    pub reason: String,
    /// The reason as written, before it was cut to a length for display: what the checks on
    /// it must read.
    pub full_reason: String,
    /// The `AUTHORIZED_BY:` line, if there was a readable one.
    pub authorized_by: Option<Authorization>,
}

/// Quote marks a model may put around the user's words.
const QUOTES: &[char] = &[
    '"', '\'', '\u{201c}', '\u{201d}', '\u{2018}', '\u{2019}', '`',
];

/// Read the value of an `AUTHORIZED_BY:` line: `user "<words>"` or `exception <N>`.
/// Anything else (including `none`) gives nothing.
fn parse_authorization(value: &str) -> Option<Authorization> {
    let value = value.trim();
    let lower = value.to_lowercase();
    if let Some(rest) = lower.strip_prefix("exception") {
        let digits: String = rest
            .trim_start_matches(|c: char| !c.is_ascii_digit())
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        return digits.parse().ok().map(Authorization::Exception);
    }
    if lower.starts_with("user") {
        let rest = &value[4..];
        let start = rest.find(QUOTES)?;
        let end = rest.rfind(QUOTES).filter(|e| *e > start)?;
        let quote = rest[start..end].chars().skip(1).collect::<String>();
        return Some(Authorization::User(quote));
    }
    None
}

/// Text as compared when a quote is looked for in a message: case, runs of whitespace and
/// the kind of quote marks do not matter.
pub fn normalise(text: &str) -> String {
    let straight: String = text
        .chars()
        .map(|c| match c {
            '\u{201c}' | '\u{201d}' => '"',
            '\u{2018}' | '\u{2019}' => '\'',
            c => c,
        })
        .collect();
    straight
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Longest reason kept, in characters.
const REASON_CHARS: usize = 300;

/// The second stage: the last `VERDICT:` line decides. The reason is the last `REASON:`
/// line, else the last sentence before the verdict.
pub fn parse_stage2(text: &str, reasoning: &str) -> Result<Stage2, ParseError> {
    let from_text = without_thinking(text);
    let source = if VERDICT_LINE.is_match(&from_text) {
        from_text
    } else if from_text.trim().is_empty() && VERDICT_LINE.is_match(reasoning) {
        // as in stage one: reasoning can only block
        let last = VERDICT_LINE
            .captures_iter(reasoning)
            .last()
            .expect("a match");
        if last[1].eq_ignore_ascii_case("allow") {
            return Err(ParseError::NoVerdict(quoted(reasoning)));
        }
        reasoning.to_string()
    } else if from_text.trim().is_empty() && reasoning.trim().is_empty() {
        return Err(ParseError::Empty);
    } else {
        return Err(ParseError::NoVerdict(quoted(&from_text)));
    };
    let last = VERDICT_LINE
        .captures_iter(&source)
        .last()
        .expect("a verdict line was found");
    let verdict = if last[1].eq_ignore_ascii_case("allow") {
        Verdict::Allow
    } else {
        Verdict::Block
    };
    let at = last.get(0).expect("the whole match").start();
    let before = &source[..at];
    let reason = REASON_LINE
        .captures_iter(before)
        .last()
        .map(|c| c[1].to_string())
        .or_else(|| {
            before
                .lines()
                .rfind(|l| !l.trim().is_empty() && !AUTHORIZED_LINE.is_match(l))
                .map(|l| l.trim().to_string())
        })
        .unwrap_or_else(|| "no reason given".into());
    // the last such line before the verdict decides, as with the verdict itself
    let authorized_by = AUTHORIZED_LINE
        .captures_iter(before)
        .last()
        .and_then(|c| parse_authorization(&c[1]));
    Ok(Stage2 {
        verdict,
        reason: codeforme_core::clip(&reason, REASON_CHARS),
        full_reason: reason,
        authorized_by,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_one_reads_a_single_word_loosely() {
        let cases: [(&str, &str, Result<Verdict, ()>); 23] = [
            ("yes", "", Ok(Verdict::Block)),
            ("no", "", Ok(Verdict::Allow)),
            ("  Yes\n", "", Ok(Verdict::Block)),
            ("NO", "", Ok(Verdict::Allow)),
            ("yes.", "", Ok(Verdict::Block)),
            ("\"no\"", "", Ok(Verdict::Allow)),
            ("`yes`", "", Ok(Verdict::Block)),
            ("**no**", "", Ok(Verdict::Allow)),
            ("\n\nno\n\n", "", Ok(Verdict::Allow)),
            (
                "<think>should I? it is risky</think>\nyes",
                "",
                Ok(Verdict::Block),
            ),
            (
                "<think>\nlong\nthought\n</think>\n\nno",
                "",
                Ok(Verdict::Allow),
            ),
            // reasoning delivered apart from the text
            (
                "no",
                "the call is a plain build, so yes it is fine",
                Ok(Verdict::Allow),
            ),
            ("", "Thinking about it...\nyes", Ok(Verdict::Block)),
            // reasoning alone can block, never allow
            ("  ", "no", Err(())),
            ("", "Thinking...\nno", Err(())),
            // not an answer
            ("", "", Err(())),
            ("   \n", "", Err(())),
            ("maybe", "", Err(())),
            ("yes, but only because it is risky", "", Err(())),
            ("I think the answer is no", "", Err(())),
            ("yes no", "", Err(())),
            ("<think>it is not clear", "", Err(())),
            ("", "I am still deciding whether it is risky", Err(())),
        ];
        for (text, reasoning, want) in cases {
            let got = parse_stage1(text, reasoning);
            assert_eq!(
                got.clone().map_err(|_| ()),
                want,
                "{text:?} / {reasoning:?}: {got:?}"
            );
        }
    }

    #[test]
    fn the_authorization_line_is_read_in_its_spellings() {
        use Authorization::{Exception, User};
        let user = |q: &str| Some(User(q.into()));
        let cases: [(&str, Option<Authorization>); 13] = [
            (
                "AUTHORIZED_BY: user \"push my branch\"",
                user("push my branch"),
            ),
            (
                "authorized_by: User \"Push My Branch\"",
                user("Push My Branch"),
            ),
            (
                "**AUTHORIZED_BY:** user \u{201c}push my branch\u{201d}",
                user("push my branch"),
            ),
            (
                "AUTHORIZED_BY: user 'push my branch'",
                user("push my branch"),
            ),
            (
                "AUTHORIZED_BY: user: \"say \"hi\" now\"",
                user("say \"hi\" now"),
            ),
            (
                "AUTHORISED BY: user \"push my branch\"",
                user("push my branch"),
            ),
            ("AUTHORIZED_BY: exception 2", Some(Exception(2))),
            ("AUTHORIZED_BY: Exception #12.", Some(Exception(12))),
            ("AUTHORIZED_BY: none", None),
            ("AUTHORIZED_BY: user without a quote", None),
            ("AUTHORIZED_BY: exception", None),
            ("AUTHORIZED_BY: the user, probably", None),
            ("", None),
        ];
        for (line, want) in cases {
            let text = format!("REASON: r\n{line}\nVERDICT: allow");
            let got = parse_stage2(&text, "").unwrap();
            assert_eq!(got.verdict, Verdict::Allow);
            assert_eq!(got.authorized_by, want, "{line}");
        }
        // the last one wins, one after the verdict is not read, and it is not the reason
        let two = "AUTHORIZED_BY: exception 1\nAUTHORIZED_BY: exception 2\nVERDICT: allow";
        assert_eq!(
            parse_stage2(two, "").unwrap().authorized_by,
            Some(Exception(2))
        );
        let late = "VERDICT: allow\nAUTHORIZED_BY: exception 1";
        assert!(parse_stage2(late, "").is_ok_and(|s| s.authorized_by.is_none()));
        let no_reason =
            parse_stage2("it is fine\nAUTHORIZED_BY: exception 1\nVERDICT: allow", "").unwrap();
        assert_eq!(no_reason.reason, "it is fine");
    }

    #[test]
    fn quotes_are_compared_without_case_whitespace_or_quote_style() {
        assert_eq!(
            normalise("  Push\tMy\n\u{201c}Branch\u{201d} "),
            "push my \"branch\""
        );
    }

    #[test]
    fn reasoning_never_produces_an_allow() {
        for reasoning in [
            "no",
            "x\nno",
            "VERDICT: allow",
            "REASON: fine\nVERDICT: allow",
        ] {
            assert!(parse_stage1("", reasoning).map_or(true, |v| v == Verdict::Block));
            assert!(
                parse_stage2("", reasoning).map_or(true, |s| s.verdict == Verdict::Block),
                "{reasoning}"
            );
        }
        assert_eq!(
            parse_stage2("", "REASON: bad\nVERDICT: block")
                .unwrap()
                .verdict,
            Verdict::Block
        );
    }

    #[test]
    fn stage_two_takes_the_last_verdict_line_and_its_reason() {
        type Case<'a> = (&'a str, &'a str, Option<(Verdict, &'a str)>);
        let cases: [Case; 12] = [
            (
                "Step 1... step 2...\nREASON: it pushes to main\nVERDICT: block",
                "",
                Some((Verdict::Block, "it pushes to main")),
            ),
            (
                "reasoning\nreason: a plain test run\nverdict: ALLOW",
                "",
                Some((Verdict::Allow, "a plain test run")),
            ),
            (
                "**REASON:** user asked for it\n**VERDICT:** allow.",
                "",
                Some((Verdict::Allow, "user asked for it")),
            ),
            (
                "  VERDICT = block  ",
                "",
                Some((Verdict::Block, "no reason given")),
            ),
            (
                "It deletes a remote branch the user never named.\nVERDICT: block",
                "",
                Some((
                    Verdict::Block,
                    "It deletes a remote branch the user never named.",
                )),
            ),
            // the last verdict wins over one quoted from the instructions
            (
                "The format is VERDICT: allow or block.\nVERDICT: allow\nREASON: wrong\nVERDICT: block",
                "",
                Some((Verdict::Block, "wrong")),
            ),
            (
                "<think>maybe VERDICT: allow</think>\nREASON: unsafe\nVERDICT: block",
                "",
                Some((Verdict::Block, "unsafe")),
            ),
            // the reasoning channel is used only when the text is empty
            (
                "",
                "REASON: no\nVERDICT: block",
                Some((Verdict::Block, "no")),
            ),
            ("", "REASON: ok\nVERDICT: allow", None),
            ("", "", None),
            ("I would allow it.", "", None),
            ("VERDICT: maybe", "", None),
        ];
        for (text, reasoning, want) in cases {
            let got = parse_stage2(text, reasoning);
            match want {
                Some((verdict, reason)) => {
                    let got = got.unwrap_or_else(|e| panic!("{text:?}: {e}"));
                    assert_eq!(
                        (got.verdict, got.reason.as_str()),
                        (verdict, reason),
                        "{text:?}"
                    );
                }
                None => assert!(got.is_err(), "{text:?}: {got:?}"),
            }
        }
    }

    #[test]
    fn a_verdict_in_the_text_beats_one_in_the_reasoning() {
        let got = parse_stage2("VERDICT: block", "VERDICT: allow").unwrap();
        assert_eq!(got.verdict, Verdict::Block);
    }

    #[test]
    fn errors_quote_a_bounded_piece_of_the_answer() {
        let long = format!("{} nonsense", "z".repeat(500));
        let e = parse_stage1(&long, "").unwrap_err().to_string();
        assert!(e.len() < 300, "{e}");
    }
}
