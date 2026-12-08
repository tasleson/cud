//! `lint`: run the project's linters and report their findings in one compact format.
//!
//! The one tool besides `bash` that starts processes, through the same runner (sandbox,
//! no terminal, process-group kill, timeout). What to run comes from `codeforme-lint`,
//! which the permission prompt also asks, so it shows the commands that really run.

use crate::process::{
    Ended, Limits, PIPES_STILL_OPEN_NOTE, RunError, Spec, run as run_process, spawn_failure,
};
use crate::sandbox::SandboxConfig;
use crate::walk::{Target, Visibility, clamp_results, lexical_rel};
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput, plural};
use codeforme_lint::{Diagnostic, Plan, Run, Severity};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::time::Duration;

pub const DEFAULT_MAX_RESULTS: usize = 100;
pub const MAX_MAX_RESULTS: usize = 500;
/// Per linter. A cold `cargo clippy` builds every dependency.
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
pub const MAX_TIMEOUT_SECS: u64 = 1800;
/// Bytes of a linter's standard output kept for parsing.
const MAX_REPORT_BYTES: usize = 16 * 1024 * 1024;
/// Lines of a failed linter's standard error shown.
const FAILURE_LINES: usize = 12;
const UNKNOWN_FLAG: &str = "unknown flag";
const ALL_FILES_HIDDEN: &str = "all given files are hidden by permission rules";
/// Keeps a linter's output free of escape sequences.
const ENV: &[(&str, &str)] = &[("NO_COLOR", "1"), ("CARGO_TERM_COLOR", "never")];
/// Credentials kept from the linters: they run the project's own code (build scripts,
/// plugins), which has no business with the keys codeforme itself or a CI job holds. Names
/// that vary (a provider's `api_key_env`) come from the configuration, see
/// `SandboxConfig::scrub_env`. `bash` keeps the whole environment: its commands are chosen
/// by the model, shown to the user and asked about, and a person may well want `gh` or
/// `aws` to work there.
const SECRET_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AZURE_CLIENT_SECRET",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITLAB_TOKEN",
    "CI_JOB_TOKEN",
    "BITBUCKET_TOKEN",
    "NPM_TOKEN",
    "NODE_AUTH_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "PYPI_TOKEN",
    "TWINE_PASSWORD",
    "DOCKER_PASSWORD",
    "SSH_AUTH_SOCK",
];
/// Every variable with one of these prefixes is removed too.
const SECRET_ENV_PREFIXES: &[&str] = &["CODEFORME_"];
/// `CARGO_REGISTRIES_<NAME>_TOKEN`
const CARGO_REGISTRIES_PREFIX: &str = "CARGO_REGISTRIES_";
const TOKEN_SUFFIX: &str = "_TOKEN";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: Option<String>,
    #[serde(default)]
    linters: Vec<String>,
    #[serde(default)]
    files: Vec<String>,
    max_results: Option<usize>,
    timeout_secs: Option<u64>,
}

pub struct Lint {
    sandbox: SandboxConfig,
    /// Replaces a linter's program and puts these arguments before its own, by linter id
    /// (tests stand in shell scripts for linters).
    programs: HashMap<&'static str, (String, Vec<String>)>,
}

impl Lint {
    pub fn new(sandbox: SandboxConfig) -> Lint {
        Lint {
            sandbox,
            programs: HashMap::new(),
        }
    }

    #[cfg(test)]
    fn with_program(mut self, linter: &'static str, program: &str, leading: &[&str]) -> Lint {
        let leading = leading.iter().map(|a| a.to_string()).collect();
        self.programs.insert(linter, (program.to_string(), leading));
        self
    }
}

fn is_secret_name(name: &str, configured: &[String]) -> bool {
    SECRET_ENV.contains(&name)
        || configured.iter().any(|c| c == name)
        || SECRET_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
        || (name.starts_with(CARGO_REGISTRIES_PREFIX) && name.ends_with(TOKEN_SUFFIX))
}

/// The variables of `environment` that a linter must not inherit.
fn secret_vars(
    environment: impl Iterator<Item = OsString>,
    configured: &[String],
) -> Vec<OsString> {
    environment
        .filter(|k| k.to_str().is_some_and(|k| is_secret_name(k, configured)))
        .collect()
}

/// What came of one linter.
enum Outcome {
    Found(Vec<Diagnostic>),
    NotInstalled(String),
    TimedOut(u64),
    Failed(String),
}

fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[async_trait]
impl Tool for Lint {
    fn name(&self) -> &str {
        "lint"
    }

    fn description(&self) -> &str {
        "Run the project's linters and list their findings as `path:line:col severity [linter/rule] message`, \
         errors first. Linters are detected from the project's files: clippy (Cargo.toml), ruff (pyproject.toml, \
         ruff.toml), eslint (an eslint config; a local node_modules/.bin/eslint is preferred), golangci-lint \
         (go.mod) and shellcheck (*.sh files). A linter that is not installed is reported as such, not as an \
         error. `files` limits the report to those files (e.g. the changed ones); clippy and golangci-lint still \
         check the whole project and only report on them. This runs the project's own code (build scripts, \
         linter plugins) in the shell sandbox, so it asks for permission, and linters can write build output \
         inside the workspace (target/, caches), which cannot be undone."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Project directory to detect linters in and run them from, relative to the workspace root (default: the root)."},
                "linters": {"type": "array", "items": {"type": "string", "enum": codeforme_lint::LINTERS.iter().map(|l| l.id).collect::<Vec<_>>()}, "description": "Run only these linters (default: every one detected)."},
                "files": {"type": "array", "items": {"type": "string"}, "description": "Report only on these files, relative to the workspace root (default: everything)."},
                "max_results": {"type": "integer", "minimum": 1, "maximum": MAX_MAX_RESULTS, "description": format!("Maximum findings to list (default {DEFAULT_MAX_RESULTS}).")},
                "timeout_secs": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_SECS, "description": format!("Timeout for each linter in seconds (default {DEFAULT_TIMEOUT_SECS}, a cold clippy build can be slow).")}
            },
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        let Target { root, base, vis } = Target::resolve(ctx, input.path.as_deref())?;
        if !base.is_dir() {
            return Err(ToolError::InvalidInput(
                "path must be a directory".to_string(),
            ));
        }
        let files = workspace_files(&root, &input.files, &vis)?;
        // an empty list means "the whole project", which is not what was asked for here
        if !input.files.is_empty() && files.is_empty() {
            return Ok(ToolOutput::text(format!(
                "no linter ran: {ALL_FILES_HIDDEN}\n{}",
                vis.note()
            )));
        }
        let plan = codeforme_lint::plan(&codeforme_lint::Request {
            root: &root,
            dir: &base,
            linters: &input.linters,
            files: &files,
        })
        .map_err(ToolError::InvalidInput)?;
        let timeout = Duration::from_secs(
            input
                .timeout_secs
                .unwrap_or(DEFAULT_TIMEOUT_SECS)
                .clamp(1, MAX_TIMEOUT_SECS),
        );
        let mut report = Report::default();
        for (id, why) in &plan.skipped {
            report.status.push(format!("{id}: skipped, {why}"));
        }
        for run in &plan.runs {
            let mut notes = Vec::new();
            let outcome = self
                .run_one(run, &root, &vis, timeout, ctx, &mut notes)
                .await?;
            report.add(run, outcome, notes);
        }
        let limit = clamp_results(input.max_results, DEFAULT_MAX_RESULTS, MAX_MAX_RESULTS);
        Ok(ToolOutput::text(report.render(&plan, limit) + &vis.note()))
    }
}

/// The requested files as workspace-relative paths; a file a permission rule denies is
/// left out, and one outside the workspace is refused.
fn workspace_files(
    root: &Path,
    requested: &[String],
    vis: &Visibility,
) -> Result<Vec<String>, ToolError> {
    let mut out = Vec::new();
    for f in requested {
        // it may be a file that was deleted, so only the name is checked
        let rel = lexical_rel(root, f);
        if rel == ".." || rel.starts_with("../") {
            return Err(ToolError::Denied(format!("`{f}` is outside the workspace")));
        }
        if !vis.hide_rel(&rel) {
            out.push(rel);
        }
    }
    Ok(out)
}

impl Lint {
    async fn run_one(
        &self,
        run: &Run,
        root: &Path,
        vis: &Visibility,
        timeout: Duration,
        ctx: &ToolContext,
        notes: &mut Vec<String>,
    ) -> Result<Outcome, ToolError> {
        let (program, leading) = match self.programs.get(run.linter.id) {
            Some((p, l)) => (p.clone(), l.clone()),
            None => (run.program.clone(), Vec::new()),
        };
        if !program_exists(&program, &run.cwd) {
            return Ok(Outcome::NotInstalled(format!(
                "`{program}` not found{}",
                if program.contains('/') {
                    ""
                } else {
                    " on PATH"
                }
            )));
        }
        let mut args = [leading.as_slice(), run.args.as_slice()].concat();
        let mut retried = false;
        let scrubbed = secret_vars(std::env::vars_os().map(|(k, _)| k), &self.sandbox.scrub_env);
        loop {
            let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
            let spec = Spec {
                program: OsStr::new(&program),
                args: &os_args,
                cwd: &run.cwd,
                env: ENV,
                env_remove: &scrubbed,
                timeout,
                stdout: Limits {
                    head: MAX_REPORT_BYTES,
                    tail: 0,
                },
                stderr: Limits::default(),
            };
            let finished = match run_process(&spec, &self.sandbox, root, &ctx.cancel).await {
                Ok(f) => f,
                // The program was found, so what is missing is something it needs: the
                // interpreter named on its first line, or the directory it runs in.
                Err(RunError::Spawn { source, .. })
                    if source.kind() == std::io::ErrorKind::NotFound =>
                {
                    return Ok(Outcome::Failed(format!(
                        "could not be started: `{program}` exists but something it needs does not (its interpreter, or the directory `{}`)",
                        run.cwd.display()
                    )));
                }
                Err(RunError::Spawn { source, sandboxed }) => {
                    return Err(spawn_failure(run.linter.id, &source, sandboxed));
                }
                Err(RunError::Wait(e)) => {
                    return Err(ToolError::Failed(format!(
                        "waiting for a linter failed: {e}"
                    )));
                }
            };
            for note in finished
                .sandbox_note
                .iter()
                .map(String::as_str)
                .chain(finished.pipes_open.then_some(PIPES_STILL_OPEN_NOTE))
            {
                if !notes.iter().any(|n| n == note) {
                    notes.push(note.to_string());
                }
            }
            let status = match finished.ended {
                Ended::Exited(st) => st,
                Ended::TimedOut => return Ok(Outcome::TimedOut(timeout.as_secs())),
                Ended::Cancelled => {
                    return Err(ToolError::Failed(
                        "cancelled; the process group was killed".into(),
                    ));
                }
            };
            let stderr = finished.stderr.render();
            // an older linter that does not know the flags: try its own
            if !status.success()
                && !retried
                && let Some(fallback) = &run.fallback_args
                && stderr.contains(UNKNOWN_FLAG)
            {
                args = [leading.as_slice(), fallback.as_slice()].concat();
                retried = true;
                continue;
            }
            if let Some(hint) = run.linter.missing_stderr
                && !status.success()
                && stderr.contains(hint)
            {
                return Ok(Outcome::NotInstalled(tail_lines(&stderr, 1)));
            }
            let code = status.code();
            let failure = |what: String| {
                let mut s = format!("failed ({what})");
                let detail = tail_lines(&stderr, FAILURE_LINES);
                if !detail.is_empty() {
                    s.push_str(&format!(":\n{}", indent(&detail)));
                }
                Outcome::Failed(s)
            };
            let exit = || match (code, status.signal()) {
                (Some(c), _) => format!("exit code {c}"),
                (None, Some(sig)) => format!("signal {sig}"),
                _ => "abnormal exit".into(),
            };
            let stdout = finished.stdout.render();
            let raw = match (run.linter.parse)(&stdout) {
                Ok(raw) => raw,
                Err(why) => {
                    let mut what = format!("{}; {why}", exit());
                    if finished.stdout.truncated() {
                        what.push_str(&format!(
                            "; the output was cut at {} MiB, narrow it with `files`",
                            MAX_REPORT_BYTES >> 20
                        ));
                    }
                    return Ok(failure(what));
                }
            };
            let ran_fine = code.is_some_and(|c| run.linter.ok_exit_codes.contains(&c));
            if raw.is_empty() && !ran_fine {
                return Ok(failure(exit()));
            }
            // the parsers skip lines they cannot read, so a cut shows only here
            if finished.stdout.truncated() {
                notes.push(format!(
                    "the output was cut at {} MiB; findings after that point are missing",
                    MAX_REPORT_BYTES >> 20
                ));
            }
            return Ok(Outcome::Found(select(run, raw, root, vis)));
        }
    }
}

/// Whether `program` can be started: a path (relative ones to the directory it runs in),
/// or a name found in a directory of `PATH`. Checked first so that a missing program is
/// told apart from a missing interpreter or directory, which also fail with "not found".
fn program_exists(program: &str, cwd: &Path) -> bool {
    let is_file = |p: &Path| p.is_file();
    if program.contains('/') {
        return is_file(&cwd.join(program));
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|d| is_file(&d.join(program))))
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|l| format!("    {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Findings in the workspace, on the requested files, not hidden by permission rules.
fn select(
    run: &Run,
    raw: Vec<codeforme_lint::RawDiagnostic>,
    root: &Path,
    vis: &Visibility,
) -> Vec<Diagnostic> {
    raw.into_iter()
        .filter_map(|mut r| {
            r.path = codeforme_lint::workspace_path(root, &run.paths_from, &r.path)?;
            (run.only.is_empty() || run.only.contains(&r.path)).then_some(r)
        })
        .filter(|r| !vis.hide_rel(&r.path))
        .map(|raw| Diagnostic {
            linter: run.linter.id,
            raw,
        })
        .collect()
}

#[derive(Default)]
struct Report {
    /// One line per linter that did not simply report findings.
    status: Vec<String>,
    ran: Vec<String>,
    found: Vec<Diagnostic>,
}

impl Report {
    fn add(&mut self, run: &Run, outcome: Outcome, notes: Vec<String>) {
        let id = run.linter.id;
        self.status
            .extend(notes.into_iter().map(|n| format!("{id}: {n}")));
        match outcome {
            Outcome::Found(diagnostics) => {
                self.ran.push(id.to_string());
                if run.files_truncated {
                    self.status.push(format!(
                        "{id}: only the first {} files were checked",
                        codeforme_lint::MAX_FILES_PER_RUN
                    ));
                }
                self.found.extend(diagnostics);
            }
            Outcome::NotInstalled(what) => {
                self.status.push(format!("{id}: not installed ({what})"));
            }
            Outcome::TimedOut(secs) => self.status.push(format!(
                "{id}: timed out after {secs}s; the process group was killed (raise timeout_secs)"
            )),
            Outcome::Failed(why) => self.status.push(format!("{id}: {why}")),
        }
    }

    fn render(mut self, plan: &Plan, limit: usize) -> String {
        if plan.runs.is_empty() && plan.skipped.is_empty() {
            return "no linters detected (looked for Cargo.toml, pyproject.toml, ruff.toml, an eslint config, go.mod and *.sh files)\n".into();
        }
        codeforme_lint::sort(&mut self.found);
        self.found.dedup();
        let count = |s: Severity| self.found.iter().filter(|d| d.raw.severity == s).count();
        let (e, w, i) = (
            count(Severity::Error),
            count(Severity::Warning),
            count(Severity::Info),
        );
        let n = self.found.len();
        let mut out = if self.ran.is_empty() {
            "no linter ran\n".to_string()
        } else {
            format!(
                "ran {}: {n} finding{} ({e} error{}, {w} warning{}, {i} info)\n",
                self.ran.join(", "),
                plural(n),
                plural(e),
                plural(w)
            )
        };
        for line in &self.status {
            out.push_str(line);
            out.push('\n');
        }
        for d in self.found.iter().take(limit) {
            out.push_str(&d.render());
            out.push('\n');
        }
        if n > limit {
            out.push_str(&format!(
                "... {} more not shown (raise max_results or narrow with files)\n",
                n - limit
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{SandboxMode, supported};
    use crate::testutil::Fixture;
    use std::time::Instant;

    fn sandbox(mode: SandboxMode) -> SandboxConfig {
        SandboxConfig {
            mode,
            extra_write_paths: Vec::new(),
            scrub_env: Vec::new(),
        }
    }

    /// A shell script outside the workspace; the tool runs it as `sh SCRIPT args...`.
    fn script(f: &Fixture, name: &str, body: &str) -> String {
        let p = f.dir.path().join(name);
        std::fs::write(&p, body).unwrap();
        p.display().to_string()
    }

    fn lint_with(f: &Fixture, id: &'static str, body: &str) -> Lint {
        let path = script(f, &format!("fake-{id}.sh"), body);
        Lint::new(sandbox(SandboxMode::Off)).with_program(id, "sh", &[&path])
    }

    async fn run(f: &Fixture, tool: &Lint, input: Value) -> String {
        f.run(tool, input).await.unwrap()
    }

    fn ruff_fixture() -> Fixture {
        Fixture::new(&[
            ("pyproject.toml", ""),
            ("app/a.py", "import os\n"),
            ("app/b.py", "x=1\n"),
        ])
    }

    fn ruff_report(f: &Fixture) -> String {
        let root = f.root().canonicalize().unwrap();
        format!(
            r#"cat <<'JSON'
[{{"code":"F401","filename":"{r}/app/a.py","location":{{"column":8,"row":1}},"message":"`os` imported but unused"}},
 {{"code":"E225","filename":"{r}/app/b.py","location":{{"column":2,"row":1}},"message":"missing whitespace around operator"}},
 {{"code":null,"filename":"{r}/app/b.py","location":{{"column":1,"row":9}},"message":"SyntaxError: bad"}}]
JSON
exit 1
"#,
            r = root.display()
        )
    }

    #[tokio::test]
    async fn findings_are_listed_errors_first_with_workspace_paths() {
        let f = ruff_fixture();
        let tool = lint_with(&f, "ruff", &ruff_report(&f));
        let out = run(&f, &tool, json!({})).await;
        let want = "ran ruff: 3 findings (1 error, 2 warnings, 0 info)\n\
                    app/b.py:9:1 error [ruff/-] SyntaxError: bad\n\
                    app/a.py:1:8 warning [ruff/F401] `os` imported but unused\n\
                    app/b.py:1:2 warning [ruff/E225] missing whitespace around operator\n";
        assert_eq!(out, want);
        // files limits the report; max_results the length
        let out = run(&f, &tool, json!({"files": ["app/a.py"]})).await;
        assert!(out.contains("1 finding ") && !out.contains("b.py"), "{out}");
        let out = run(&f, &tool, json!({"max_results": 1})).await;
        assert!(out.contains("... 2 more not shown"), "{out}");
    }

    #[test]
    fn secrets_are_recognized_by_name() {
        let configured = vec!["MY_PROVIDER_KEY".to_string()];
        for (name, want) in [
            ("ANTHROPIC_API_KEY", true),
            ("OPENAI_API_KEY", true),
            ("AWS_SECRET_ACCESS_KEY", true),
            ("GITHUB_TOKEN", true),
            ("GH_TOKEN", true),
            ("MY_PROVIDER_KEY", true),
            ("CODEFORME_TEST_GROQ_KEY", true),
            ("CODEFORME_ANYTHING", true),
            ("CARGO_REGISTRIES_PRIVATE_TOKEN", true),
            ("CARGO_REGISTRIES_PRIVATE_INDEX", false),
            ("PATH", false),
            ("HOME", false),
            ("CARGO_HOME", false),
            ("RUSTUP_HOME", false),
        ] {
            assert_eq!(is_secret_name(name, &configured), want, "{name}");
        }
        let vars = ["PATH", "GH_TOKEN", "MY_PROVIDER_KEY", "HOME"].map(OsString::from);
        assert_eq!(
            secret_vars(vars.into_iter(), &configured),
            ["GH_TOKEN", "MY_PROVIDER_KEY"].map(OsString::from)
        );
    }

    #[tokio::test]
    async fn a_configured_secret_is_not_in_the_linters_environment() {
        let f = ruff_fixture();
        let path = script(
            &f,
            "fake-ruff.sh",
            "echo \"home=${HOME-unset} path=${PATH:+set}\" > env.txt; echo '[]'",
        );
        let run_with = |scrub: Vec<String>| {
            Lint::new(SandboxConfig {
                mode: SandboxMode::Off,
                extra_write_paths: Vec::new(),
                scrub_env: scrub,
            })
            .with_program("ruff", "sh", &[&path])
        };
        // HOME stands in for a configured api_key_env that is set in this process
        run(&f, &run_with(vec![]), json!({})).await;
        assert!(
            !f.read("env.txt").contains("home=unset"),
            "{}",
            f.read("env.txt")
        );
        run(&f, &run_with(vec!["HOME".into()]), json!({})).await;
        assert_eq!(f.read("env.txt").trim(), "home=unset path=set");
    }

    #[tokio::test]
    async fn the_tool_passes_the_arguments_the_prompt_shows() {
        let f = ruff_fixture();
        let tool = lint_with(&f, "ruff", "echo \"$@\" > args.txt; echo '[]'");
        let out = run(&f, &tool, json!({"files": ["app/a.py"]})).await;
        assert!(out.contains("0 findings"), "{out}");
        assert_eq!(
            f.read("args.txt").trim(),
            "check --output-format=json --no-cache app/a.py"
        );
    }

    #[tokio::test]
    async fn clippy_paths_are_relative_to_the_cargo_workspace_root_not_the_member() {
        let f = Fixture::new(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/a\"]\n"),
            ("crates/a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("crates/a/src/lib.rs", ""),
        ]);
        // cargo run in the member prints paths from the workspace root
        let body = r#"echo "$@" > args.txt
echo '{"reason":"compiler-message","message":{"message":"m","code":{"code":"clippy::x"},"level":"warning","spans":[{"file_name":"crates/a/src/lib.rs","line_start":3,"column_start":1,"is_primary":true}]}}'
"#;
        let tool = lint_with(&f, "clippy", body);
        let out = run(&f, &tool, json!({"path": "crates/a"})).await;
        assert!(
            out.contains("crates/a/src/lib.rs:3:1 warning [clippy/clippy::x] m"),
            "{out}"
        );
        // only the member is checked, not the whole workspace
        assert_eq!(
            f.read("crates/a/args.txt").trim(),
            "clippy --message-format=json --all-targets"
        );
        // files filters on the same workspace-relative names
        let out = run(
            &f,
            &tool,
            json!({"path": "crates/a", "files": ["crates/a/src/lib.rs"]}),
        )
        .await;
        assert!(out.contains("1 finding "), "{out}");
        let out = run(
            &f,
            &tool,
            json!({"path": "crates/a", "files": ["other.rs"]}),
        )
        .await;
        assert!(!out.contains("lib.rs:3"), "{out}");
        // from the workspace root the whole workspace is checked
        run(&f, &tool, json!({})).await;
        assert_eq!(
            f.read("args.txt").trim(),
            "clippy --message-format=json --workspace --all-targets"
        );
    }

    #[tokio::test]
    async fn project_wide_linters_only_report_on_the_requested_files() {
        let f = Fixture::new(&[("Cargo.toml", ""), ("src/lib.rs", ""), ("src/main.rs", "")]);
        let line = |file: &str| {
            format!(
                r#"echo '{{"reason":"compiler-message","message":{{"message":"m {file}","code":{{"code":"clippy::x"}},"level":"warning","spans":[{{"file_name":"{file}","line_start":3,"column_start":1,"is_primary":true}}]}}}}'
"#
            )
        };
        let body = format!("{}{}", line("src/lib.rs"), line("src/main.rs"));
        let tool = lint_with(&f, "clippy", &body);
        let out = run(&f, &tool, json!({})).await;
        assert!(out.contains("2 findings"), "{out}");
        let out = run(&f, &tool, json!({"files": ["src/main.rs", "README.md"]})).await;
        assert!(
            out.contains("1 finding ")
                && out.contains("src/main.rs:3:1 warning [clippy/clippy::x] m src/main.rs"),
            "{out}"
        );
        assert!(!out.contains("lib.rs"), "{out}");
    }

    #[tokio::test]
    async fn a_missing_program_is_reported_not_raised() {
        let f = Fixture::new(&[("pyproject.toml", ""), ("go.mod", "")]);
        let tool = Lint::new(sandbox(SandboxMode::Off))
            .with_program("ruff", "/nonexistent/ruff", &[])
            .with_program("golangci-lint", "/nonexistent/golangci-lint", &[]);
        let out = run(&f, &tool, json!({})).await;
        assert!(
            out.starts_with("no linter ran\n")
                && out.contains("ruff: not installed (`/nonexistent/ruff` not found)")
                && out.contains("golangci-lint: not installed"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_program_by_name_is_looked_up_on_path() {
        let f = Fixture::new(&[("pyproject.toml", "")]);
        let tool = Lint::new(sandbox(SandboxMode::Off)).with_program(
            "ruff",
            "codeforme-surely-not-a-program",
            &[],
        );
        let out = run(&f, &tool, json!({})).await;
        assert!(
            out.contains(
                "ruff: not installed (`codeforme-surely-not-a-program` not found on PATH)"
            ),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_missing_interpreter_is_not_called_a_missing_linter() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new(&[("pyproject.toml", "")]);
        let prog = f.dir.path().join("ruff-wrapper");
        std::fs::write(&prog, "#!/nonexistent/interpreter\necho '[]'\n").unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tool = Lint::new(sandbox(SandboxMode::Off)).with_program(
            "ruff",
            &prog.display().to_string(),
            &[],
        );
        let out = run(&f, &tool, json!({})).await;
        assert!(
            out.contains("ruff: could not be started") && out.contains("its interpreter"),
            "{out}"
        );
        assert!(!out.contains("not installed"), "{out}");
    }

    #[tokio::test]
    async fn files_that_are_all_hidden_do_not_widen_to_the_whole_project() {
        let mut f = ruff_fixture();
        f.write("secret/s.py", b"import os\n");
        f.deny(&["secret/**"]);
        let tool = lint_with(&f, "ruff", "echo ran > ran.txt; echo '[]'");
        let out = run(&f, &tool, json!({"files": ["secret/s.py"]})).await;
        assert!(
            out.starts_with("no linter ran: all given files are hidden by permission rules\n"),
            "{out}"
        );
        assert!(!f.dir.path().join("ran.txt").exists());
        // one visible file still runs
        let out = run(&f, &tool, json!({"files": ["secret/s.py", "app/a.py"]})).await;
        assert!(out.contains("ran ruff"), "{out}");
    }

    #[tokio::test]
    async fn truncated_output_is_reported_even_when_it_parses() {
        let f = Fixture::new(&[("Cargo.toml", ""), ("src/lib.rs", "")]);
        // one finding, then 17 MiB of blank lines the clippy parser skips without a word
        let body = r#"echo '{"reason":"compiler-message","message":{"message":"m","code":null,"level":"warning","spans":[{"file_name":"src/lib.rs","line_start":1,"column_start":1,"is_primary":true}]}}'
head -c 17825792 /dev/zero | tr '\0' '\n'
"#;
        let tool = lint_with(&f, "clippy", body);
        let out = run(&f, &tool, json!({})).await;
        assert!(out.contains("ran clippy: 1 finding"), "{out}");
        assert!(
            out.contains(
                "clippy: the output was cut at 16 MiB; findings after that point are missing"
            ),
            "{out}"
        );
    }

    #[tokio::test]
    async fn pipes_held_open_by_a_background_process_are_noted() {
        if std::process::Command::new("setsid")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipping: setsid is not installed");
            return;
        }
        let f = ruff_fixture();
        let tool = lint_with(
            &f,
            "ruff",
            "setsid -f sh -c 'echo $$ > escaped.pid; exec sleep 4'; until [ -s escaped.pid ]; do sleep 0.02; done; echo '[]'",
        );
        let out = run(&f, &tool, json!({})).await;
        assert!(out.contains("ran ruff"), "{out}");
        assert!(
            out.contains(&format!("ruff: {PIPES_STILL_OPEN_NOTE}")),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_missing_cargo_clippy_is_not_installed_too() {
        let f = Fixture::new(&[("Cargo.toml", "")]);
        let tool = lint_with(
            &f,
            "clippy",
            "echo 'error: no such command: `clippy`' >&2; exit 101",
        );
        let out = run(&f, &tool, json!({})).await;
        assert!(
            out.contains("clippy: not installed (error: no such command: `clippy`)"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_timeout_kills_the_linter_and_is_reported() {
        let f = Fixture::new(&[("pyproject.toml", "")]);
        let tool = lint_with(&f, "ruff", "sleep 300 & echo $! > bg.pid; sleep 300");
        let started = Instant::now();
        let out = run(&f, &tool, json!({"timeout_secs": 1})).await;
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(out.contains("ruff: timed out after 1s"), "{out}");
        let pid: i32 = f.read("bg.pid").trim().parse().unwrap();
        for _ in 0..50 {
            // SAFETY: signal 0 only checks for existence.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the background process {pid} survived the timeout");
    }

    #[tokio::test]
    async fn a_linter_that_fails_shows_its_error() {
        let f = Fixture::new(&[("pyproject.toml", "")]);
        let tool = lint_with(&f, "ruff", "echo 'ruff: invalid config' >&2; exit 2");
        let out = run(&f, &tool, json!({})).await;
        assert!(
            out.contains("ruff: failed (exit code 2):\n    ruff: invalid config"),
            "{out}"
        );
        // output that is not the expected JSON is a failure, whatever the exit code
        let tool = lint_with(&f, "ruff", "echo 'warning: not json'");
        let out = run(&f, &tool, json!({})).await;
        assert!(
            out.contains("ruff: failed (exit code 0; its output is not JSON"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn an_older_golangci_lint_is_retried_with_its_own_flags() {
        let f = Fixture::new(&[("go.mod", "")]);
        let body = r#"case "$*" in
  *--output.json.path*) echo 'Error: unknown flag: --output.json.path' >&2; exit 3;;
esac
echo "$*" > args.txt
echo '{"Issues":[{"FromLinter":"errcheck","Text":"unchecked","Pos":{"Filename":"main.go","Line":4,"Column":2}}]}'
exit 1
"#;
        let tool = lint_with(&f, "golangci-lint", body);
        let out = run(&f, &tool, json!({})).await;
        assert!(
            out.contains("main.go:4:2 warning [golangci-lint/errcheck] unchecked"),
            "{out}"
        );
        assert_eq!(f.read("args.txt").trim(), "run --out-format json ./...");
    }

    #[tokio::test]
    async fn shellcheck_gets_the_shell_files_and_nothing_is_run_without_a_project() {
        let f = Fixture::new(&[("run.sh", "echo $1\n"), ("sub/x.sh", "")]);
        let body = "echo \"$@\" > args.txt\necho '{\"comments\":[{\"file\":\"run.sh\",\"line\":1,\"column\":6,\"level\":\"info\",\"code\":2086,\"message\":\"Quote it.\"}]}'\nexit 1\n";
        let tool = lint_with(&f, "shellcheck", body);
        let out = run(&f, &tool, json!({})).await;
        assert!(
            out.contains("run.sh:1:6 info [shellcheck/SC2086] Quote it."),
            "{out}"
        );
        assert_eq!(f.read("args.txt").trim(), "-f json1 run.sh sub/x.sh");
        let f = Fixture::new(&[("README.md", "")]);
        let out = run(&f, &Lint::new(sandbox(SandboxMode::Off)), json!({})).await;
        assert!(out.starts_with("no linters detected"), "{out}");
    }

    #[tokio::test]
    async fn findings_in_denied_or_outside_paths_are_hidden() {
        let mut f = Fixture::new(&[
            ("pyproject.toml", ""),
            ("app/a.py", ""),
            ("secret/k.py", ""),
        ]);
        f.deny(&["secret/**"]);
        let root = f.root().canonicalize().unwrap();
        let body = format!(
            r#"cat <<'JSON'
[{{"code":"F401","filename":"{r}/app/a.py","location":{{"column":1,"row":1}},"message":"shown"}},
 {{"code":"F401","filename":"{r}/secret/k.py","location":{{"column":1,"row":1}},"message":"classified"}},
 {{"code":"F401","filename":"/usr/lib/other.py","location":{{"column":1,"row":1}},"message":"elsewhere"}}]
JSON
"#,
            r = root.display()
        );
        let tool = lint_with(&f, "ruff", &body);
        let out = run(&f, &tool, json!({})).await;
        assert!(out.contains("1 finding ") && out.contains("shown"), "{out}");
        assert!(
            !out.contains("classified") && !out.contains("elsewhere"),
            "{out}"
        );
        assert!(out.contains("(1 path hidden by permission rules)"), "{out}");
    }

    #[tokio::test]
    async fn bad_inputs_are_refused() {
        let f = ruff_fixture();
        let tool = Lint::new(sandbox(SandboxMode::Off));
        for (input, want) in [
            (json!({"linters": ["pylint"]}), "unknown linter `pylint`"),
            (json!({"files": ["../x.py"]}), "outside"),
            (json!({"path": "app/a.py"}), "must be a directory"),
            (json!({"path": "../.."}), "outside"),
            (json!({"nope": 1}), "unknown field"),
        ] {
            let e = f.run(&tool, input.clone()).await.unwrap_err().to_string();
            assert!(e.contains(want), "{input}: {e}");
        }
    }

    /// Linters write build output (target/) in the workspace: the sandbox must allow it.
    #[tokio::test]
    async fn the_sandbox_allows_build_output_in_the_workspace() {
        if !supported() {
            eprintln!("skipping: Landlock is not supported here");
            return;
        }
        let f = Fixture::new(&[("pyproject.toml", "")]);
        let path = script(
            &f,
            "fake.sh",
            "mkdir -p target/debug && echo built > target/debug/out; echo '[]'",
        );
        let tool = Lint::new(sandbox(SandboxMode::Landlock)).with_program("ruff", "sh", &[&path]);
        let out = run(&f, &tool, json!({})).await;
        assert!(out.contains("0 findings"), "{out}");
        assert_eq!(f.read("target/debug/out").trim(), "built");
    }
}
