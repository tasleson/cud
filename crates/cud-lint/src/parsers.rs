//! One parser per linter, for its machine-readable output.

use crate::{RawDiagnostic, Severity};
use serde_json::Value;

fn text(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn number(v: &Value, key: &str) -> u32 {
    v.get(key)
        .and_then(Value::as_u64)
        .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX))
}

fn json(out: &str) -> Result<Option<Value>, String> {
    if out.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(out.trim())
        .map(Some)
        .map_err(|e| format!("its output is not JSON ({e})"))
}

/// Most macro expansions a span is followed through.
const MAX_EXPANSION_DEPTH: usize = 32;

/// Where a span was written by the user: for code a macro produced, the outermost call site
/// (the span of the invocation, which is in the user's file even when the macro and the
/// lint are not), else the span itself.
fn call_site(span: &Value) -> &Value {
    let mut cur = span;
    for _ in 0..MAX_EXPANSION_DEPTH {
        match cur.get("expansion").and_then(|e| e.get("span")) {
            Some(next) if next.is_object() => cur = next,
            _ => break,
        }
    }
    cur
}

/// `cargo clippy --message-format=json`: one JSON object per line; the compiler messages
/// carry the findings. A message needs a primary span to point at a place, so the
/// "N warnings emitted" and "aborting" summaries are dropped. A finding inside a macro's
/// expansion is placed at the macro's call site. Several targets that compile the same
/// file report the same finding more than once.
pub(crate) fn clippy(out: &str) -> Result<Vec<RawDiagnostic>, String> {
    let mut found: Vec<RawDiagnostic> = Vec::new();
    for line in out.lines().filter(|l| l.starts_with('{')) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(m) = v.get("message") else { continue };
        let severity = match m.get("level").and_then(Value::as_str) {
            Some("error" | "error: internal compiler error") => Severity::Error,
            Some("warning") => Severity::Warning,
            Some("note" | "help") => Severity::Info,
            _ => continue,
        };
        let primary = m.get("spans").and_then(Value::as_array).and_then(|s| {
            s.iter()
                .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
        });
        let Some(span) = primary.map(call_site) else {
            continue;
        };
        let d = RawDiagnostic {
            path: text(span, "file_name"),
            line: number(span, "line_start"),
            column: number(span, "column_start"),
            severity,
            rule: m
                .get("code")
                .and_then(|c| c.get("code"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            message: text(m, "message"),
        };
        if !found.contains(&d) {
            found.push(d);
        }
    }
    Ok(found)
}

/// `ruff check --output-format=json`: an array of violations. Ruff has no severities; a
/// violation without a rule code is a syntax error.
pub(crate) fn ruff(out: &str) -> Result<Vec<RawDiagnostic>, String> {
    let Some(v) = json(out)? else {
        return Ok(Vec::new());
    };
    let items = v.as_array().ok_or("its output is not a JSON array")?;
    Ok(items
        .iter()
        .map(|i| {
            let place = i.get("location").unwrap_or(&Value::Null);
            let code = i.get("code").and_then(Value::as_str);
            RawDiagnostic {
                path: text(i, "filename"),
                line: number(place, "row"),
                column: number(place, "column"),
                severity: if code.is_some() {
                    Severity::Warning
                } else {
                    Severity::Error
                },
                rule: code.unwrap_or_default().to_string(),
                message: text(i, "message"),
            }
        })
        .collect())
}

/// `eslint -f json`: an array of files with their messages (severity 2 is an error, 1 a
/// warning). A message without a rule is a parse error.
pub(crate) fn eslint(out: &str) -> Result<Vec<RawDiagnostic>, String> {
    let Some(v) = json(out)? else {
        return Ok(Vec::new());
    };
    let files = v.as_array().ok_or("its output is not a JSON array")?;
    let mut found = Vec::new();
    for f in files {
        let path = text(f, "filePath");
        for m in f
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let fatal = m.get("fatal").and_then(Value::as_bool) == Some(true);
            found.push(RawDiagnostic {
                path: path.clone(),
                line: number(m, "line"),
                column: number(m, "column"),
                severity: if fatal || number(m, "severity") >= 2 {
                    Severity::Error
                } else {
                    Severity::Warning
                },
                rule: text(m, "ruleId"),
                message: text(m, "message"),
            });
        }
    }
    Ok(found)
}

/// golangci-lint's JSON report (versions 1 and 2): an object with `Issues`, which is
/// `null` when there are none. Version 2 can print other formats before it, so the
/// report is the last line that starts with `{`.
pub(crate) fn golangci(out: &str) -> Result<Vec<RawDiagnostic>, String> {
    if out.trim().is_empty() {
        return Ok(Vec::new());
    }
    let report = out
        .lines()
        .rev()
        .filter(|l| l.starts_with('{'))
        .find_map(|l| {
            serde_json::from_str::<Value>(l)
                .ok()
                .filter(|v| v.get("Issues").is_some())
        })
        .or_else(|| serde_json::from_str::<Value>(out.trim()).ok())
        .ok_or("its output has no JSON report")?;
    Ok(report
        .get("Issues")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|i| {
            let pos = i.get("Pos").unwrap_or(&Value::Null);
            RawDiagnostic {
                path: text(pos, "Filename"),
                line: number(pos, "Line"),
                column: number(pos, "Column"),
                severity: match text(i, "Severity").to_lowercase().as_str() {
                    "error" => Severity::Error,
                    "info" => Severity::Info,
                    _ => Severity::Warning,
                },
                rule: text(i, "FromLinter"),
                message: text(i, "Text"),
            }
        })
        .collect())
}

/// `shellcheck -f json1`: `{"comments": [...]}`, with SC codes and the levels error,
/// warning, info and style.
pub(crate) fn shellcheck(out: &str) -> Result<Vec<RawDiagnostic>, String> {
    let Some(v) = json(out)? else {
        return Ok(Vec::new());
    };
    let comments = v
        .get("comments")
        .and_then(Value::as_array)
        .ok_or("its output has no `comments`")?;
    Ok(comments
        .iter()
        .map(|c| RawDiagnostic {
            path: text(c, "file"),
            line: number(c, "line"),
            column: number(c, "column"),
            severity: match text(c, "level").as_str() {
                "error" => Severity::Error,
                "warning" => Severity::Warning,
                _ => Severity::Info,
            },
            rule: format!("SC{}", number(c, "code")),
            message: text(c, "message"),
        })
        .collect())
}
