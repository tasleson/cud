//! Rules, defaults and the decision procedure.

use crate::hard_deny::{bash_hard_deny, write_hard_deny};
use crate::request::{Request, ToolClass};
use globset::GlobBuilder;
use serde::Deserialize;
use std::sync::Mutex;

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
    /// Glob. For file tools it must match the workspace-relative path of every file the
    /// call touches; for `bash` it is matched against the whole command. `*` matches any
    /// characters, including `/` and spaces. Without a pattern the rule matches every call.
    pub pattern: Option<String>,
    pub action: Action,
}

/// The `[permissions]` table.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionsConfig {
    /// Applies to tools that are not read-only and matched no rule.
    #[serde(default)]
    pub default: Action,
    #[serde(default)]
    pub rules: Vec<Rule>,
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

pub struct Policy {
    config: PermissionsConfig,
    mode: Mode,
    /// "Always" answers from this session; consulted before the configured rules.
    session: Mutex<Vec<Rule>>,
}

fn glob_matches(pattern: &str, subject: &str) -> bool {
    GlobBuilder::new(pattern)
        .literal_separator(false)
        .build()
        .is_ok_and(|g| g.compile_matcher().is_match(subject))
}

fn rule_matches(rule: &Rule, req: &Request) -> bool {
    if rule.tool != "*" && rule.tool != req.tool {
        return false;
    }
    let Some(pattern) = &rule.pattern else {
        return true;
    };
    match (req.class, &req.command) {
        (ToolClass::Shell, Some(cmd)) => glob_matches(pattern, cmd),
        _ => !req.paths.is_empty() && req.paths.iter().all(|p| glob_matches(pattern, p)),
    }
}

impl Policy {
    pub fn new(config: PermissionsConfig, mode: Mode) -> Result<Policy, PolicyError> {
        for (i, r) in config.rules.iter().enumerate() {
            if let Some(p) = &r.pattern
                && let Err(e) = GlobBuilder::new(p).build()
            {
                return Err(PolicyError::BadPattern {
                    index: i + 1,
                    tool: r.tool.clone(),
                    pattern: p.clone(),
                    reason: e.to_string(),
                });
            }
        }
        Ok(Policy {
            config,
            mode,
            session: Mutex::default(),
        })
    }

    /// Decide without asking anyone.
    pub fn decide(&self, req: &Request) -> Decision {
        if let Some(why) = write_hard_deny(req) {
            return Decision::Deny(why);
        }
        if req.class == ToolClass::Shell
            && let Some(why) = req.command.as_deref().and_then(bash_hard_deny)
        {
            return Decision::Deny(format!("this shell command is blocked ({why})"));
        }
        if self.mode == Mode::ReadOnly && req.class != ToolClass::ReadOnly {
            return Decision::Deny(
                "read-only mode is on: write tools and the shell are disabled".into(),
            );
        }
        let session = self.session.lock().unwrap();
        let action = session
            .iter()
            .chain(&self.config.rules)
            .find(|r| rule_matches(r, req))
            .map(|r| r.action)
            .unwrap_or(match req.class {
                ToolClass::ReadOnly => Action::Allow,
                _ => self.config.default,
            });
        match action {
            Action::Allow => Decision::Allow,
            Action::Deny => {
                Decision::Deny(format!("denied by a permissions rule for `{}`", req.tool))
            }
            Action::Ask if self.mode == Mode::AutoYes => Decision::Allow,
            Action::Ask => Decision::Ask,
        }
    }

    /// Remember an "always" answer for the rest of the session. For the shell the grant
    /// covers the command's first word (`cargo *`); other tools are granted wholesale.
    pub fn allow_always(&self, req: &Request) {
        let pattern = req.command.as_deref().and_then(|c| {
            let first = c.split_whitespace().next()?;
            first
                .chars()
                .all(|ch| ch.is_alphanumeric() || "-_./".contains(ch))
                .then(|| format!("{first} *"))
                .or_else(|| Some(c.to_string()))
        });
        // A command like `cargo` alone must match `cargo *` too.
        let mut rules = vec![Rule {
            tool: req.tool.clone(),
            pattern: pattern.clone(),
            action: Action::Allow,
        }];
        if let Some(p) = pattern.as_deref().and_then(|p| p.strip_suffix(" *")) {
            rules.push(Rule {
                tool: req.tool.clone(),
                pattern: Some(p.to_string()),
                action: Action::Allow,
            });
        }
        self.session.lock().unwrap().extend(rules);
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
            (bash("cargo build && rm x"), Decision::Allow), // glob sees the whole string
            (bash("ls"), Decision::Allow),
            (bash("ls -la"), Decision::Ask),
            (
                bash("git push origin"),
                Decision::Deny("denied by a permissions rule for `bash`".into()),
            ),
            (edit("src/a.rs"), Decision::Allow),
            (edit("src/deep/a.rs"), Decision::Allow),
            (edit("lib/a.rs"), Decision::Ask),
            (
                edit("secrets/key"),
                Decision::Deny("denied by a permissions rule for `edit`".into()),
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
                Decision::Deny("denied by a permissions rule for `read_file`".into()),
            ),
        ] {
            assert_eq!(p.decide(&r), want, "{}", r.summary);
        }
        // first match wins: an earlier broad allow beats a later deny
        let p = Policy::new(
            cfg(&[("bash", None, Allow), ("bash", Some("rm *"), Deny)], Ask),
            Mode::Normal,
        )
        .unwrap();
        assert_eq!(p.decide(&bash("rm x")), Decision::Allow);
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
        let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
        let cargo = req("bash", json!({"command": "cargo test"}));
        assert_eq!(p.decide(&cargo), Decision::Ask);
        p.allow_always(&cargo);
        assert_eq!(
            p.decide(&req("bash", json!({"command": "cargo build --release"}))),
            Decision::Allow
        );
        assert_eq!(
            p.decide(&req("bash", json!({"command": "cargo"}))),
            Decision::Allow
        );
        assert_eq!(
            p.decide(&req("bash", json!({"command": "make"}))),
            Decision::Ask
        );
        let edit = req(
            "edit",
            json!({"path": "a", "old_string": "a", "new_string": "b"}),
        );
        p.allow_always(&edit);
        assert_eq!(p.decide(&edit), Decision::Allow);
        assert_eq!(
            p.decide(&req("write", json!({"path": "a", "content": ""}))),
            Decision::Ask
        );
        // a grant never lifts a hard deny
        p.allow_always(&req("bash", json!({"command": "rm file"})));
        assert!(matches!(
            p.decide(&req("bash", json!({"command": "rm -rf /"}))),
            Decision::Deny(_)
        ));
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
}
