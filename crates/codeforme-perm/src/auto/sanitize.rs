//! Allow rules that auto mode must not honour.
//!
//! A rule such as `python *` or `npm run *` lets the model run any code it likes without a
//! question, and with it any call the classifier is there to judge. While auto mode is on
//! those rules are ignored and the user is told which, so they can write narrower ones.
//! Whatever the rules say about a specific command (`cargo build *`, `npm run build`) is
//! left alone.

use crate::rules::{
    Action, DANGEROUS_FLAGS, EXACT_ONLY_PROGRAMS, PermissionsConfig, Rule, dangerous_flags,
    is_dangerous_arg, program_name,
};

/// Interpreters: they run whatever code or script they are given.
const INTERPRETERS: &[&str] = &[
    "python",
    "python2",
    "python3",
    "node",
    "nodejs",
    "deno",
    "bun",
    "ruby",
    "perl",
    "php",
    "lua",
    "luajit",
    "Rscript",
    "julia",
    "pwsh",
    "powershell",
    "tclsh",
    "osascript",
];

/// Programs that run the project's own scripts or tasks, with the subcommands that do (an
/// empty list: any use does). Only a rule with a wildcard is a problem: `npm run build` runs
/// one named script, `npm run *` any of them, including one the model just wrote.
const RUNNERS: &[(&str, &[&str])] = &[
    ("npx", &[]),
    ("bunx", &[]),
    ("pnpx", &[]),
    ("make", &[]),
    ("gmake", &[]),
    ("just", &[]),
    ("rake", &[]),
    ("task", &[]),
    ("npm", &["run", "run-script", "exec", "x", "start"]),
    ("pnpm", &["run", "exec", "dlx", "start"]),
    ("yarn", &["run", "exec", "dlx", "start"]),
    ("bun", &["run", "x"]),
    ("cargo", &["run", "install", "script"]),
    ("go", &["run", "generate"]),
    ("uv", &["run", "tool"]),
    ("poetry", &["run"]),
    ("pipx", &["run"]),
];

const GLOB_CHARS: &[char] = &['*', '?', '[', '{'];

fn has_glob(s: &str) -> bool {
    s.contains(GLOB_CHARS)
}

/// A rule or setting that auto mode ignores, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ignored {
    /// What it is, as the user wrote it.
    pub what: String,
    pub why: &'static str,
}

impl std::fmt::Display for Ignored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.what, self.why)
    }
}

/// Why `rule` grants arbitrary code execution, if it does.
fn grants_code_execution(rule: &Rule) -> Option<&'static str> {
    if rule.action != Action::Allow || (rule.tool != "bash" && rule.tool != "*") {
        return None;
    }
    let Some(pattern) = rule.pattern.as_deref().map(str::trim) else {
        return Some("allows every call");
    };
    let words: Vec<&str> = pattern.split_whitespace().collect();
    let Some(program) = words.first().map(|w| program_name(w)) else {
        return Some("allows every call");
    };
    if !has_glob(pattern) {
        // one exact command: whatever it runs, the model cannot choose it
        return None;
    }
    if has_glob(words[0]) {
        return Some("any program");
    }
    if let Some((_, subcommands)) = RUNNERS.iter().find(|(name, _)| *name == program) {
        let second = words.get(1).copied();
        if subcommands.is_empty()
            || second.is_none_or(has_glob)
            || second.is_some_and(|s| subcommands.contains(&s))
        {
            return Some("runs any script or task of the project");
        }
        return None;
    }
    if INTERPRETERS.contains(&program) {
        let flags = DANGEROUS_FLAGS
            .iter()
            .find(|(name, _)| *name == program)
            .map_or(&[][..], |(_, flags)| *flags);
        let code_selected_by_glob = words.get(1).is_some_and(|w| has_glob(w))
            || (words.get(1).is_some_and(|w| w.starts_with('-'))
                && words.get(2).is_some_and(|w| has_glob(w)));
        let inline_code = words.iter().skip(1).any(|w| is_dangerous_arg(w, flags));
        if code_selected_by_glob || inline_code {
            return Some("an interpreter given any code or script");
        }
        return None;
    }
    if EXACT_ONLY_PROGRAMS.contains(&program) {
        return Some("a shell, wrapper or tool that runs other programs");
    }
    let second = words.get(1).copied();
    if let Some((_, subcommands)) = CONTAINER_TOOLS.iter().find(|(name, _)| *name == program) {
        if second.is_none_or(|s| has_glob(s) || subcommands.contains(&s)) {
            return Some("a container or cluster tool that runs programs in or on it");
        }
        return None;
    }
    if program == "git" {
        // Flags after a subcommand run commands or write files (`fetch --upload-pack`,
        // `log --output`, `diff --ext-diff`, `grep -O`, `archive --exec`), so a glob is kept
        // only for subcommands that have none: they only read repository state.
        if second.is_some_and(|s| SAFE_GIT_SUBCOMMANDS.contains(&s)) {
            return None;
        }
        return Some("git with a flag that runs a command or writes a file");
    }
    if !dangerous_flags(program).is_empty() {
        // a flag that runs a program can come anywhere in the command line
        return Some("a tool that a flag turns into a way to run any program");
    }
    None
}

/// Git subcommands that read repository state and take no flag that runs a command or
/// writes a file.
const SAFE_GIT_SUBCOMMANDS: &[&str] = &[
    "status",
    "rev-parse",
    "ls-files",
    "describe",
    "merge-base",
    "show-ref",
];

/// Container and orchestration tools, with the subcommands that run something. A rule that
/// leaves the subcommand open grants a container with the workspace mounted, or a command
/// in a pod: arbitrary code outside what the classifier would look at.
const CONTAINER_TOOLS: &[(&str, &[&str])] = &[
    (
        "docker",
        &["run", "exec", "create", "compose", "build", "cp", "buildx"],
    ),
    (
        "podman",
        &["run", "exec", "create", "compose", "build", "cp", "machine"],
    ),
    (
        "nerdctl",
        &["run", "exec", "create", "compose", "build", "cp"],
    ),
    (
        "kubectl",
        &[
            "run", "exec", "apply", "create", "debug", "cp", "replace", "patch", "edit",
        ],
    ),
    ("helm", &["install", "upgrade", "template", "plugin"]),
];

fn describe_rule(index: usize, rule: &Rule) -> String {
    match &rule.pattern {
        Some(p) => format!("rule {index}: allow {} `{p}`", rule.tool),
        None => format!("rule {index}: allow {}", rule.tool),
    }
}

/// `config` for a session in auto mode, and what had to go.
pub fn sanitize(config: &PermissionsConfig) -> (PermissionsConfig, Vec<Ignored>) {
    let mut ignored = Vec::new();
    let mut kept = config.clone();
    kept.rules = config
        .rules
        .iter()
        .enumerate()
        .filter(|(i, rule)| match grants_code_execution(rule) {
            Some(why) => {
                ignored.push(Ignored {
                    what: describe_rule(i + 1, rule),
                    why,
                });
                false
            }
            None => true,
        })
        .map(|(_, r)| r.clone())
        .collect();
    if config.default == Action::Allow {
        kept.default = Action::Ask;
        ignored.push(Ignored {
            what: "`permissions.default = \"allow\"`".into(),
            why: "allows every call; treated as `ask`",
        });
    }
    (kept, ignored)
}

/// The note shown when auto mode starts, or `None` when nothing was ignored.
pub fn note(ignored: &[Ignored]) -> Option<String> {
    if ignored.is_empty() {
        return None;
    }
    let list: Vec<String> = ignored.iter().map(Ignored::to_string).collect();
    Some(format!(
        "auto mode ignores permission settings that allow arbitrary code to run: {}. \
         Narrower rules, such as `cargo build *`, still apply",
        list.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allow(tool: &str, pattern: Option<&str>) -> Rule {
        Rule {
            tool: tool.into(),
            pattern: pattern.map(str::to_string),
            action: Action::Allow,
        }
    }

    #[test]
    fn broad_allow_rules_are_ignored_and_narrow_ones_kept() {
        let cases: [(&str, Option<&str>, bool); 66] = [
            ("bash", None, true),
            ("*", None, true),
            ("bash", Some("*"), true),
            ("bash", Some("** **"), true),
            ("bash", Some("py*"), true),
            ("bash", Some("python *"), true),
            ("bash", Some("python3 -c *"), true),
            ("bash", Some("python3 scripts/*.py"), true),
            ("bash", Some("python3 -m *"), true),
            ("bash", Some("node *"), true),
            ("bash", Some("/usr/bin/ruby *"), true),
            ("bash", Some("perl -e *"), true),
            ("bash", Some("bash *"), true),
            ("bash", Some("sh *"), true),
            ("bash", Some("sudo *"), true),
            ("bash", Some("env *"), true),
            ("bash", Some("xargs *"), true),
            ("bash", Some("npm run *"), true),
            ("bash", Some("npm *"), true),
            ("bash", Some("npx *"), true),
            ("bash", Some("pnpm exec *"), true),
            ("bash", Some("cargo run *"), true),
            ("bash", Some("cargo *"), true),
            ("bash", Some("make *"), true),
            ("bash", Some("make test*"), true),
            ("bash", Some("go run *"), true),
            ("bash", Some("git *"), true),
            ("bash", Some("git -c *"), true),
            ("bash", Some("git config *"), true),
            ("bash", Some("git fetch *"), true),
            ("bash", Some("git ls-remote *"), true),
            ("bash", Some("git clone *"), true),
            ("bash", Some("git push *"), true),
            ("bash", Some("git log *"), true),
            ("bash", Some("git diff *"), true),
            ("bash", Some("git show *"), true),
            ("bash", Some("git grep *"), true),
            ("bash", Some("git archive *"), true),
            ("bash", Some("tar *"), true),
            ("bash", Some("tar -xf *"), true),
            ("bash", Some("rsync *"), true),
            ("bash", Some("docker *"), true),
            ("bash", Some("docker run *"), true),
            ("bash", Some("podman exec *"), true),
            ("bash", Some("kubectl *"), true),
            ("bash", Some("kubectl apply *"), true),
            ("bash", Some("helm install *"), true),
            // narrow: a named program with a named subcommand or script
            ("bash", Some("cargo build *"), false),
            ("bash", Some("cargo test *"), false),
            ("bash", Some("git status *"), false),
            ("bash", Some("python3 -m pytest *"), false),
            ("bash", Some("python tools/lint.py *"), false),
            ("bash", Some("npm test"), false),
            ("bash", Some("npm run build"), false),
            ("bash", Some("make test"), false),
            ("bash", Some("ls *"), false),
            ("bash", Some("git rev-parse *"), false),
            ("bash", Some("git ls-files *"), false),
            ("bash", Some("git log"), false),
            ("bash", Some("docker ps *"), false),
            ("bash", Some("kubectl get *"), false),
            // other tools and other actions are not about the shell
            ("edit", Some("src/**"), false),
            ("write", None, false),
            ("web_fetch", Some("*.example.com"), false),
            ("read_file", Some("*"), false),
            ("grep", None, false),
        ];
        for (tool, pattern, ignored) in cases {
            let (kept, gone) = sanitize(&PermissionsConfig {
                rules: vec![allow(tool, pattern)],
                ..PermissionsConfig::default()
            });
            assert_eq!(!gone.is_empty(), ignored, "{tool} {pattern:?}: {gone:?}");
            assert_eq!(kept.rules.is_empty(), ignored, "{tool} {pattern:?}");
        }
    }

    #[test]
    fn only_allow_rules_are_touched_and_order_is_kept() {
        let ask = Rule {
            action: Action::Ask,
            ..allow("bash", Some("python *"))
        };
        let deny = Rule {
            action: Action::Deny,
            ..allow("bash", None)
        };
        let config = PermissionsConfig {
            rules: vec![
                deny.clone(),
                allow("bash", Some("python *")),
                ask.clone(),
                allow("bash", Some("cargo build *")),
            ],
            ..PermissionsConfig::default()
        };
        let (kept, gone) = sanitize(&config);
        assert_eq!(
            kept.rules,
            [deny, ask, allow("bash", Some("cargo build *"))]
        );
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].what, "rule 2: allow bash `python *`");
    }

    #[test]
    fn a_default_of_allow_becomes_ask() {
        for (default, ignored) in [
            (Action::Allow, true),
            (Action::Ask, false),
            (Action::Deny, false),
        ] {
            let (kept, gone) = sanitize(&PermissionsConfig {
                default,
                ..PermissionsConfig::default()
            });
            assert_eq!(gone.len(), usize::from(ignored));
            assert_eq!(kept.default, if ignored { Action::Ask } else { default });
        }
    }

    #[test]
    fn the_note_lists_each_ignored_setting() {
        assert_eq!(note(&[]), None);
        let (_, gone) = sanitize(&PermissionsConfig {
            rules: vec![allow("bash", Some("npm run *")), allow("bash", None)],
            ..PermissionsConfig::default()
        });
        let text = note(&gone).unwrap();
        assert!(text.contains("rule 1: allow bash `npm run *`"), "{text}");
        assert!(
            text.contains("rule 2: allow bash (allows every call)"),
            "{text}"
        );
    }
}
