//! `scan_secrets`: find hard-coded credentials in files, or in the lines the uncommitted
//! changes add. Values are redacted in the output, so a finding never leaks the secret
//! into the conversation.

use crate::git::added_lines;
use crate::limits::cap_output;
use crate::secrets::{ALLOW_MARKER, Finding, scan_lines};
use crate::walk::{SCAN_WALK, Target, clamp_results, collect_files, is_scannable, shown};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput, plural};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub const DEFAULT_MAX_RESULTS: usize = 100;
pub const MAX_MAX_RESULTS: usize = 1000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: Option<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    diff: bool,
    max_results: Option<usize>,
}

pub struct ScanSecrets;

/// Findings per workspace-relative path, plus how many files were looked at.
struct Scan {
    files: usize,
    findings: BTreeMap<String, Vec<Finding>>,
}

#[async_trait]
impl Tool for ScanSecrets {
    fn name(&self) -> &str {
        "scan_secrets"
    }

    fn description(&self) -> &str {
        "Scan for hard-coded secrets: cloud and API keys (AWS, GitHub, GitLab, Slack, Stripe, Google, \
         OpenAI, Anthropic), private key headers, JWTs and `password = \"...\"` style assignments. \
         By default scans files in the workspace (respecting .gitignore); with diff=true scans only \
         the lines added by the uncommitted changes (staged, unstaged and new files). Reports rule, \
         path:line and a redacted preview: known formats show their first few characters and the \
         length, `password = \"...\"` style findings only the length; the whole value is never shown. Heuristic: expect rare \
         false positives and misses. Add the comment `codeforme:allow-secret` to a line to accept it."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File or directory to scan, relative to the workspace root (default: the root)."},
                "include": {"type": "array", "items": {"type": "string"}, "description": "Only scan files matching these globs (not with diff)."},
                "exclude": {"type": "array", "items": {"type": "string"}, "description": "Skip files matching these globs (not with diff)."},
                "diff": {"type": "boolean", "description": "Only scan lines added by the uncommitted git changes."},
                "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_MAX_RESULTS, "description": format!("Maximum findings to list (default {DEFAULT_MAX_RESULTS}).")}
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        if input.diff && (!input.include.is_empty() || !input.exclude.is_empty()) {
            return Err(ToolError::InvalidInput(
                "include and exclude cannot be combined with diff; narrow it with path".into(),
            ));
        }
        let limit = clamp_results(input.max_results, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS);
        let ctx = ctx.clone();
        tokio::task::spawn_blocking(move || {
            let (scan, note) = if input.diff {
                scan_diff(&ctx, &input)?
            } else {
                scan_files(&ctx, &input)?
            };
            Ok(cap_output(
                render(&scan, limit, input.diff),
                "lower max_results or narrow path",
            ) + &note)
        })
        .await
        .map_err(|e| ToolError::Failed(format!("secret scan task failed: {e}")))?
        .map(ToolOutput::text)
    }
}

fn scan_diff(ctx: &ToolContext, input: &Input) -> Result<(Scan, String), ToolError> {
    let (added, note) = added_lines(ctx, input.path.as_deref())?;
    let mut by_file: BTreeMap<&str, Vec<(usize, &str)>> = BTreeMap::new();
    for l in &added {
        by_file
            .entry(&l.path)
            .or_default()
            .push((l.line, l.text.as_str()));
    }
    let mut scan = Scan {
        files: by_file.len(),
        findings: BTreeMap::new(),
    };
    for (path, lines) in by_file {
        let found = scan_lines(lines);
        if !found.is_empty() {
            scan.findings.insert(path.to_string(), found);
        }
    }
    Ok((scan, note))
}

fn scan_files(ctx: &ToolContext, input: &Input) -> Result<(Scan, String), ToolError> {
    let Target { root, base, vis } = Target::resolve(ctx, input.path.as_deref())?;
    let files = collect_files(&base, SCAN_WALK, &input.include, &input.exclude, &vis)
        .map_err(ToolError::InvalidInput)?;
    let mut scan = Scan {
        files: 0,
        findings: BTreeMap::new(),
    };
    for file in files.iter().filter(|f| is_scannable(f)) {
        scan.files += 1;
        // Unreadable or non-text files are skipped like binaries.
        let Ok(bytes) = std::fs::read(file) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let found = scan_lines(text.lines().enumerate().map(|(i, l)| (i + 1, l)));
        if !found.is_empty() {
            scan.findings.insert(shown(&root, file), found);
        }
    }
    Ok((scan, vis.note()))
}

fn render(scan: &Scan, limit: usize, diff: bool) -> String {
    let total: usize = scan.findings.values().map(Vec::len).sum();
    let what = if diff { "changed file" } else { "file" };
    let mut out = format!(
        "scanned {} {what}{}; {total} possible secret{} found\n",
        scan.files,
        plural(scan.files),
        plural(total),
    );
    if total == 0 {
        return out;
    }
    out.push_str(&format!(
        "(values are redacted; mark a false positive with `{ALLOW_MARKER}`)\n"
    ));
    let mut shown = 0;
    for (path, findings) in &scan.findings {
        for f in findings {
            if shown == limit {
                out.push_str(&format!(
                    "[{} more not shown; raise max_results or narrow path]\n",
                    total - limit
                ));
                return out;
            }
            out.push_str(&format!("{} {path}:{} {}\n", f.rule, f.line, f.preview));
            shown += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;
    use std::path::Path;

    /// Built at runtime so the repository never contains a literal token.
    fn aws_key() -> String {
        ["AK", "IA", "QWERTYUIOPASDFGH"].concat()
    }

    fn generic(value: &str) -> String {
        ["pass", "word = \"", value, "\"\n"].concat()
    }

    async fn run(f: &Fixture, input: Value) -> Result<String, ToolError> {
        f.run(&ScanSecrets, input).await
    }

    fn fixture() -> Fixture {
        Fixture::new(&[
            ("src/config.rs", &format!("let k = \"{}\";\n", aws_key())),
            ("src/db.py", &generic("aZ3kQ9xLm2PvR8sT")),
            ("src/clean.rs", "fn main() {}\n"),
            (".env", &generic("aZ3kQ9xLm2PvR8sT")),
            ("ok.txt", &format!("{} # {ALLOW_MARKER}\n", aws_key())),
        ])
    }

    #[tokio::test]
    async fn reports_rule_location_and_redacted_preview() {
        let out = run(&fixture(), json!({})).await.unwrap();
        assert!(
            out.contains("scanned 5 files; 3 possible secrets found"),
            "{out}"
        );
        assert!(
            out.contains("aws-access-key-id src/config.rs:1 AKIA… (20 chars)"),
            "{out}"
        );
        assert!(
            out.contains("generic-secret src/db.py:1 … (16 chars)"),
            "{out}"
        );
        assert!(
            out.contains("generic-secret .env:1"),
            "hidden files are scanned: {out}"
        );
        assert!(!out.contains("QWERTYUIOP"), "secret leaked: {out}");
        assert!(!out.contains("m2PvR8sT"), "secret leaked: {out}");
        assert!(!out.contains("ok.txt:"), "allow marker ignored: {out}");
    }

    #[tokio::test]
    async fn path_and_globs_narrow_the_scan() {
        let f = fixture();
        let out = run(&f, json!({"path": "src/config.rs"})).await.unwrap();
        assert!(
            out.contains("scanned 1 file; 1 possible secret found"),
            "{out}"
        );
        let out = run(&f, json!({"include": ["*.py"]})).await.unwrap();
        assert!(
            out.contains("generic-secret") && !out.contains("aws-"),
            "{out}"
        );
        let out = run(&f, json!({"exclude": ["src/**", ".env"]}))
            .await
            .unwrap();
        assert!(out.contains("0 possible secrets"), "{out}");
    }

    #[tokio::test]
    async fn clean_workspace_and_skipped_files() {
        let f = Fixture::new(&[("a.rs", "fn main() {}\n"), (".gitignore", "secret.env\n")]);
        f.write("secret.env", generic("aZ3kQ9xLm2PvR8sT").as_bytes());
        let mut bin = aws_key().into_bytes();
        bin.push(0);
        f.write("blob.bin", &bin);
        let out = run(&f, json!({})).await.unwrap();
        assert!(out.contains("0 possible secrets"), "{out}");
        assert!(!out.contains("redacted"), "{out}");
    }

    #[tokio::test]
    async fn max_results_truncates_with_a_note() {
        let many: String = (0..5).map(|_| format!("{}\n", aws_key())).collect();
        let f = Fixture::new(&[("k.txt", &many)]);
        let out = run(&f, json!({"max_results": 2})).await.unwrap();
        assert_eq!(out.matches("aws-access-key-id").count(), 2, "{out}");
        assert!(out.contains("3 more not shown"), "{out}");
    }

    #[tokio::test]
    async fn bad_input_is_refused() {
        let f = fixture();
        for (input, want) in [
            (json!({"path": ".."}), "outside"),
            (json!({"path": "nope"}), "no such file"),
            (json!({"bogus": true}), "invalid input"),
            (
                json!({"diff": true, "include": ["*.rs"]}),
                "cannot be combined",
            ),
        ] {
            let err = run(&f, input).await.unwrap_err().to_string();
            assert!(err.contains(want), "{err}");
        }
    }

    #[tokio::test]
    async fn diff_mode_needs_a_git_repository() {
        let err = run(&fixture(), json!({"diff": true})).await.unwrap_err();
        assert!(
            err.to_string().contains("not inside a git repository"),
            "{err}"
        );
    }

    /// Test fixtures must be built from fragments: this repository's own sources (tracked,
    /// non-ignored files) must scan clean, or push protection would reject the commit.
    #[tokio::test]
    async fn this_repository_contains_no_secrets() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let ctx = ToolContext::new(repo);
        let out = ScanSecrets.call(json!({}), &ctx).await.unwrap().content;
        assert!(out.contains("0 possible secrets"), "{out}");
        let files: usize = out.split_whitespace().nth(1).unwrap().parse().unwrap();
        assert!(files > 50, "scan looked at too few files: {out}");
    }

    #[tokio::test]
    async fn denied_paths_are_hidden() {
        let mut f = fixture();
        f.deny(&["src/**", ".env"]);
        let out = run(&f, json!({})).await.unwrap();
        assert!(out.contains("0 possible secrets"), "{out}");
        assert!(out.contains("hidden by permission rules"), "{out}");
    }
}
