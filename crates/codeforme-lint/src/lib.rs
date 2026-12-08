//! Linters the `lint` tool knows: how to detect them in a project, the command line to run
//! them with, and how to turn their machine-readable output into [`Diagnostic`]s.
//!
//! Everything here is pure (no process is started), so the permission layer can show the
//! exact commands a call would run, and the parsers can be tested on captured output.
//! Adding a linter means adding one entry to [`LINTERS`] and a parser in [`parsers`].

mod parsers;

use std::path::{Path, PathBuf};

/// Most files handed to one linker invocation by a file search (shellcheck).
pub const MAX_FILES_PER_RUN: usize = 500;
/// How many files the prompt line spells out before it summarizes.
const DISPLAY_FILES: usize = 5;
const ESLINT_LOCAL: &str = "node_modules/.bin/eslint";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
    Info,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
        }
    }
}

/// One finding as a linter reported it. `path` is as printed by the linter: absolute, or
/// relative to the directory it ran in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawDiagnostic {
    pub path: String,
    pub line: u32,
    pub column: u32,
    pub severity: Severity,
    pub rule: String,
    pub message: String,
}

/// A finding with a workspace-relative path, as shown to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub linter: &'static str,
    pub raw: RawDiagnostic,
}

impl Diagnostic {
    /// `path:line:col severity [linter/rule] message`
    pub fn render(&self) -> String {
        let r = &self.raw;
        let rule = if r.rule.is_empty() { "-" } else { &r.rule };
        // one line per finding, whatever the message holds
        let message = r.message.split_whitespace().collect::<Vec<_>>().join(" ");
        format!(
            "{}:{}:{} {} [{}/{}] {}",
            r.path,
            r.line,
            r.column,
            r.severity.as_str(),
            self.linter,
            rule,
            message
        )
    }
}

/// How a linter's output is turned into findings.
pub type Parser = fn(&str) -> Result<Vec<RawDiagnostic>, String>;

/// What decides that a project uses a linter.
#[derive(Debug, Clone, Copy)]
pub enum Marker {
    /// Any of these files in the project directory.
    Files(&'static [&'static str]),
    /// Any of the files, or a `package.json` with the key.
    FilesOrPackageKey(&'static [&'static str], &'static str),
    /// At least one file with this extension below the project directory.
    Extension(&'static str),
}

/// How the linter takes the code to check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// It checks the whole project; a file list only filters what is reported.
    Project,
    /// The files to check are arguments (the project directory when none are given, or
    /// the files found by the marker's extension).
    Files,
}

#[derive(Debug)]
pub struct Linter {
    pub id: &'static str,
    /// The program, found on `PATH`.
    pub program: &'static str,
    pub args: &'static [&'static str],
    /// A second set of arguments for older versions that reject `args` with "unknown flag".
    pub fallback_args: Option<&'static [&'static str]>,
    pub marker: Marker,
    pub scope: Scope,
    /// Extensions of the files it checks; used to leave out files it cannot lint.
    pub extensions: &'static [&'static str],
    /// Exit codes that mean "ran, findings may follow" (anything else is a failure
    /// unless findings were parsed).
    pub ok_exit_codes: &'static [i32],
    /// Text in stderr that means the linter itself is missing (a cargo subcommand).
    pub missing_stderr: Option<&'static str>,
    /// A project-local program preferred over the one on `PATH`, relative to the project.
    pub local_program: Option<&'static str>,
    /// A cargo subcommand: it reports paths relative to the cargo workspace root, which is
    /// not always the directory it runs in (see [`cargo_workspace_root`]).
    pub cargo: bool,
    pub parse: Parser,
}

/// Every linter, in the order they run.
pub const LINTERS: &[Linter] = &[
    Linter {
        id: "clippy",
        program: "cargo",
        args: &[
            "clippy",
            "--message-format=json",
            "--workspace",
            "--all-targets",
        ],
        fallback_args: None,
        marker: Marker::Files(&["Cargo.toml"]),
        scope: Scope::Project,
        extensions: &["rs"],
        ok_exit_codes: &[0],
        missing_stderr: Some("no such command"),
        local_program: None,
        cargo: true,
        parse: parsers::clippy,
    },
    Linter {
        id: "ruff",
        program: "ruff",
        args: &["check", "--output-format=json", "--no-cache"],
        fallback_args: None,
        marker: Marker::Files(&["pyproject.toml", "ruff.toml", ".ruff.toml"]),
        scope: Scope::Files,
        extensions: &["py", "pyi"],
        ok_exit_codes: &[0, 1],
        missing_stderr: None,
        local_program: None,
        cargo: false,
        parse: parsers::ruff,
    },
    Linter {
        id: "eslint",
        program: "eslint",
        args: &["-f", "json", "--no-error-on-unmatched-pattern"],
        fallback_args: None,
        marker: Marker::FilesOrPackageKey(
            &[
                "eslint.config.js",
                "eslint.config.mjs",
                "eslint.config.cjs",
                "eslint.config.ts",
                ".eslintrc",
                ".eslintrc.js",
                ".eslintrc.cjs",
                ".eslintrc.json",
                ".eslintrc.yml",
                ".eslintrc.yaml",
            ],
            "eslintConfig",
        ),
        scope: Scope::Files,
        extensions: &["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue"],
        ok_exit_codes: &[0, 1],
        missing_stderr: None,
        local_program: Some(ESLINT_LOCAL),
        cargo: false,
        parse: parsers::eslint,
    },
    Linter {
        id: "golangci-lint",
        program: "golangci-lint",
        // version 2; version 1 only knows `--out-format json`
        args: &["run", "--output.json.path", "stdout", "./..."],
        fallback_args: Some(&["run", "--out-format", "json", "./..."]),
        marker: Marker::Files(&["go.mod"]),
        scope: Scope::Project,
        extensions: &["go"],
        ok_exit_codes: &[0, 1],
        missing_stderr: None,
        local_program: None,
        cargo: false,
        parse: parsers::golangci,
    },
    Linter {
        id: "shellcheck",
        program: "shellcheck",
        args: &["-f", "json1"],
        fallback_args: None,
        marker: Marker::Extension("sh"),
        scope: Scope::Files,
        extensions: &["sh", "bash"],
        ok_exit_codes: &[0, 1],
        missing_stderr: None,
        local_program: None,
        cargo: false,
        parse: parsers::shellcheck,
    },
];

pub fn linter(id: &str) -> Option<&'static Linter> {
    LINTERS.iter().find(|l| l.id == id)
}

/// One command to run.
#[derive(Debug, Clone)]
pub struct Run {
    pub linter: &'static Linter,
    /// As given to the operating system: a name for `PATH` or an absolute path.
    pub program: String,
    pub args: Vec<String>,
    pub fallback_args: Option<Vec<String>>,
    /// The directory it runs in.
    pub cwd: PathBuf,
    /// The directory the paths it prints are relative to: `cwd`, except for cargo, which
    /// reports them relative to the root of the cargo workspace.
    pub paths_from: PathBuf,
    /// Workspace-relative files the report is limited to (empty: everything). File-scoped
    /// linters get them as arguments too; the report is filtered either way.
    pub only: Vec<String>,
    /// File arguments were left out because there were too many.
    pub files_truncated: bool,
    /// How many files are arguments (not the project directory).
    file_args: usize,
}

impl Run {
    /// The command as the permission prompt shows it. The program is shown as written
    /// (a project-local one relative to the project); long file lists are summarized.
    pub fn display(&self) -> String {
        let program = Path::new(&self.program)
            .strip_prefix(&self.cwd)
            .map_or_else(|_| self.program.clone(), |p| p.display().to_string());
        let fixed = self.args.len() - self.file_args;
        let mut parts = vec![program];
        parts.extend(self.args[..fixed].iter().cloned());
        let files = &self.args[fixed..];
        if files.len() <= DISPLAY_FILES {
            parts.extend(files.iter().cloned());
        } else {
            parts.extend(files[..DISPLAY_FILES].iter().cloned());
            parts.push(format!("... ({} files)", files.len()));
        }
        parts.join(" ")
    }
}

/// The result of planning a call: what to run, and why something is not run.
#[derive(Debug, Default)]
pub struct Plan {
    pub runs: Vec<Run>,
    /// Linters asked for or detected that do not run, with the reason.
    pub skipped: Vec<(String, String)>,
}

/// What to lint.
pub struct Request<'a> {
    /// The canonical workspace root.
    pub root: &'a Path,
    /// The directory to detect linters in and run them from (inside `root`).
    pub dir: &'a Path,
    /// Restrict to these linter ids (empty: every one that is detected).
    pub linters: &'a [String],
    /// Workspace-relative files to limit the report to (empty: everything).
    pub files: &'a [String],
}

fn extension(path: &str) -> &str {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
}

/// Files below `dir` with `ext`, not ignored by git's ignore rules, at most `max`.
fn find_by_extension(dir: &Path, ext: &str, max: usize) -> (Vec<PathBuf>, bool) {
    let mut found = Vec::new();
    for entry in ignore::WalkBuilder::new(dir).build().flatten() {
        if entry.file_type().is_some_and(|t| t.is_file())
            && entry.path().extension().and_then(|e| e.to_str()) == Some(ext)
        {
            if found.len() == max {
                found.sort();
                return (found, true);
            }
            found.push(entry.into_path());
        }
    }
    // a stable command line, whatever order the directory lists its entries in
    found.sort();
    (found, false)
}

fn relative_arg(dir: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(dir).unwrap_or(path).display().to_string();
    // never mistaken for an option
    if rel.starts_with('-') {
        format!("./{rel}")
    } else {
        rel
    }
}

fn package_has_key(dir: &Path, key: &str) -> bool {
    std::fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .is_some_and(|v| v.get(key).is_some())
}

/// Is `linter` in use in `dir`?
pub fn detected(linter: &Linter, dir: &Path) -> bool {
    match linter.marker {
        Marker::Files(names) => names.iter().any(|n| dir.join(n).is_file()),
        Marker::FilesOrPackageKey(names, key) => {
            names.iter().any(|n| dir.join(n).is_file()) || package_has_key(dir, key)
        }
        Marker::Extension(ext) => !find_by_extension(dir, ext, 1).0.is_empty(),
    }
}

/// Decide which commands to run.
pub fn plan(req: &Request<'_>) -> Result<Plan, String> {
    for id in req.linters {
        if linter(id).is_none() {
            let known: Vec<&str> = LINTERS.iter().map(|l| l.id).collect();
            return Err(format!(
                "unknown linter `{id}` (known: {})",
                known.join(", ")
            ));
        }
    }
    let dir_rel = req.dir.strip_prefix(req.root).unwrap_or(Path::new(""));
    // the requested files below the directory, relative to it
    let in_dir: Vec<(&String, PathBuf)> = req
        .files
        .iter()
        .filter_map(|f| {
            Path::new(f)
                .strip_prefix(dir_rel)
                .ok()
                // a deleted file cannot be linted
                .filter(|r| req.dir.join(r).is_file())
                .map(|r| (f, r.to_path_buf()))
        })
        .collect();
    let mut plan = Plan::default();
    for l in LINTERS {
        let asked = req.linters.iter().any(|id| id == l.id);
        if !req.linters.is_empty() && !asked {
            continue;
        }
        if !detected(l, req.dir) {
            if asked {
                plan.skipped.push((
                    l.id.to_string(),
                    "no project files for it were found".into(),
                ));
            }
            continue;
        }
        let relevant: Vec<&(&String, PathBuf)> = in_dir
            .iter()
            .filter(|(f, _)| l.extensions.contains(&extension(f)))
            .collect();
        if !req.files.is_empty() && relevant.is_empty() {
            plan.skipped.push((
                l.id.to_string(),
                "none of the given files are its kind".into(),
            ));
            continue;
        }
        let local = l
            .local_program
            .map(|p| req.dir.join(p))
            .filter(|p| p.is_file())
            .map(|p| p.display().to_string());
        let mut args: Vec<String> = l.args.iter().map(|a| a.to_string()).collect();
        let paths_from = if l.cargo {
            cargo_workspace_root(req.dir)
        } else {
            req.dir.to_path_buf()
        };
        // Run from a member of a larger workspace, `--workspace` would lint all of it
        // (and take far longer than the directory asked for): check just that package.
        if l.cargo && paths_from != req.dir {
            args.retain(|a| a != "--workspace");
        }
        let fallback = l
            .fallback_args
            .map(|a| a.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        let (mut file_args, mut truncated) = (0, false);
        if l.scope == Scope::Files {
            let files: Vec<String> = if !req.files.is_empty() {
                relevant
                    .iter()
                    .map(|(_, r)| relative_arg(Path::new(""), r))
                    .collect()
            } else if let Marker::Extension(ext) = l.marker {
                let (found, more) = find_by_extension(req.dir, ext, MAX_FILES_PER_RUN);
                truncated = more;
                found.iter().map(|p| relative_arg(req.dir, p)).collect()
            } else {
                vec![".".to_string()]
            };
            file_args = files.len();
            args.extend(files);
        }
        plan.runs.push(Run {
            linter: l,
            program: local.unwrap_or_else(|| l.program.to_string()),
            args,
            fallback_args: fallback,
            cwd: req.dir.to_path_buf(),
            paths_from,
            only: relevant.iter().map(|(f, _)| (*f).clone()).collect(),
            files_truncated: truncated,
            file_args,
        });
    }
    Ok(plan)
}

/// Whether the `Cargo.toml` text has a `[workspace]` table (also implied by a
/// `[workspace.*]` subtable).
fn declares_workspace(manifest: &str) -> bool {
    manifest.lines().any(|l| {
        l.trim()
            .strip_prefix("[workspace")
            .is_some_and(|r| r.starts_with(']') || r.starts_with('.'))
    })
}

/// The root of the cargo workspace `dir` belongs to: the nearest directory at or above it
/// whose `Cargo.toml` has a `[workspace]` table (cargo's own rule), else `dir` itself. Cargo
/// prints the paths in its messages relative to this directory, not to where it ran.
pub fn cargo_workspace_root(dir: &Path) -> PathBuf {
    dir.ancestors()
        .find(|d| {
            std::fs::read_to_string(d.join("Cargo.toml")).is_ok_and(|m| declares_workspace(&m))
        })
        .unwrap_or(dir)
        .to_path_buf()
}

/// A workspace-relative, `/`-separated form of a path a linter printed, or `None` when it
/// points outside the workspace.
pub fn workspace_path(root: &Path, dir: &Path, printed: &str) -> Option<String> {
    let abs = if Path::new(printed).is_absolute() {
        PathBuf::from(printed)
    } else {
        dir.join(printed)
    };
    // resolve `.` and `..` without touching the file system
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    let rel = out.strip_prefix(root).ok()?;
    Some(
        rel.components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// Sort for display: errors first, then by path and position.
pub fn sort(diagnostics: &mut [Diagnostic]) {
    diagnostics.sort_by(|a, b| {
        (
            a.raw.severity,
            &a.raw.path,
            a.raw.line,
            a.raw.column,
            a.linter,
        )
            .cmp(&(
                b.raw.severity,
                &b.raw.path,
                b.raw.line,
                b.raw.column,
                b.linter,
            ))
    });
}

#[cfg(test)]
mod tests;
