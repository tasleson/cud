//! `spell_check`: misspelled words in identifiers, comments and strings, with the `typos`
//! library. It checks the text of source files as a whole (the tokenizer splits identifiers
//! like `fooBar` and `foo_bar` into words), so it needs no per-language knowledge, and it
//! flags only words the typos dictionary lists as known misspellings, which keeps false
//! positives rare.
//!
//! A `typos.toml`, `_typos.toml` or `.typos.toml` in the workspace root is read for
//! `[default.extend-words]`, `[default.extend-identifiers]`,
//! `[default] extend-ignore-words-re` and `extend-ignore-identifiers-re`, and
//! `[files] extend-exclude`. Everything else in that file (per-file-type tables, locale,
//! `check-*` switches, `pyproject.toml` settings, configs in sub-directories) is not honored.

use crate::limits::cap_output;
use crate::scan::{
    self, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS, check_budget, push_file_notes, push_timeout_note,
    read_each,
};
use crate::walk::{
    MAX_SCAN_FILE_BYTES, Target, Visibility, WalkOpts, clamp_results, collect_files,
};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput, plural};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use typos::Status;
use typos::tokens::{Case, Identifier, Tokenizer, Word};
use unicase::UniCase;

/// The config files typos looks for, first one wins.
const CONFIG_NAMES: [&str; 3] = ["typos.toml", "_typos.toml", ".typos.toml"];
/// Generated or machine-written files that are not worth proofreading.
const SKIPPED_SUFFIXES: [&str; 7] = [
    ".lock",
    "-lock.json",
    ".min.js",
    ".min.css",
    ".map",
    ".svg",
    ".snap",
];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: Option<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    max_results: Option<usize>,
}

/// What the workspace's typos config says.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Config {
    #[serde(default)]
    default: DefaultConfig,
    #[serde(default)]
    files: FilesConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct DefaultConfig {
    #[serde(default)]
    extend_words: HashMap<String, String>,
    #[serde(default)]
    extend_identifiers: HashMap<String, String>,
    #[serde(default)]
    extend_ignore_words_re: Vec<String>,
    #[serde(default)]
    extend_ignore_identifiers_re: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct FilesConfig {
    #[serde(default)]
    extend_exclude: Vec<String>,
}

/// The config file's name and what it says, or a note on why it was not used. Only a regular
/// file in the workspace is read (a link that leads elsewhere is not followed, and a file the
/// permission rules deny is not read), and a parse error is reported by position only: the
/// message would quote the file's text.
fn load_config(root: &Path, vis: &Visibility) -> (Option<&'static str>, Config, Option<String>) {
    for name in CONFIG_NAMES {
        let path = root.join(name);
        let Ok(real) = path.canonicalize() else {
            continue;
        };
        if !real.starts_with(root)
            || !std::fs::metadata(&real)
                .is_ok_and(|m| m.is_file() && m.len() <= MAX_SCAN_FILE_BYTES)
        {
            continue;
        }
        // the link's name and the file it leads to must both be readable
        if vis.hide_rel(name) || vis.hide(&real) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&real) else {
            continue;
        };
        return match toml::from_str::<Config>(&text) {
            Ok(config) => (Some(name), config, None),
            Err(e) => {
                let at = e.span().map_or(String::new(), |span| {
                    let before = &text[..span.start.min(text.len())];
                    let line = before.matches('\n').count() + 1;
                    let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
                    format!(" at line {line}, column {column}")
                });
                (
                    Some(name),
                    Config::default(),
                    Some(format!("{name} ignored, it does not parse{at}")),
                )
            }
        };
    }
    (None, Config::default(), None)
}

/// The typos word list, plus the config's additions and ignores.
struct Dictionary {
    /// Lower-cased word to what it stands for; a word that maps to itself is accepted.
    words: HashMap<String, String>,
    identifiers: HashMap<String, String>,
    ignore_words: Vec<Regex>,
    ignore_identifiers: Vec<Regex>,
}

impl Dictionary {
    fn new(config: &DefaultConfig) -> Result<Dictionary, String> {
        let compile = |key: &str, patterns: &[String]| -> Result<Vec<Regex>, String> {
            patterns
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    Regex::new(p).map_err(|_| {
                        format!("entry {} of {key} is not a valid regular expression", i + 1)
                    })
                })
                .collect()
        };
        Ok(Dictionary {
            words: config
                .extend_words
                .iter()
                .map(|(k, v)| (k.to_lowercase(), v.clone()))
                .collect(),
            identifiers: config.extend_identifiers.clone(),
            ignore_words: compile("extend-ignore-words-re", &config.extend_ignore_words_re)?,
            ignore_identifiers: compile(
                "extend-ignore-identifiers-re",
                &config.extend_ignore_identifiers_re,
            )?,
        })
    }
}

/// What the config says a term stands for: itself (valid) or a correction.
fn configured<'s>(term: &str, replacement: &'s str) -> Status<'s> {
    if replacement.eq_ignore_ascii_case(term) {
        Status::Valid
    } else {
        Status::Corrections(vec![Cow::Borrowed(replacement)])
    }
}

impl typos::Dictionary for Dictionary {
    fn correct_ident<'s>(&'s self, ident: Identifier<'_>) -> Option<Status<'s>> {
        let token = ident.token();
        if self.ignore_identifiers.iter().any(|r| r.is_match(token)) {
            return Some(Status::Valid);
        }
        self.identifiers
            .get(token)
            .map(|replacement| configured(token, replacement))
    }

    fn correct_word<'s>(&'s self, word: Word<'_>) -> Option<Status<'s>> {
        if word.case() == Case::None {
            return None;
        }
        let token = word.token();
        if self.ignore_words.iter().any(|r| r.is_match(token)) {
            return Some(Status::Valid);
        }
        if let Some(replacement) = self.words.get(&token.to_lowercase()) {
            return Some(configured(token, replacement));
        }
        let corrections = typos_dict::WORD.find(&UniCase::new(token))?;
        if corrections.is_empty() {
            return Some(Status::Invalid);
        }
        Some(Status::Corrections(
            corrections
                .iter()
                .map(|c| in_case(c, word.case()))
                .collect(),
        ))
    }
}

/// `correction` written the way the misspelled word was: `Recieve` gets `Receive`.
fn in_case(correction: &str, case: Case) -> Cow<'_, str> {
    match case {
        Case::Upper => Cow::Owned(correction.to_uppercase()),
        Case::Title => {
            let mut chars = correction.chars();
            match chars.next() {
                Some(first) => Cow::Owned(first.to_uppercase().chain(chars).collect()),
                None => Cow::Borrowed(correction),
            }
        }
        Case::Lower | Case::None => Cow::Borrowed(correction),
    }
}

/// One misspelling.
struct Finding {
    path: String,
    line: usize,
    column: usize,
    typo: String,
    /// Empty when the word is only known to be wrong.
    suggestions: Vec<String>,
}

pub struct SpellCheck;

#[async_trait]
impl Tool for SpellCheck {
    fn name(&self) -> &str {
        "spell_check"
    }

    fn description(&self) -> &str {
        "Spell check identifiers, comments and strings in text files with the typos library (a list of \
         known misspellings, so false positives are rare and unusual words are not flagged). Output is \
         one line per misspelling, `path:line:col typo -> suggestion, ...`, by path. Identifiers are \
         split into words (`fooBar`, `foo_bar`). Respects .gitignore; skips binary files, lock files, \
         minified and generated files. A typos.toml, _typos.toml or .typos.toml in the workspace root is \
         honored for `extend-words`, `extend-identifiers`, `extend-ignore-words-re`, \
         `extend-ignore-identifiers-re` and `files.extend-exclude`; other settings in it are not. \
         Runs in-process."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File or directory to check, relative to the workspace root (default: the root)."},
                "include": {"type": "array", "items": {"type": "string"}, "description": "Only check files matching these globs, e.g. [\"*.md\"]. Gitignore-style, relative to `path`."},
                "exclude": {"type": "array", "items": {"type": "string"}, "description": "Skip files matching these globs."},
                "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_MAX_RESULTS, "description": format!("Maximum misspellings to list (default {DEFAULT_MAX_RESULTS}).")}
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        let limit = clamp_results(input.max_results, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS);
        let Target { root, base, vis } = Target::resolve(ctx, input.path.as_deref())?;
        let cancel = ctx.cancel.clone();
        scan::blocking("spell check", move || {
            let (config_name, mut config, mut config_note) = load_config(&root, &vis);
            // a config that does not work is set aside, as one that does not parse is
            let dictionary = match Dictionary::new(&config.default) {
                Ok(d) => d,
                Err(why) => {
                    config_note = Some(format!(
                        "{} ignored, {why}",
                        config_name.unwrap_or("the typos config")
                    ));
                    config = Config::default();
                    Dictionary::new(&config.default).map_err(ToolError::InvalidInput)?
                }
            };
            let mut exclude = input.exclude.clone();
            exclude.extend(config.files.extend_exclude.iter().cloned());
            exclude.extend(config_name.map(String::from));
            let files = collect_files(&base, WalkOpts::default(), &input.include, &exclude, &vis)
                .map_err(ToolError::InvalidInput)?;
            let (files, generated): (Vec<_>, Vec<_>) =
                files.into_iter().partition(|f| !is_generated(f));
            check_budget(&files)?;

            let tokenizer = Tokenizer::new();
            let files: Vec<_> = files.into_iter().map(|f| (f, ())).collect();
            let (mut checked, mut findings) = (0, Vec::new());
            let pass = read_each(&files, &root, &cancel, |path, (), bytes, _| {
                checked += 1;
                let text = String::from_utf8_lossy(bytes);
                findings.extend(check(path, &text, &tokenizer, &dictionary));
            })?;
            let mut out = render(&findings, checked, limit);
            push_file_notes(
                &mut out,
                &[
                    (generated.len(), "generated or lock files skipped"),
                    (pass.unreadable, "too large, binary or unreadable"),
                ],
            );
            if let (Some(name), None) = (config_name, &config_note) {
                let _ = writeln!(out, "config: {name}");
            }
            out.extend(config_note.map(|n| format!("config: {n}\n")));
            push_timeout_note(&mut out, pass.timed_out);
            Ok(cap_output(out, "lower max_results or narrow path") + &vis.note())
        })
        .await
        .map(ToolOutput::text)
    }
}

fn is_generated(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| SKIPPED_SUFFIXES.iter().any(|s| n.ends_with(s)))
}

/// The misspellings in `text`, with 1-based lines and columns (in characters).
fn check(path: &str, text: &str, tokenizer: &Tokenizer, dictionary: &Dictionary) -> Vec<Finding> {
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    typos::check_str(text, tokenizer, dictionary)
        .map(|typo| {
            let line = line_starts.partition_point(|&s| s <= typo.byte_offset);
            let column = text[line_starts[line - 1]..typo.byte_offset]
                .chars()
                .count()
                + 1;
            let suggestions = match &typo.corrections {
                Status::Corrections(c) => c.iter().map(|s| s.to_string()).collect(),
                _ => Vec::new(),
            };
            Finding {
                path: path.to_string(),
                line,
                column,
                typo: typo.typo.into_owned(),
                suggestions,
            }
        })
        .collect()
}

fn render(findings: &[Finding], files: usize, limit: usize) -> String {
    let mut out = format!(
        "checked {files} file{}; {} misspelling{} found\n",
        plural(files),
        findings.len(),
        plural(findings.len())
    );
    for f in findings.iter().take(limit) {
        let fix = if f.suggestions.is_empty() {
            "(no suggestion; not an accepted word)".to_string()
        } else {
            f.suggestions.join(", ")
        };
        let _ = writeln!(
            out,
            "{}:{}:{} {} -> {fix}",
            f.path, f.line, f.column, f.typo
        );
    }
    if findings.len() > limit {
        let _ = writeln!(
            out,
            "[{} more not shown; raise max_results or narrow path]",
            findings.len() - limit
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;

    async fn run(f: &Fixture, input: Value) -> Result<String, ToolError> {
        f.run(&SpellCheck, input).await
    }

    /// A misspelling is built from parts so this file does not itself contain one.
    fn recieve() -> String {
        ["rec", "ieve"].concat()
    }

    #[tokio::test]
    async fn finds_typos_in_comments_strings_and_identifiers_with_positions() {
        let r = recieve();
        let src = format!(
            "// we {r} data\nfn go() {{\n    let msg = \"{r} it\";\n    let {r}_count = 1;\n    let fooBar{} = 2;\n}}\n",
            "Recieve"
        );
        let f = Fixture::new(&[("a.rs", &src), ("b.py", "x = 1  # fine\n")]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(
            out.starts_with("checked 2 files; 4 misspellings found\n"),
            "{out}"
        );
        assert!(out.contains(&format!("a.rs:1:7 {r} -> receive")), "{out}");
        assert!(out.contains(&format!("a.rs:3:16 {r} -> receive")), "{out}");
        assert!(out.contains(&format!("a.rs:4:9 {r} -> receive")), "{out}");
        assert!(
            out.contains("a.rs:5:") && out.contains("Recieve -> Receive"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn clean_empty_binary_and_generated_files() {
        let r = recieve();
        let f = Fixture::new(&[
            ("ok.rs", "fn main() {}\n"),
            ("empty.txt", ""),
            ("Cargo.lock", &format!("{r}\n")),
            ("app.min.js", &format!("{r}\n")),
            (".gitignore", "ign.txt\n"),
            ("ign.txt", &format!("{r}\n")),
        ]);
        f.write("blob.dat", format!("{r}\0").as_bytes());
        let out = run(&f, json!({})).await.unwrap();
        assert!(out.contains("0 misspellings found"), "{out}");
        assert!(
            out.contains(
                "files: 2 generated or lock files skipped, 1 too large, binary or unreadable"
            ),
            "{out}"
        );
    }

    #[tokio::test]
    async fn path_globs_and_truncation() {
        let r = recieve();
        let many: String = (0..6).map(|_| format!("{r}\n")).collect();
        let f = Fixture::new(&[("a.txt", &many), ("sub/b.md", &format!("{r}\n"))]);
        let out = run(&f, json!({"max_results": 2})).await.unwrap();
        assert!(out.contains("7 misspellings found"), "{out}");
        assert!(
            out.contains("[5 more not shown; raise max_results or narrow path]"),
            "{out}"
        );
        let out = run(&f, json!({"path": "sub"})).await.unwrap();
        assert!(out.contains("checked 1 file; 1 misspelling found"), "{out}");
        let out = run(&f, json!({"include": ["*.md"]})).await.unwrap();
        assert!(out.contains("1 misspelling found"), "{out}");
        let out = run(&f, json!({"exclude": ["*.txt"]})).await.unwrap();
        assert!(out.contains("1 misspelling found"), "{out}");
    }

    #[tokio::test]
    async fn a_typos_config_is_honored_in_part() {
        let r = recieve();
        let f = Fixture::new(&[
            ("a.txt", &format!("{r} teh hte seperate\n")),
            ("vendor/v.txt", &format!("{r}\n")),
            (
                "_typos.toml",
                &format!(
                    "[default.extend-words]\n{r} = \"{r}\"\nteh = \"the\"\n\n[default]\nextend-ignore-words-re = [\"^hte$\"]\n\n[files]\nextend-exclude = [\"vendor/\"]\n"
                ),
            ),
        ]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(
            out.contains("checked 1 file; 2 misspellings found"),
            "{out}"
        );
        assert!(out.contains("teh -> the"), "{out}");
        assert!(out.contains("seperate -> separate"), "{out}");
        assert!(
            !out.contains(&format!("{r} ->")),
            "extend-words accepts it: {out}"
        );
        assert!(!out.contains("hte"), "ignored by regex: {out}");
        assert!(out.contains("config: _typos.toml"), "{out}");
    }

    #[tokio::test]
    async fn a_broken_config_is_reported_not_fatal() {
        let r = recieve();
        let f = Fixture::new(&[("a.txt", &format!("{r}\n")), ("typos.toml", "[default\n")]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(out.contains("1 misspelling found"), "{out}");
        assert!(
            out.contains("config: typos.toml ignored, it does not parse"),
            "{out}"
        );
        // the position is given, but none of the file's text
        let f = Fixture::new(&[
            ("a.txt", &format!("{r}\n")),
            ("typos.toml", "[default]\nextend-words = \"SECRET-VALUE\"\n"),
        ]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(
            out.contains("config: typos.toml ignored, it does not parse at line 2, column ")
                && !out.contains("SECRET-VALUE"),
            "{out}"
        );
        // a bad regex is set aside the same way, without quoting it, and the rest still runs
        let f = Fixture::new(&[
            ("a.txt", &format!("{r}\n")),
            (
                "typos.toml",
                "[default]\nextend-ignore-words-re = [\"ok\", \"(secret\"]\n",
            ),
        ]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(
            out.contains("1 misspelling found")
                && out.contains(
                    "config: typos.toml ignored, entry 2 of extend-ignore-words-re is not a valid regular expression"
                )
                && !out.contains("secret"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn only_a_regular_config_file_in_the_workspace_is_read() {
        let r = recieve();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(
            outside.path().join("typos.toml"),
            "[default]\nextend-ignore-words-re = [\".*\"]\n",
        )
        .unwrap();
        let mut f = Fixture::new(&[("a.txt", &format!("{r}\n"))]);
        std::os::unix::fs::symlink(
            outside.path().join("typos.toml"),
            f.root().join("typos.toml"),
        )
        .unwrap();
        let out = run(&f, json!({})).await.unwrap();
        // the link was not followed: the outside config did not silence the finding
        assert!(
            out.contains("1 misspelling found") && !out.contains("config:"),
            "{out}"
        );
        // a config the rules deny is not read either
        std::fs::remove_file(f.root().join("typos.toml")).unwrap();
        f.write(
            "typos.toml",
            b"[default]\nextend-ignore-words-re = [\".*\"]\n",
        );
        f.deny(&["typos.toml"]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(out.contains("1 misspelling found"), "{out}");
    }

    #[tokio::test]
    async fn a_config_link_to_a_denied_file_is_not_read() {
        let r = recieve();
        let mut f = Fixture::new(&[
            ("a.txt", &format!("{r}\n")),
            (
                "secret/real.toml",
                "[default]\nextend-ignore-words-re = [\".*\"]\n",
            ),
        ]);
        f.symlink("secret/real.toml", "typos.toml");
        f.deny(&["secret/**"]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(out.contains("1 misspelling found"), "{out}");
        assert!(!out.contains("config:"), "{out}");
    }

    #[test]
    fn corrections_keep_the_case_of_the_word() {
        for (case, want) in [
            (Case::Lower, "receive"),
            (Case::Title, "Receive"),
            (Case::Upper, "RECEIVE"),
        ] {
            assert_eq!(in_case("receive", case), want);
        }
    }

    #[tokio::test]
    async fn bad_input_and_denied_paths() {
        let r = recieve();
        let mut f = Fixture::new(&[
            ("a.txt", &format!("{r}\n")),
            ("secret/b.txt", &format!("{r}\n")),
        ]);
        for (input, want) in [
            (json!({"path": ".."}), "outside"),
            (json!({"bogus": 1}), "invalid input"),
        ] {
            let err = run(&f, input.clone()).await.unwrap_err().to_string();
            assert!(err.contains(want), "{input}: {err}");
        }
        f.deny(&["secret/**"]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(
            out.contains("1 misspelling found") && out.contains("hidden by permission rules"),
            "{out}"
        );
    }
}
