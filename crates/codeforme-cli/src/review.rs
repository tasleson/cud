//! The review step: the prompt for a review turn, the range it covers, and the machine-readable
//! summary the model ends its review with. Used by the TUI's `/review` and by
//! `codeforme review`, so both ask the model for exactly the same thing.

use crate::ReviewArgs;
use crate::config::Config;
use crate::run::{Job, execute};
use crate::setup::Resume;
use anyhow::Result;
use codeforme_core::{PathFilter, REVIEW_CHECKLIST, REVIEW_PROMPT_PREFIX, ToolContext};
use codeforme_perm::{LintAccess, Mode, Policy, escape_control};
use codeforme_tools::{ChangeScope, ChangedFile, changed_files};
use serde::Deserialize;
use std::fmt::Write;
use std::process::ExitCode;
use std::sync::Arc;

/// Exit status when `--fail-on` finds findings at or above its severity.
pub const EXIT_FINDINGS: u8 = 3;
/// Exit status when `--fail-on` was given but the review ended without a usable summary.
pub const EXIT_NO_SUMMARY: u8 = 4;
/// Info string of the fenced block that closes a review.
pub const SUMMARY_FENCE: &str = "review-summary";
/// Changed files listed in the prompt; the model can ask git for the rest.
const MAX_LISTED_FILES: usize = 100;
/// Name of the file whose change calls for a dependency audit.
const LOCKFILE: &str = "Cargo.lock";
const HEAD: &str = "HEAD";
const SHORT_ID_LEN: usize = 12;

/// How serious a finding is. Ordered, most serious first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub enum Severity {
    /// Must be fixed before the change is merged: a bug, a vulnerability, data loss, a broken build.
    Blocker,
    /// Should be fixed: a design, maintainability or error handling problem.
    Important,
    /// Minor.
    Nit,
}

/// The counts the model reports at the end of a review. Other keys are ignored: a model
/// that adds a `total` has still said how many findings there are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Summary {
    pub blocker: u32,
    pub important: u32,
    pub nit: u32,
}

impl Summary {
    /// How many findings are at least as serious as `severity`.
    pub fn at_or_above(&self, severity: Severity) -> u32 {
        let counts = [self.blocker, self.important, self.nit];
        counts[..=severity as usize].iter().sum()
    }
}

/// The last `review-summary` block in `text`, if it is valid JSON with all three counts.
/// The opening fence must be a line of its own (`review-summaryX` does not count).
pub fn parse_summary(text: &str) -> Option<Summary> {
    let opening = format!("```{SUMMARY_FENCE}");
    let mut start = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        offset += line.len();
        if line.trim_end_matches(['\n', '\r']) == opening {
            start = Some(offset);
        }
    }
    let body = text[start?..].split("```").next()?;
    serde_json::from_str(body.trim()).ok()
}

/// What `--fail-on` makes of a finished review.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    /// This many findings at or above the threshold.
    Findings(u32),
    /// The review did not end with a usable summary.
    NoSummary,
}

pub fn verdict(fail_on: Option<Severity>, summary: Option<Summary>) -> Verdict {
    let Some(threshold) = fail_on else {
        return Verdict::Pass;
    };
    match summary.map(|s| s.at_or_above(threshold)) {
        None => Verdict::NoSummary,
        Some(0) => Verdict::Pass,
        Some(n) => Verdict::Findings(n),
    }
}

/// What a review looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Uncommitted work (staged, unstaged and untracked) against HEAD.
    WorkTree,
    /// git's `from..to`: what `to` has that `from` lacks, measured from their merge base.
    Range { from: String, to: String },
    /// What one commit changed, against its first parent (or nothing, for a root commit).
    Commit { rev: String },
}

/// Characters that cannot appear in a revision given to the review: they would break out of
/// the quoting in the prompt, and git does not allow most of them in a name anyway.
fn bad_revision_char(c: char) -> bool {
    c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '`' | '\\')
}

impl Scope {
    /// `None`: the work tree. `A..B`: git's range (an empty side is HEAD). A single
    /// revision: the change that commit made.
    pub fn parse(range: Option<&str>) -> Result<Scope, String> {
        let Some(range) = range else {
            return Ok(Scope::WorkTree);
        };
        if range.is_empty() || range.starts_with('-') || range.contains(bad_revision_char) {
            return Err(format!(
                "`{}` is not a revision range (use `A..B` or one commit)",
                escape_control(range, false)
            ));
        }
        if range.contains("...") {
            return Err("three-dot ranges are not supported; use `A..B`".into());
        }
        let side = |s: &str| {
            if s.is_empty() {
                Ok(HEAD.to_string())
            } else if s.starts_with('-') || s.contains("..") {
                Err(format!(
                    "`{range}` is not a revision range (use `A..B` or one commit)"
                ))
            } else {
                Ok(s.to_string())
            }
        };
        Ok(match range.split_once("..") {
            Some((from, to)) => Scope::Range {
                from: side(from)?,
                to: side(to)?,
            },
            None => Scope::Commit {
                rev: range.to_string(),
            },
        })
    }

    fn describe(&self, base: Option<&str>) -> String {
        let at = base.map_or(String::new(), |b| format!(" ({})", short(b)));
        match self {
            Scope::WorkTree => {
                "the uncommitted changes in the working tree (staged, unstaged and untracked files) compared with HEAD".into()
            }
            Scope::Range { from, to } => format!(
                "the changes on `{to}` that `{from}` does not have (git `{from}..{to}`: `{to}` compared with its merge base with `{from}`{at})"
            ),
            Scope::Commit { rev } => format!(
                "the changes made by commit `{rev}`, compared with its first parent{at}"
            ),
        }
    }

    fn as_change_scope(&self) -> ChangeScope<'_> {
        match self {
            Scope::WorkTree => ChangeScope::WorkTree,
            Scope::Range { from, to } => ChangeScope::Range { from, to },
            Scope::Commit { rev } => ChangeScope::Commit { rev },
        }
    }

    /// The revision the change ends at.
    fn target(&self) -> Option<&str> {
        match self {
            Scope::WorkTree => None,
            Scope::Range { to, .. } => Some(to),
            Scope::Commit { rev } => Some(rev),
        }
    }
}

fn short(id: &str) -> String {
    format!("`{}`", &id[..id.len().min(SHORT_ID_LEN)])
}

/// Whether there is anything to review, and the prompt when there is.
#[derive(Debug, PartialEq, Eq)]
pub enum Prepared {
    /// Nothing changed: no model call is made.
    Nothing(String),
    Ready(String),
}

/// `"a", "b"` with every character that could end or alter a quoted string escaped.
fn quoted_list(files: &[&ChangedFile]) -> String {
    files
        .iter()
        .map(|f| {
            let mut q = String::from("\"");
            for c in f.path.chars() {
                match c {
                    '\\' => q.push_str("\\\\"),
                    '"' => q.push_str("\\\""),
                    c => q.push_str(&escape_control(c.encode_utf8(&mut [0; 4]), false)),
                }
            }
            q.push('"');
            q
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The prompt for a review turn. Pure, so it can be tested without a repository.
/// `base` is the id the revisions are compared against (see `Changes::base`). Without
/// `lint_allowed` the model is told not to call `lint` and to say it was skipped.
pub fn build_prompt(
    scope: &Scope,
    files: &[ChangedFile],
    base: Option<&str>,
    lint_allowed: bool,
) -> String {
    let mut p = format!(
        "{REVIEW_PROMPT_PREFIX}Review {}. This is a review only: do not edit, create or delete any files (the edit tools and bash are disabled for this turn). \
         Report what you find and how to fix it; do not fix it.\n\n",
        scope.describe(base)
    );
    let legend = match scope {
        Scope::WorkTree => "A added, M modified, D deleted, R renamed",
        _ => "A added, M modified, D deleted",
    };
    let _ = writeln!(p, "Changed files ({}):", files.len());
    for f in files.iter().take(MAX_LISTED_FILES) {
        let _ = writeln!(p, "  {} {}", f.status, escape_control(&f.path, false));
    }
    if files.len() > MAX_LISTED_FILES {
        let _ = writeln!(
            p,
            "  ... and {} more ({legend})",
            files.len() - MAX_LISTED_FILES
        );
    } else {
        let _ = writeln!(p, "  ({legend})");
    }
    p.push_str("\nHow to read the change:\n");
    match scope {
        Scope::WorkTree => p.push_str(
            "- git_diff with staged=true (index against HEAD), and git_diff with no arguments (work tree against index). \
             Untracked files (A) have no diff: read them with read_file.\n",
        ),
        Scope::Range { .. } | Scope::Commit { .. } => {
            let from = base.unwrap_or(HEAD);
            let to = scope.target().unwrap_or(HEAD);
            let _ = writeln!(
                p,
                "- git_diff with from=\"{from}\" and to=\"{to}\"; git_log shows the commit messages."
            );
        }
    }
    p.push_str(
        "- Read the surrounding code with read_file and grep where the diff alone is not enough.\n",
    );
    let alive: Vec<&ChangedFile> = files.iter().filter(|f| f.status != 'D').collect();
    p.push_str("\nRun these checks on the changed files (a tool that is denied or fails: say which check you could not run):\n");
    p.push_str("- find_duplicates on the directories that contain changed files.\n");
    match scope {
        Scope::WorkTree => p.push_str("- scan_secrets with diff=true.\n"),
        Scope::Range { .. } | Scope::Commit { .. } => p.push_str(
            "- scan_secrets on the changed files (use `include`); diff=true only covers uncommitted changes.\n",
        ),
    }
    p.push_str("- code_metrics on the changed source files.\n");
    p.push_str("- find_risky_code, find_todos and spell_check on the changed files (use `path` or `include`).\n");
    if !lint_allowed {
        p.push_str(
            "- lint: not available in this review (it runs the project's own code and the review was not started with --lint). \
             Do not call it; say in the report that lint was not run.\n\
             - lsp_definition, lsp_references, lsp_hover, lsp_diagnostics: not available either, for the same reason; do not call them.\n",
        );
    } else if alive.is_empty() {
        p.push_str("- lint: skip it, no file remains.\n");
    } else {
        let listed: Vec<&ChangedFile> = alive.iter().take(MAX_LISTED_FILES).copied().collect();
        let _ = writeln!(p, "- lint with files=[{}].", quoted_list(&listed));
    }
    if files.iter().any(|f| f.path == LOCKFILE) {
        let _ = writeln!(p, "- audit_dependencies, because {LOCKFILE} changed.");
    } else {
        let _ = writeln!(
            p,
            "- Do not run audit_dependencies: {LOCKFILE} did not change."
        );
    }
    p.push('\n');
    p.push_str(REVIEW_CHECKLIST);
    let _ = write!(
        p,
        "\n\nReport findings ranked by severity: blocker (must fix before merging: a bug, vulnerability, data loss or broken build), \
         important (should fix: design, maintainability, missing error handling), nit (minor). For each give the severity, \
         file:line, the problem and a suggested fix. If there are no findings, say so.\n\n\
         End the review with exactly one fenced block holding the number of findings you reported at each severity, \
         and nothing after it:\n```{SUMMARY_FENCE}\n{{\"blocker\": 0, \"important\": 0, \"nit\": 0}}\n```\n"
    );
    p
}

/// Look at what changed and build the prompt, or report that there is nothing to review.
/// The check is local (git), so no tokens are spent on an empty change.
pub fn prepare(
    ctx: &ToolContext,
    range: Option<&str>,
    lint_allowed: bool,
) -> Result<Prepared, String> {
    let scope = Scope::parse(range)?;
    let changes = changed_files(ctx, scope.as_change_scope()).map_err(|e| match &scope {
        Scope::WorkTree => e.to_string(),
        _ => format!("cannot review `{}`: {e}", range.unwrap_or_default()),
    })?;
    if changes.files.is_empty() {
        let what = match &scope {
            Scope::WorkTree => "no uncommitted changes".to_string(),
            Scope::Range { from, to } => format!("`{to}` has no changes that `{from}` lacks"),
            Scope::Commit { rev } => format!("commit `{rev}` changes nothing"),
        };
        return Ok(Prepared::Nothing(format!("nothing to review: {what}")));
    }
    Ok(Prepared::Ready(build_prompt(
        &scope,
        &changes.files,
        changes.base.as_deref(),
        lint_allowed,
    )))
}

/// [`prepare`] for the current directory, hiding what the permission rules deny.
pub fn prepare_here(
    config: &Config,
    range: Option<&str>,
    lint_allowed: bool,
) -> Result<Prepared, String> {
    let root = std::env::current_dir().map_err(|e| e.to_string())?;
    let policy =
        Policy::new(config.permissions.clone(), Mode::Normal).map_err(|e| e.to_string())?;
    let filter: Arc<dyn PathFilter> = policy.path_filter("git_diff");
    prepare(
        &ToolContext::new(root).with_path_filter(filter),
        range,
        lint_allowed,
    )
}

/// `codeforme review`: the same turn as `/review`, run like `codeforme run` and with the
/// verdict as exit status. Nothing to review ends at once, without calling the model.
pub async fn review(config: Config, args: ReviewArgs) -> Result<ExitCode> {
    let prompt = match prepare_here(&config, args.range.as_deref(), args.lint) {
        Ok(Prepared::Ready(prompt)) => prompt,
        Ok(Prepared::Nothing(message)) => {
            println!("{message}");
            return Ok(ExitCode::SUCCESS);
        }
        Err(e) => anyhow::bail!(e),
    };
    let mode = if args.agent.yes {
        Mode::AutoYes
    } else {
        Mode::Normal
    };
    let job = Job {
        prompt: &prompt,
        agent: &args.agent,
        mode,
        resume: Resume::New,
        auto: false,
        review: Some(if args.lint {
            LintAccess::ByMode
        } else {
            LintAccess::Denied
        }),
    };
    let done = execute(config, job).await?;
    if !args.lint {
        eprintln!(
            "review: lint was skipped because it runs the project's own code; pass --lint to allow it"
        );
    }
    if done.code != 0 {
        return Ok(ExitCode::from(done.code));
    }
    let summary = parse_summary(&done.text);
    Ok(match verdict(args.fail_on, summary) {
        Verdict::Pass => ExitCode::SUCCESS,
        Verdict::Findings(n) => {
            eprintln!(
                "review: {n} finding{} at or above `{}`",
                codeforme_core::plural(n as usize),
                severity_name(args.fail_on)
            );
            ExitCode::from(EXIT_FINDINGS)
        }
        Verdict::NoSummary => {
            eprintln!(
                "review: the review did not end with a `{SUMMARY_FENCE}` block, so --fail-on cannot be applied"
            );
            ExitCode::from(EXIT_NO_SUMMARY)
        }
    })
}

fn severity_name(severity: Option<Severity>) -> String {
    severity
        .and_then(|s| clap::ValueEnum::to_possible_value(&s))
        .map_or_else(String::new, |v| v.get_name().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, status: char) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            status,
        }
    }

    #[test]
    fn ranges_are_parsed() {
        let rev = |from: &str, to: &str| {
            Ok(Scope::Range {
                from: from.into(),
                to: to.into(),
            })
        };
        let commit = |rev: &str| Ok(Scope::Commit { rev: rev.into() });
        let bad = |arg: &str| {
            Err(format!(
                "`{arg}` is not a revision range (use `A..B` or one commit)"
            ))
        };
        for (arg, want) in [
            (None, Ok(Scope::WorkTree)),
            (Some("main..HEAD"), rev("main", "HEAD")),
            (Some("v1.0..v1.1"), rev("v1.0", "v1.1")),
            (Some("abc123"), commit("abc123")),
            (Some("HEAD~2"), commit("HEAD~2")),
            (Some("..topic"), rev("HEAD", "topic")),
            (Some("main.."), rev("main", "HEAD")),
            (
                Some("a...b"),
                Err("three-dot ranges are not supported; use `A..B`".to_string()),
            ),
            (Some("--stat"), bad("--stat")),
            (Some("a b"), bad("a b")),
            (Some(""), bad("")),
            (Some("a..--stat"), bad("a..--stat")),
            (Some("a..b..c"), bad("a..b..c")),
            // quotes, backticks, backslashes and control characters cannot be quoted safely
            (Some("a\"b"), bad("a\"b")),
            (Some("main..HEAD\"; x"), bad("main..HEAD\"; x")),
            (Some("it's"), bad("it's")),
            (Some("a`b"), bad("a`b")),
            (Some("a\\b"), bad("a\\b")),
            (Some("a\x1b[2K"), bad("a\\x1b[2K")),
        ] {
            assert_eq!(Scope::parse(arg), want, "{arg:?}");
        }
    }

    #[test]
    fn the_prompt_names_the_scope_files_checks_and_summary() {
        let files = [
            file("src/a.rs", 'M'),
            file("old.rs", 'D'),
            file("notes.txt", 'A'),
        ];
        let p = build_prompt(&Scope::WorkTree, &files, None, true);
        for want in [
            "Review the uncommitted changes in the working tree",
            "do not edit, create or delete any files",
            "Changed files (3):\n  M src/a.rs\n  D old.rs\n  A notes.txt\n",
            "git_diff with staged=true",
            "- scan_secrets with diff=true.",
            "- lint with files=[\"src/a.rs\", \"notes.txt\"].",
            "Do not run audit_dependencies: Cargo.lock did not change.",
            "find_duplicates",
            "code_metrics",
            "- find_risky_code, find_todos and spell_check on the changed files",
            REVIEW_CHECKLIST,
            "blocker (must fix",
            "```review-summary\n{\"blocker\": 0, \"important\": 0, \"nit\": 0}\n```",
        ] {
            assert!(p.contains(want), "missing {want:?} in:\n{p}");
        }
        assert!(!p.contains("old.rs\"") && !p.contains("audit_dependencies, because"));
        // a range uses revisions; a lockfile change asks for the audit
        let range = Scope::parse(Some("main..HEAD")).unwrap();
        let base = "0123456789abcdef0123456789abcdef01234567";
        let p = build_prompt(&range, &[file("Cargo.lock", 'M')], Some(base), true);
        for want in [
            "Review the changes on `HEAD` that `main` does not have (git `main..HEAD`",
            "merge base with `main` (`0123456789ab`)",
            &format!("git_diff with from=\"{base}\" and to=\"HEAD\""),
            "(A added, M modified, D deleted)\n",
            "scan_secrets on the changed files (use `include`)",
            "- audit_dependencies, because Cargo.lock changed.",
        ] {
            assert!(p.contains(want), "missing {want:?} in:\n{p}");
        }
        assert!(!p.contains("scan_secrets with diff=true"));
        // without --lint the model is told not to call it
        let p = build_prompt(&range, &[file("a.rs", 'M')], Some(base), false);
        assert!(p.contains("- lint: not available in this review"), "{p}");
        assert!(
            p.contains("say in the report that lint was not run") && !p.contains("lint with files")
        );
        // only deleted files: nothing to lint
        let p = build_prompt(&range, &[file("gone.rs", 'D')], Some(base), true);
        assert!(p.contains("- lint: skip it, no file remains."), "{p}");
    }

    #[test]
    fn long_file_lists_and_odd_names_are_contained() {
        let many: Vec<ChangedFile> = (0..MAX_LISTED_FILES + 7)
            .map(|i| file(&format!("f{i}.rs"), 'M'))
            .collect();
        let p = build_prompt(&Scope::WorkTree, &many, None, true);
        assert!(p.contains(&format!("Changed files ({}):", many.len())));
        assert!(p.contains("... and 7 more"), "{p}");
        assert!(!p.contains(&format!("f{}.rs", MAX_LISTED_FILES)));
        let p = build_prompt(
            &Scope::WorkTree,
            &[file("a\x1b[2K\nb\"c\\d.rs", 'M')],
            None,
            true,
        );
        assert!(!p.contains('\x1b') && !p.contains("a\x1b"), "{p:?}");
        assert!(p.contains("a\\x1b[2K\\x0ab\\\"c\\\\d.rs"), "{p}");
    }

    #[test]
    fn the_summary_block_is_found_and_counted() {
        let block = |json: &str| format!("text\n```{SUMMARY_FENCE}\n{json}\n```\n");
        let ok = |blocker, important, nit| {
            Some(Summary {
                blocker,
                important,
                nit,
            })
        };
        for (text, want) in [
            (block(r#"{"blocker":1,"important":2,"nit":3}"#), ok(1, 2, 3)),
            (
                block(r#"{ "blocker": 0, "important": 0, "nit": 0 }"#),
                ok(0, 0, 0),
            ),
            // the last block wins
            (
                format!(
                    "{}{}",
                    block(r#"{"blocker":9,"important":9,"nit":9}"#),
                    block(r#"{"blocker":0,"important":1,"nit":0}"#)
                ),
                ok(0, 1, 0),
            ),
            (
                format!("```{SUMMARY_FENCE}\n{{\"blocker\":1,\"important\":0,\"nit\":0}}"),
                ok(1, 0, 0),
            ),
            (block(r#"{"blocker":1}"#), None),
            (block(r#"{"blocker":-1,"important":0,"nit":0}"#), None),
            // other keys are ignored
            (
                block(r#"{"blocker":1,"important":0,"nit":0,"total":1}"#),
                ok(1, 0, 0),
            ),
            // the fence line must be exactly the fence
            (
                format!("```{SUMMARY_FENCE}X\n{{\"blocker\":1,\"important\":0,\"nit\":0}}\n```\n"),
                None,
            ),
            (
                format!("```{SUMMARY_FENCE} \n{{\"blocker\":1,\"important\":0,\"nit\":0}}\n```\n"),
                None,
            ),
            (
                format!(
                    "```{SUMMARY_FENCE}\r\n{{\"blocker\":1,\"important\":0,\"nit\":0}}\r\n```\r\n"
                ),
                ok(1, 0, 0),
            ),
            // a look-alike fence after a good block is not a block
            (
                format!(
                    "{}```{SUMMARY_FENCE}X\n{{}}\n```\n",
                    block(r#"{"blocker":2,"important":0,"nit":0}"#)
                ),
                ok(2, 0, 0),
            ),
            (block("not json"), None),
            ("no block at all".to_string(), None),
            (
                "```json\n{\"blocker\":1,\"important\":0,\"nit\":0}\n```".to_string(),
                None,
            ),
        ] {
            assert_eq!(parse_summary(&text), want, "{text}");
        }
    }

    #[test]
    fn fail_on_compares_the_counts_with_the_threshold() {
        let s = |blocker, important, nit| {
            Some(Summary {
                blocker,
                important,
                nit,
            })
        };
        for (fail_on, summary, want) in [
            (None, None, Verdict::Pass),
            (None, s(5, 5, 5), Verdict::Pass),
            (Some(Severity::Blocker), s(0, 3, 4), Verdict::Pass),
            (Some(Severity::Blocker), s(2, 3, 4), Verdict::Findings(2)),
            (Some(Severity::Important), s(1, 3, 4), Verdict::Findings(4)),
            (Some(Severity::Important), s(0, 0, 4), Verdict::Pass),
            (Some(Severity::Nit), s(0, 0, 1), Verdict::Findings(1)),
            (Some(Severity::Nit), s(0, 0, 0), Verdict::Pass),
            (Some(Severity::Nit), None, Verdict::NoSummary),
        ] {
            assert_eq!(verdict(fail_on, summary), want, "{fail_on:?} {summary:?}");
        }
    }

    #[test]
    fn nothing_to_review_in_a_non_repository_is_an_error_not_a_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let e = prepare(&ToolContext::new(dir.path()), None, true).unwrap_err();
        assert!(e.contains("not inside a git repository"), "{e}");
    }

    #[test]
    fn a_range_in_a_repository_without_commits_is_an_error_naming_the_range() {
        let dir = tempfile::tempdir().unwrap();
        gix::init(dir.path()).unwrap();
        for range in ["HEAD", "..HEAD"] {
            let e = prepare(&ToolContext::new(dir.path()), Some(range), true).unwrap_err();
            assert!(
                e.starts_with(&format!("cannot review `{range}`")) && e.contains("no commits yet"),
                "{e}"
            );
        }
    }
}
