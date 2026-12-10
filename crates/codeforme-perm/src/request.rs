//! What a tool call is about, extracted from its JSON input.

use codeforme_core::{PatchFile, normalize_patch, parse_patch};
use serde_json::Value;
use std::path::{Component, Path, PathBuf};

const PREVIEW_MAX_LINES: usize = 30;
const PREVIEW_LINE_CHARS: usize = 160;

/// Broad category that selects a built-in default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolClass {
    ReadOnly,
    Write,
    Shell,
    /// Reaches out to the network. Never allowed by default: it asks even where
    /// `permissions.default` is `allow`, because the user should know when data leaves
    /// the machine.
    Network,
    /// Unknown tool: treated like a write.
    Other,
}

const READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "list_dir",
    "grep",
    "glob",
    "find_duplicates",
    "scan_secrets",
    "code_metrics",
    "outline",
    "find_symbol",
    "find_risky_code",
    "find_todos",
    "spell_check",
    "diff",
    "git_status",
    "git_diff",
    "git_log",
    "git_blame",
];
const WRITE_TOOLS: &[&str] = &["edit", "multi_edit", "write", "apply_patch"];
const NETWORK_TOOLS: &[&str] = &["audit_dependencies", WEB_FETCH_TOOL, WEB_SEARCH_TOOL];
/// Reads a page from a site the model names. Permission rules see the URL's host as its path.
const WEB_FETCH_TOOL: &str = "web_fetch";
const WEB_SEARCH_TOOL: &str = "web_search";
/// How much of a URL or query the prompt shows. The user is deciding whether this leaves the
/// machine, so it is shown nearly whole.
const WEB_SHOWN_CHARS: usize = 300;
const SHELL_TOOL: &str = "bash";
/// Runs project-controlled code (build scripts, linter plugins) under the shell sandbox, so
/// it is classed with the shell although it has no command line of its own.
const LINT_TOOL: &str = "lint";
/// Talk to a language server, which also runs project-controlled code (cargo build scripts
/// and proc macros, plugins) under the shell sandbox. Classed like `lint`.
const LSP_TOOLS: &[&str] = &[
    "lsp_definition",
    "lsp_references",
    "lsp_hover",
    "lsp_diagnostics",
];

/// Whether `tool` runs the project's own code without a command line the model chose
/// (`lint`, the language server tools): refused in a review unless `--lint` was given.
pub fn runs_project_code(tool: &str) -> bool {
    tool == LINT_TOOL || is_lsp_tool(tool)
}

/// Whether `tool` is one of the language server tools.
pub fn is_lsp_tool(tool: &str) -> bool {
    LSP_TOOLS.contains(&tool)
}

/// Whether `tool` returns the text of web pages or search results.
pub fn is_web_content_tool(tool: &str) -> bool {
    tool == WEB_FETCH_TOOL || tool == WEB_SEARCH_TOOL
}

pub fn classify(tool: &str) -> ToolClass {
    if READ_ONLY_TOOLS.contains(&tool) {
        ToolClass::ReadOnly
    } else if WRITE_TOOLS.contains(&tool) {
        ToolClass::Write
    } else if NETWORK_TOOLS.contains(&tool) {
        ToolClass::Network
    } else if tool == SHELL_TOOL || runs_project_code(tool) {
        ToolClass::Shell
    } else {
        ToolClass::Other
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub tool: String,
    pub class: ToolClass,
    /// Workspace-relative paths the call touches (lexically normalized; may start with
    /// `..` when the call escapes the workspace).
    pub paths: Vec<String>,
    /// The same paths with symlinks resolved (the deepest existing ancestor is
    /// canonicalized), relative to the canonical workspace root. Rules and hard denies
    /// look at both forms, so a symlink cannot hide a protected path.
    pub canonical_paths: Vec<String>,
    /// The shell command, for bash.
    pub command: Option<String>,
    /// One line for the prompt.
    pub summary: String,
    /// Diff-like preview of what an edit would do.
    pub preview: Option<String>,
    /// The sandbox the call would run under, for the prompt. Set by the gate, which knows
    /// the containment; [`describe`] leaves it `None`.
    pub sandbox: Option<String>,
}

/// Lexically normalize `requested` relative to `root`: resolves `.` and `..` without
/// touching the file system, and strips the root from absolute paths inside it.
fn relativize(root: &Path, requested: &str) -> String {
    let joined = root.join(requested);
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    relative_to(root, &out)
}

fn relative_to(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) => rel.to_string_lossy().into_owned(),
        // outside the root: keep it visibly outside
        Err(_) => format!("../{}", path.to_string_lossy().trim_start_matches('/')),
    }
}

/// Stands for a path whose links could not be followed to the end. It is absolute and
/// outside any workspace, so it shows as a path outside it and is refused like one.
pub(crate) const UNRESOLVABLE_LINK: &str = "/.codeforme-unresolvable-link";

/// How [`UNRESOLVABLE_LINK`] shows as a workspace-relative path, whatever the root is.
pub(crate) const UNRESOLVABLE_REL: &str = "../.codeforme-unresolvable-link";

/// Most dangling links followed while resolving one path, as a guard against loops.
const MAX_LINK_HOPS: usize = 40;

/// Resolve symlinks in the part of `path` that exists; the rest (not created yet) is
/// appended lexically. `..` after a resolved component steps to its real parent. A dangling
/// link is followed to where it points, because creating the file writes there.
fn canonicalize_lossy(path: &Path) -> PathBuf {
    resolve(path, &mut 0)
}

fn resolve(path: &Path, hops: &mut usize) -> PathBuf {
    let mut cur = PathBuf::new();
    let mut missing = false;
    let mut components = path.components();
    while let Some(c) = components.next() {
        match c {
            Component::ParentDir => {
                cur.pop();
            }
            Component::CurDir => {}
            Component::Normal(n) if !missing => {
                let cand = cur.join(n);
                match std::fs::symlink_metadata(&cand).and_then(|_| cand.canonicalize()) {
                    Ok(real) => cur = real,
                    Err(_) => {
                        if let Ok(target) = std::fs::read_link(&cand) {
                            *hops += 1;
                            if *hops > MAX_LINK_HOPS {
                                // a loop or an absurd chain: where it ends cannot be said, so
                                // it is placed outside every workspace (fail closed)
                                return PathBuf::from(UNRESOLVABLE_LINK);
                            }
                            let next = cur.join(target).join(components.as_path());
                            return resolve(&next, hops);
                        }
                        missing = true;
                        cur = cand;
                    }
                }
            }
            other => cur.push(other.as_os_str()),
        }
    }
    cur
}

/// Workspace-relative form of `requested` after symlink resolution.
fn canonical_relative(root_canon: &Path, root: &Path, requested: &str) -> String {
    let resolved = canonicalize_lossy(&root.join(requested));
    // never inside the workspace, even where the root is `/`
    if resolved == Path::new(UNRESOLVABLE_LINK) {
        return UNRESOLVABLE_REL.to_string();
    }
    relative_to(root_canon, &resolved)
}

/// Make text safe to show on a terminal prompt: control characters (including ESC and
/// `\r`, which could rewrite what the user sees) and bidi overrides become `\xNN`/`\u{..}`.
/// `keep_whitespace` leaves `\n` and `\t` alone, for multi-line previews.
pub fn escape_control(s: &str, keep_whitespace: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' | '\t' if keep_whitespace => out.push(c),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
                out.push_str(&format!("\\u{{{:04x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn clip(s: &str) -> String {
    codeforme_core::clip(s, PREVIEW_LINE_CHARS)
}

fn prefixed(prefix: char, text: &str, out: &mut Vec<String>) {
    for l in text.lines() {
        out.push(format!("{prefix} {}", escape_control(&clip(l), true)));
    }
}

fn finish_preview(mut lines: Vec<String>) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    if lines.len() > PREVIEW_MAX_LINES {
        let more = lines.len() - PREVIEW_MAX_LINES;
        lines.truncate(PREVIEW_MAX_LINES);
        lines.push(format!("... {more} more lines"));
    }
    Some(lines.join("\n"))
}

/// Paths a patch touches, from the same parser `apply_patch` uses. When the patch does
/// not parse (the tool will refuse it) the header lines are scanned so the prompt and the
/// hard denies still see every path it names.
fn patch_paths(patch: &str, root: &Path) -> Vec<String> {
    let patch = normalize_patch(patch);
    let mut paths: Vec<String> = Vec::new();
    let mut add = |p: &str| {
        if !paths.iter().any(|q| q == p) {
            paths.push(p.to_string());
        }
    };
    match parse_patch(&patch, root) {
        Ok(files) => files.iter().flat_map(PatchFile::paths).for_each(&mut add),
        Err(_) => {
            for line in patch.lines() {
                let Some(rest) = ["+++ ", "--- ", "rename from ", "rename to ", "diff --git "]
                    .iter()
                    .find_map(|p| line.strip_prefix(p))
                else {
                    continue;
                };
                for word in rest.split('\t').next().unwrap_or(rest).split_whitespace() {
                    let word = word.strip_prefix("a/").or_else(|| word.strip_prefix("b/"));
                    if let Some(w) = word.filter(|w| *w != "dev/null") {
                        add(w);
                    }
                }
            }
        }
    }
    paths
}

/// The command as the prompt shows it: every line, numbered, never clipped.
fn numbered(command: &str) -> String {
    command
        .lines()
        .enumerate()
        .map(|(i, l)| format!("{:>3}  {}", i + 1, escape_control(l, true)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The prompt line for `lint`: the exact commands that would run. They come from the same
/// planner the tool uses, so what is shown is what runs.
fn lint_summary(input: &Value, root: &Path) -> String {
    let strings = |key: &str| -> Vec<String> {
        input
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    let requested = input.get("path").and_then(Value::as_str).unwrap_or(".");
    let canon_root = canonicalize_lossy(root);
    let dir = canonicalize_lossy(&root.join(requested));
    let at = escape_control(requested, false);
    if !dir.starts_with(&canon_root) {
        return format!("lint {at}: outside the workspace");
    }
    let files: Vec<String> = strings("files")
        .iter()
        .map(|f| relativize(root, f))
        .collect();
    let plan = codeforme_lint::plan(&codeforme_lint::Request {
        root: &canon_root,
        dir: &dir,
        linters: &strings("linters"),
        files: &files,
    });
    let commands = match plan {
        Err(e) => return format!("lint {at}: {}", escape_control(&e, false)),
        Ok(p) if p.runs.is_empty() => {
            return format!("lint {at}: no linter detected, nothing would run");
        }
        Ok(p) => p
            .runs
            .iter()
            .map(codeforme_lint::Run::display)
            .collect::<Vec<_>>(),
    };
    escape_control(
        &format!(
            "lint {requested}: runs project code (build scripts, linter plugins) in the shell sandbox, in {}: {}",
            if requested == "." {
                "the workspace root"
            } else {
                requested
            },
            commands.join(" ; ")
        ),
        false,
    )
}

/// The prompt line for a language server tool.
fn lsp_summary(
    tool: &str,
    input: &Value,
    root: &Path,
    shown: &dyn Fn(&str) -> String,
    lsp_command: LspCommandFor<'_>,
) -> String {
    let at = match (
        input.get("path").and_then(Value::as_str),
        input.get("line").and_then(Value::as_u64),
    ) {
        (Some(_), Some(line)) => format!("{}:{line}", shown("path")),
        (Some(_), None) => shown("path"),
        (None, _) => "the files changed this session".to_string(),
    };
    let outside = input
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|p| !canonicalize_lossy(&root.join(p)).starts_with(canonicalize_lossy(root)));
    if outside {
        return format!("{tool} {at}: outside the workspace");
    }
    let server = input
        .get("path")
        .and_then(Value::as_str)
        .and_then(lsp_command)
        .map_or(String::new(), |c| {
            format!(" `{}`", escape_control(&c, false))
        });
    format!(
        "{tool} {at}: asks the language server{server} for the file's language, starting it if needed; it runs project code (build scripts, proc macros, plugins) in the shell sandbox"
    )
}

/// Names the program of the language server that would handle a file, when known.
pub type LspCommandFor<'a> = &'a dyn Fn(&str) -> Option<String>;

/// Whether `tool` is `web_fetch`, whose requests carry a host.
pub fn is_web_fetch(tool: &str) -> bool {
    tool == WEB_FETCH_TOOL
}

/// The host a rule can name for a fetch of `url`: lower case, no trailing dot, IPv6 literals
/// in brackets. `None` when `url` is not a URL with a host. (The fetcher keys its own host
/// checks the same way, so a `deny` rule and the redirect checks agree.)
pub fn web_host(url: &str) -> Option<String> {
    let url = url::Url::parse(url.trim()).ok()?;
    url.host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
}

/// The prompt line for `web_fetch`: the whole URL, since it is what leaves the machine.
fn web_fetch_summary(url: Option<&str>, host: Option<&str>) -> String {
    let shown = escape_control(
        &codeforme_core::clip(url.unwrap_or("?"), WEB_SHOWN_CHARS),
        false,
    );
    match host {
        Some(_) => format!(
            "web_fetch {shown}: sends a request to that site (private and loopback addresses are refused) and shows the model what it answers"
        ),
        None => format!("web_fetch {shown}: not a URL with a host"),
    }
}

/// Build the [`Request`] for a call. Never fails: malformed input yields a request with
/// what could be extracted (the tool itself will reject the input afterwards).
pub fn describe(tool: &str, input: &Value, root: &Path) -> Request {
    describe_with(tool, input, root, &|_| None)
}

/// [`describe`], with the means to say which language server command a file would start.
pub fn describe_with(
    tool: &str,
    input: &Value,
    root: &Path,
    lsp_command: LspCommandFor<'_>,
) -> Request {
    let str_field = |k: &str| input.get(k).and_then(Value::as_str);
    // text from the model that ends up in the one-line summary
    let shown = |k: &str| escape_control(str_field(k).unwrap_or("?"), false);
    let mut raw_paths: Vec<String> = Vec::new();
    for key in ["path", "other_path"] {
        if let Some(p) = str_field(key) {
            raw_paths.push(p.to_string());
        }
    }
    let mut preview_lines = Vec::new();
    let mut web_hosts: Option<Vec<String>> = None;
    let mut command = None;
    let mut full_preview = None;
    let summary = match tool {
        "edit" => {
            prefixed(
                '-',
                str_field("old_string").unwrap_or(""),
                &mut preview_lines,
            );
            prefixed(
                '+',
                str_field("new_string").unwrap_or(""),
                &mut preview_lines,
            );
            format!("edit {}", shown("path"))
        }
        "multi_edit" => {
            let edits = input.get("edits").and_then(Value::as_array);
            for e in edits.into_iter().flatten() {
                prefixed(
                    '-',
                    e.get("old_string").and_then(Value::as_str).unwrap_or(""),
                    &mut preview_lines,
                );
                prefixed(
                    '+',
                    e.get("new_string").and_then(Value::as_str).unwrap_or(""),
                    &mut preview_lines,
                );
                preview_lines.push("  ...".into());
            }
            format!(
                "multi_edit {} ({} edits)",
                shown("path"),
                edits.map_or(0, Vec::len)
            )
        }
        "write" => {
            let content = str_field("content").unwrap_or("");
            prefixed('+', content, &mut preview_lines);
            format!("write {} ({} bytes)", shown("path"), content.len())
        }
        "apply_patch" => {
            let patch = str_field("patch").unwrap_or("");
            raw_paths = patch_paths(patch, root);
            preview_lines.extend(patch.lines().map(|l| escape_control(&clip(l), true)));
            format!(
                "apply_patch to {}",
                escape_control(&raw_paths.join(", "), false)
            )
        }
        "bash" => {
            command = str_field("command").map(str::to_string);
            let cmd = command.as_deref().unwrap_or("?");
            let first = cmd.lines().next().unwrap_or("");
            match cmd.lines().count() {
                0 | 1 => format!("bash: {}", escape_control(first, false)),
                n => {
                    full_preview = Some(numbered(cmd));
                    format!(
                        "bash: {} (+{} more lines)",
                        escape_control(first, false),
                        n - 1
                    )
                }
            }
        }
        WEB_FETCH_TOOL => {
            let host = str_field("url").and_then(web_host);
            web_hosts = Some(host.iter().cloned().collect());
            web_fetch_summary(str_field("url"), host.as_deref())
        }
        WEB_SEARCH_TOOL => format!(
            "web_search \"{}\": sends the query to the configured search service",
            escape_control(
                &codeforme_core::clip(str_field("query").unwrap_or("?"), WEB_SHOWN_CHARS),
                false
            )
        ),
        LINT_TOOL => lint_summary(input, root),
        t if is_lsp_tool(t) => lsp_summary(t, input, root, &shown, lsp_command),
        "audit_dependencies" => {
            let target = str_field("path").map_or("Cargo.lock".into(), |_| shown("path"));
            let when = if input.get("refresh").and_then(Value::as_bool) == Some(true) {
                "refresh forced"
            } else {
                "only if the cached copy is stale"
            };
            format!(
                "audit_dependencies {target}: fetches the RustSec advisory database from GitHub ({when}) and writes an unpacked copy to the user cache dir"
            )
        }
        _ => match str_field("path") {
            Some(_) => format!("{} {}", escape_control(tool, false), shown("path")),
            None => escape_control(tool, false),
        },
    };
    let canon_root = canonicalize_lossy(root);
    // a host is not a file path: it is matched as it is, with no link to resolve
    let (paths, canonical_paths) = match web_hosts {
        Some(hosts) => (hosts.clone(), hosts),
        None => (
            raw_paths.iter().map(|p| relativize(root, p)).collect(),
            raw_paths
                .iter()
                .map(|p| canonical_relative(&canon_root, root, p))
                .collect(),
        ),
    };
    Request {
        tool: tool.to_string(),
        class: classify(tool),
        paths,
        canonical_paths,
        command,
        summary,
        preview: full_preview.or_else(|| finish_preview(preview_lines)),
        sandbox: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn describe_table() {
        let root = Path::new("/ws");
        // (tool, input, paths, command, summary prefix)
        let cases = [
            (
                "read_file",
                json!({"path": "src/a.rs"}),
                vec!["src/a.rs"],
                None,
                "read_file src/a.rs",
            ),
            (
                "edit",
                json!({"path": "./src/../a.rs", "old_string": "a", "new_string": "b"}),
                vec!["a.rs"],
                None,
                "edit ./src/../a.rs",
            ),
            (
                "write",
                json!({"path": "/ws/x/y.txt", "content": "hi"}),
                vec!["x/y.txt"],
                None,
                "write /ws/x/y.txt (2 bytes)",
            ),
            (
                "write",
                json!({"path": "../evil", "content": ""}),
                vec!["../evil"],
                None,
                "write ../evil",
            ),
            (
                "write",
                json!({"path": "/etc/passwd", "content": ""}),
                vec!["../etc/passwd"],
                None,
                "write /etc/passwd",
            ),
            (
                "bash",
                json!({"command": "cargo test"}),
                vec![],
                Some("cargo test"),
                "bash: cargo test",
            ),
            ("git_status", json!({}), vec![], None, "git_status"),
            (
                "apply_patch",
                json!({"patch": "diff --git a/x.rs b/x.rs\n--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-a\n+b\ndiff --git a/new/y.rs b/new/y.rs\nnew file mode 100644\n--- /dev/null\n+++ b/new/y.rs\n@@ -0,0 +1 @@\n+z\n"}),
                vec!["x.rs", "new/y.rs"],
                None,
                "apply_patch to x.rs, new/y.rs",
            ),
        ];
        for (tool, input, paths, command, summary) in cases {
            let r = describe(tool, &input, root);
            assert_eq!(r.paths, paths, "{tool} {input}");
            assert_eq!(r.command.as_deref(), command, "{tool}");
            assert!(r.summary.starts_with(summary), "{}: {}", tool, r.summary);
        }
        let r = describe(
            "edit",
            &json!({"path": "a", "old_string": "x\ny", "new_string": "z"}),
            root,
        );
        assert_eq!(r.preview.as_deref(), Some("- x\n- y\n+ z"));
        let big = "l\n".repeat(100);
        let r = describe("write", &json!({"path": "a", "content": big}), root);
        assert!(r.preview.unwrap().ends_with("... 70 more lines"));
    }

    #[test]
    fn prompt_text_cannot_spoof_the_terminal() {
        let root = Path::new("/ws");
        let esc = |s: &str, keep| escape_control(s, keep);
        assert_eq!(
            esc("a\x1b[2Kb\rc\u{85}d\u{7f}", false),
            "a\\x1b[2Kb\\x0dc\\x85d\\x7f"
        );
        assert_eq!(esc("a\n\tb", true), "a\n\tb");
        assert_eq!(esc("a\nb", false), "a\\x0ab");
        assert_eq!(esc("x\u{202e}y", true), "x\\u{202e}y");
        for (tool, input) in [
            (
                "edit",
                json!({"path": "a\x1b[2K.rs", "old_string": "o\rk\x1b[0m", "new_string": "n\u{9b}"}),
            ),
            ("write", json!({"path": "a\rb", "content": "c\x1bd"})),
            ("lint", json!({"path": "a\x1b[2K", "files": ["b\rc.py"]})),
            ("bash", json!({"command": "echo hi\r\x1b[31m fake"})),
            ("bash", json!({"command": "echo a\n\x1b[2J\necho b"})),
            (
                "apply_patch",
                json!({"patch": "--- a/x\x1by\n+++ b/x\x1by\n@@ -1 +1 @@\n-a\r\n+b\x1b\n"}),
            ),
            ("mystery\x1b", json!({"path": "p\x1b"})),
        ] {
            let r = describe(tool, &input, root);
            let text = format!("{}\n{}", r.summary, r.preview.clone().unwrap_or_default());
            assert!(
                !text
                    .chars()
                    .any(|c| c.is_control() && c != '\n' && c != '\t'),
                "{tool}: {text:?}"
            );
            assert!(!r.summary.contains('\n'), "{tool}: {:?}", r.summary);
        }
    }

    #[test]
    fn multi_line_bash_is_shown_in_full_with_line_numbers() {
        let cmd: String =
            (1..=50).map(|i| format!("echo {i}\n")).collect::<String>() + &"x".repeat(300);
        let r = describe("bash", &json!({"command": cmd}), Path::new("/ws"));
        assert_eq!(r.summary, "bash: echo 1 (+50 more lines)");
        let preview = r.preview.unwrap();
        assert_eq!(preview.lines().count(), 51);
        assert!(
            preview.starts_with("  1  echo 1\n  2  echo 2\n"),
            "{preview}"
        );
        assert!(preview.ends_with(&format!(" 51  {}", "x".repeat(300))));
        // a one-line command needs no preview
        let r = describe("bash", &json!({"command": "ls"}), Path::new("/ws"));
        assert_eq!((r.summary.as_str(), r.preview), ("bash: ls", None));
    }

    #[test]
    fn patch_paths_include_header_only_changes() {
        let patch = "diff --git a/empty.txt b/empty.txt\nnew file mode 100644\n\
                     diff --git a/old.txt b/new.txt\nrename from old.txt\nrename to new.txt\n";
        let r = describe("apply_patch", &json!({"patch": patch}), Path::new("/ws"));
        assert_eq!(r.paths, ["empty.txt", "old.txt", "new.txt"]);
        // an unparsable patch still reports the paths its headers name
        let r = describe(
            "apply_patch",
            &json!({"patch": "--- a/.git/x\n+++ b/.git/x\n@@ garbage"}),
            Path::new("/ws"),
        );
        assert_eq!(r.paths, [".git/x"]);
    }

    #[test]
    fn network_summary_says_what_is_fetched() {
        let root = Path::new("/ws");
        let r = describe("audit_dependencies", &json!({}), root);
        assert_eq!(r.class, ToolClass::Network);
        assert!(r.paths.is_empty());
        assert!(
            r.summary.starts_with("audit_dependencies Cargo.lock:"),
            "{}",
            r.summary
        );
        assert!(r.summary.contains("RustSec advisory database from GitHub"));
        assert!(r.summary.contains("only if the cached copy is stale"));
        assert!(
            r.summary
                .ends_with("writes an unpacked copy to the user cache dir")
        );
        let r = describe(
            "audit_dependencies",
            &json!({"path": "sub/Cargo.lock", "refresh": true}),
            root,
        );
        assert_eq!(r.paths, ["sub/Cargo.lock"]);
        assert!(r.summary.contains("sub/Cargo.lock") && r.summary.contains("refresh forced"));
    }

    #[test]
    fn web_requests_carry_the_host_and_show_the_url() {
        let root = Path::new("/ws");
        // (url, host rules see)
        let cases = [
            ("https://docs.rs/serde?q=1#top", Some("docs.rs")),
            ("HTTP://Docs.RS:8080/x", Some("docs.rs")),
            ("https://docs.rs./x", Some("docs.rs")),
            ("  https://docs.rs/x  ", Some("docs.rs")),
            ("https://docs.rs@evil.example/", Some("evil.example")),
            ("http://[::1]:3000/", Some("[::1]")),
            ("http://127.0.0.1/", Some("127.0.0.1")),
            (
                "https://b\u{fc}cher.example/",
                Some("xn--bcher-kva.example"),
            ),
            ("file:///etc/passwd", None),
            ("mailto:a@b.example", None),
            ("not a url", None),
        ];
        for (url, host) in cases {
            let r = describe("web_fetch", &json!({ "url": url }), root);
            assert_eq!(r.class, ToolClass::Network);
            let want: Vec<String> = host.iter().map(|h| h.to_string()).collect();
            assert_eq!((&r.paths, &r.canonical_paths), (&want, &want), "{url}");
            assert!(r.summary.starts_with("web_fetch "), "{}", r.summary);
        }
        let r = describe("web_fetch", &json!({"url": "https://docs.rs/serde"}), root);
        assert!(
            r.summary
                .starts_with("web_fetch https://docs.rs/serde: sends a request to that site"),
            "{}",
            r.summary
        );
        // control characters from the model cannot rewrite the prompt
        let r = describe(
            "web_fetch",
            &json!({"url": "https://a.example/\u{1b}[2J"}),
            root,
        );
        assert!(!r.summary.contains('\u{1b}'), "{:?}", r.summary);
        let r = describe(
            "web_search",
            &json!({"query": "rust\nasync \u{1b}[0m"}),
            root,
        );
        assert_eq!(r.class, ToolClass::Network);
        assert!(r.paths.is_empty());
        assert!(
            r.summary
                .starts_with("web_search \"rust\\x0aasync \\x1b[0m\""),
            "{}",
            r.summary
        );
        assert!(
            r.summary
                .ends_with("sends the query to the configured search service")
        );
    }

    #[test]
    fn lsp_summary_names_the_file_and_the_risk() {
        let root = Path::new("/ws");
        let r = describe(
            "lsp_references",
            &json!({"path": "src/a.rs", "line": 7, "symbol": "go"}),
            root,
        );
        assert_eq!(r.class, ToolClass::Shell);
        assert_eq!(r.paths, ["src/a.rs"]);
        assert!(
            r.summary
                .starts_with("lsp_references src/a.rs:7: asks the language server")
                && r.summary.contains("runs project code"),
            "{}",
            r.summary
        );
        // the server's program is named when it is known, and cannot rewrite the prompt
        let r = describe_with(
            "lsp_hover",
            &json!({"path": "src/a.rs", "line": 1}),
            root,
            &|p| p.ends_with(".rs").then(|| "rust-analyzer\n--x".to_string()),
        );
        assert!(
            r.summary.starts_with(
                "lsp_hover src/a.rs:1: asks the language server `rust-analyzer\\x0a--x` for"
            ),
            "{}",
            r.summary
        );
        let r = describe("lsp_diagnostics", &json!({}), root);
        assert!(
            r.summary.contains("the files changed this session"),
            "{}",
            r.summary
        );
        let r = describe("lsp_hover", &json!({"path": "../x.rs", "line": 1}), root);
        assert!(
            r.summary.ends_with("outside the workspace"),
            "{}",
            r.summary
        );
        // control characters in the path cannot rewrite the prompt
        let r = describe(
            "lsp_hover",
            &json!({"path": "a\x1b[2K.rs", "line": 1}),
            root,
        );
        assert!(!r.summary.contains('\x1b'), "{:?}", r.summary);
    }

    #[test]
    fn lint_summary_lists_the_exact_commands() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (rel, text) in [
            ("Cargo.toml", ""),
            ("py/pyproject.toml", ""),
            ("py/app/a.py", ""),
        ] {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let r = describe("lint", &json!({}), root);
        assert_eq!(r.class, ToolClass::Shell);
        assert_eq!(r.command, None);
        assert!(r.paths.is_empty());
        assert!(
            r.summary.starts_with("lint .: runs project code")
                && r.summary.ends_with(
                    "in the workspace root: cargo clippy --message-format=json --workspace --all-targets"
                ),
            "{}",
            r.summary
        );
        let r = describe(
            "lint",
            &json!({"path": "py", "files": ["py/app/a.py", "README.md"]}),
            root,
        );
        assert!(
            r.summary
                .ends_with("in py: ruff check --output-format=json --no-cache app/a.py"),
            "{}",
            r.summary
        );
        let r = describe("lint", &json!({"linters": ["ruff"]}), root);
        assert!(r.summary.contains("no linter detected"), "{}", r.summary);
        for (input, want) in [
            (json!({"path": "../x"}), "outside the workspace"),
            (json!({"linters": ["pylint"]}), "unknown linter `pylint`"),
        ] {
            let r = describe("lint", &input, root);
            assert!(r.summary.contains(want), "{}", r.summary);
        }
    }

    #[test]
    fn classes() {
        for (t, c) in [
            ("grep", ToolClass::ReadOnly),
            ("find_duplicates", ToolClass::ReadOnly),
            ("scan_secrets", ToolClass::ReadOnly),
            ("code_metrics", ToolClass::ReadOnly),
            ("outline", ToolClass::ReadOnly),
            ("find_symbol", ToolClass::ReadOnly),
            ("find_risky_code", ToolClass::ReadOnly),
            ("find_todos", ToolClass::ReadOnly),
            ("spell_check", ToolClass::ReadOnly),
            ("git_blame", ToolClass::ReadOnly),
            ("edit", ToolClass::Write),
            ("apply_patch", ToolClass::Write),
            ("bash", ToolClass::Shell),
            ("lint", ToolClass::Shell),
            ("lsp_definition", ToolClass::Shell),
            ("lsp_references", ToolClass::Shell),
            ("lsp_hover", ToolClass::Shell),
            ("lsp_diagnostics", ToolClass::Shell),
            ("audit_dependencies", ToolClass::Network),
            ("web_fetch", ToolClass::Network),
            ("web_search", ToolClass::Network),
            ("web_fetcher", ToolClass::Other),
        ] {
            assert_eq!(classify(t), c, "{t}");
        }
    }

    #[test]
    fn an_unresolvable_link_is_outside_even_with_the_root_at_slash() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("b", dir.path().join("a")).unwrap();
        std::os::unix::fs::symlink("a", dir.path().join("b")).unwrap();
        assert_eq!(
            canonical_relative(Path::new("/"), dir.path(), "a"),
            UNRESOLVABLE_REL
        );
    }
}
