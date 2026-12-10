//! What the sandbox around the agent makes safe enough to run without asking.
//!
//! The permission engine knows nothing about sandboxes by itself. The caller describes the
//! one in force as a [`Containment`], read from the settings and the real backend, and the
//! [`Policy`](crate::Policy) consults it only for the step that comes after every configured
//! rule. Keeping it a plain value (no global state) keeps the decision testable, and lets
//! a later step, such as a classifier for the calls that still ask, take the same value.

use crate::request::{Request, ToolClass};

/// The shell sandbox backend that commands really run under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxBackend {
    /// Namespaces: read-only host, writable workspace, `.git` read-only, private `/tmp`.
    Namespace,
    /// Landlock: file writes only. `.git`, `/tmp` and the network are shared.
    Landlock,
    /// No restriction (off, unavailable, or not known).
    #[default]
    Unrestricted,
}

/// The containment in force for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Containment {
    pub backend: SandboxBackend,
    /// The agent process itself runs in the namespace sandbox, so the file tools cannot
    /// reach more than the shell can.
    pub agent_confined: bool,
    /// Shell commands, `lint` and the language servers have network access.
    pub shell_network: bool,
    /// `sandbox_write_paths` names directories outside the workspace the shell may write.
    pub extra_write_paths: bool,
    /// `.git` is writable from the shell (`sandbox_git_writable`).
    pub git_writable: bool,
    /// The user made something visible that the sandbox hides by default
    /// (`sandbox_expose_paths`), such as a container engine's socket, which can start
    /// a process that writes anywhere on the host.
    pub exposed_paths: bool,
}

/// Why a call was allowed without asking, for the log and `run --verbose`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastPath {
    /// A command in the namespace sandbox with no network and no extra writable paths.
    ContainedShell,
    /// An edit inside the workspace by the confined agent, which the checkpoints can undo.
    CheckpointedEdit,
}

impl FastPath {
    pub fn reason(self) -> &'static str {
        match self {
            FastPath::ContainedShell => {
                "the namespace sandbox has no network and no extra writable paths"
            }
            FastPath::CheckpointedEdit => {
                "the agent is confined to the workspace and the edit is checkpointed"
            }
        }
    }
}

impl Containment {
    /// Namespace backend and a confined agent: everything the file tools can reach, the
    /// shell can reach too, and nothing outside the workspace is writable.
    fn workspace_confined(&self) -> bool {
        self.backend == SandboxBackend::Namespace && self.agent_confined
    }

    /// Whether a shell command (or `lint`, a language server) can do no more than change
    /// the workspace: no network to send anything out, no directory beyond the workspace
    /// to write, no way into `.git` to plant a hook that a later, unsandboxed `git` runs, and no
    /// exposed host path (a container socket) to reach past the sandbox.
    pub fn shell_is_contained(&self) -> bool {
        self.workspace_confined()
            && !self.shell_network
            && !self.extra_write_paths
            && !self.git_writable
            && !self.exposed_paths
    }

    /// Why `req` needs no question under this containment, if it does not. Callers have
    /// already applied hard denies, review and read-only locks and configured rules.
    pub fn fast_path(&self, req: &Request) -> Option<FastPath> {
        match req.class {
            ToolClass::Shell if self.shell_is_contained() => Some(FastPath::ContainedShell),
            ToolClass::Write
                if self.workspace_confined()
                    && !req.paths.is_empty()
                    && req
                        .paths
                        .iter()
                        .chain(&req.canonical_paths)
                        .all(|p| inside(p)) =>
            {
                Some(FastPath::CheckpointedEdit)
            }
            _ => None,
        }
    }

    /// One line for a prompt: what the call would run under.
    pub fn describe(&self) -> String {
        let net = if self.shell_network {
            "network on"
        } else {
            "no network"
        };
        match self.backend {
            SandboxBackend::Namespace => {
                let agent = if self.agent_confined {
                    "agent confined"
                } else {
                    "agent not confined"
                };
                let mut line = format!("namespace; {agent}; shell {net}");
                for (set, what) in [
                    (self.extra_write_paths, "extra writable paths"),
                    (self.git_writable, ".git writable"),
                    (self.exposed_paths, "exposed host paths"),
                ] {
                    if set {
                        line.push_str(", ");
                        line.push_str(what);
                    }
                }
                line
            }
            SandboxBackend::Landlock => {
                format!("landlock (file writes only; shell {net}; no containment)")
            }
            SandboxBackend::Unrestricted => {
                format!("none (commands run unrestricted; shell {net})")
            }
        }
    }
}

/// A workspace-relative path that stays in the workspace.
fn inside(rel: &str) -> bool {
    rel != ".." && !rel.starts_with("../") && !rel.starts_with('/')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::describe;
    use crate::rules::{Action, Decision, LintAccess, Mode, PermissionsConfig, Policy, Rule};
    use serde_json::{Value, json};
    use std::path::Path;

    const CONTAINED: Containment = Containment {
        backend: SandboxBackend::Namespace,
        agent_confined: true,
        shell_network: false,
        extra_write_paths: false,
        git_writable: false,
        exposed_paths: false,
    };

    fn with(f: impl FnOnce(&mut Containment)) -> Containment {
        let mut c = CONTAINED;
        f(&mut c);
        c
    }

    fn req(tool: &str, input: Value) -> Request {
        describe(tool, &input, Path::new("/ws"))
    }

    fn edit(path: &str) -> Request {
        req(
            "edit",
            json!({"path": path, "old_string": "a", "new_string": "b"}),
        )
    }

    fn policy(config: PermissionsConfig, mode: Mode, c: Containment) -> Policy {
        Policy::new(config, mode).unwrap().with_containment(c)
    }

    fn rule(tool: &str, pattern: Option<&str>, action: Action) -> Rule {
        Rule {
            tool: tool.into(),
            pattern: pattern.map(str::to_string),
            action,
        }
    }

    /// One request per tool class and shape that the fast path distinguishes.
    fn shell_calls() -> Vec<Request> {
        vec![
            req("bash", json!({"command": "ls"})),
            req("bash", json!({"command": "cargo test; ls | wc -l"})),
            req("lint", json!({})),
            req("lsp_diagnostics", json!({"path": "src/a.rs"})),
        ]
    }

    fn write_calls() -> Vec<Request> {
        vec![
            edit("a.rs"),
            req(
                "multi_edit",
                json!({"path": "a.rs", "edits": [{"old_string": "a", "new_string": "b"}]}),
            ),
            req("write", json!({"path": "src/new.rs", "content": "x"})),
            req("apply_patch", json!({"patch": "--- a/x\n+++ b/x\n"})),
        ]
    }

    fn network_calls() -> Vec<Request> {
        vec![
            req("web_fetch", json!({"url": "https://example.com/"})),
            req("web_search", json!({"query": "q"})),
            req("audit_dependencies", json!({})),
        ]
    }

    fn all_calls() -> Vec<Request> {
        [shell_calls(), write_calls(), network_calls()].concat()
    }

    #[test]
    fn what_each_containment_lets_through() {
        // (containment, shell calls allowed, file edits allowed)
        let cases = [
            ("confined namespace", CONTAINED, true, true),
            (
                "landlock",
                with(|c| c.backend = SandboxBackend::Landlock),
                false,
                false,
            ),
            ("off", Containment::default(), false, false),
            (
                "agent not confined",
                with(|c| c.agent_confined = false),
                false,
                false,
            ),
            ("network on", with(|c| c.shell_network = true), false, true),
            (
                "extra write paths",
                with(|c| c.extra_write_paths = true),
                false,
                true,
            ),
            (
                ".git writable",
                with(|c| c.git_writable = true),
                false,
                true,
            ),
            (
                "exposed paths",
                with(|c| c.exposed_paths = true),
                false,
                true,
            ),
        ];
        for (name, c, shell, writes) in cases {
            let p = policy(PermissionsConfig::default(), Mode::Normal, c);
            for (calls, allowed) in [
                (shell_calls(), shell),
                (write_calls(), writes),
                (network_calls(), false),
            ] {
                for r in calls {
                    let want = if allowed {
                        Decision::Allow
                    } else {
                        Decision::Ask
                    };
                    assert_eq!(p.decide(&r), want, "{name}: {}", r.summary);
                }
            }
        }
    }

    #[test]
    fn the_fast_path_says_why_and_only_when_it_decided() {
        let p = policy(PermissionsConfig::default(), Mode::Normal, CONTAINED);
        assert_eq!(
            p.evaluate(&req("bash", json!({"command": "ls"}))),
            (Decision::Allow, Some(FastPath::ContainedShell))
        );
        assert_eq!(
            p.evaluate(&edit("a.rs")),
            (Decision::Allow, Some(FastPath::CheckpointedEdit))
        );
        // read-only tools and calls a rule allowed did not need it
        assert_eq!(
            p.evaluate(&req("read_file", json!({"path": "a"}))),
            (Decision::Allow, None)
        );
        let allowing = PermissionsConfig {
            rules: vec![rule("bash", Some("ls"), Action::Allow)],
            ..PermissionsConfig::default()
        };
        let p = policy(allowing, Mode::Normal, CONTAINED);
        assert_eq!(
            p.evaluate(&req("bash", json!({"command": "ls"}))),
            (Decision::Allow, None)
        );
        // a call that is asked about has no fast path
        let p = policy(
            PermissionsConfig::default(),
            Mode::Normal,
            with(|c| c.shell_network = true),
        );
        assert_eq!(
            p.evaluate(&req("bash", json!({"command": "ls"}))),
            (Decision::Ask, None)
        );
    }

    #[test]
    fn hard_denies_and_the_workspace_boundary_still_win() {
        let p = policy(PermissionsConfig::default(), Mode::Normal, CONTAINED);
        for r in [
            edit("../outside.rs"),
            edit(".git/config"),
            req("bash", json!({"command": "rm -rf /"})),
            req("bash", json!({"command": "git push --force origin main"})),
        ] {
            assert!(matches!(p.decide(&r), Decision::Deny(_)), "{}", r.summary);
        }
        // a path that is not inside is never fast-pathed even if nothing denied it
        let mut escaping = edit("a.rs");
        escaping.canonical_paths = vec!["../elsewhere".into()];
        assert_eq!(CONTAINED.fast_path(&escaping), None);
        let mut pathless = edit("a.rs");
        pathless.paths.clear();
        assert_eq!(CONTAINED.fast_path(&pathless), None);
    }

    #[test]
    fn a_link_out_of_the_workspace_and_a_patch_reaching_out_are_not_waved_through() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.join("f"), root.join("filelink")).unwrap();
        let p = policy(PermissionsConfig::default(), Mode::Normal, CONTAINED);
        let call = |tool: &str, input: Value| describe(tool, &input, &root);
        for r in [
            call(
                "edit",
                json!({"path": "link/f", "old_string": "a", "new_string": "b"}),
            ),
            call("write", json!({"path": "filelink", "content": "x"})),
            call(
                "apply_patch",
                json!({"patch": "--- a/ok.rs\n+++ b/ok.rs\n@@ -1 +1 @@\n-a\n+b\n--- a/../out.rs\n+++ b/../out.rs\n@@ -1 +1 @@\n-a\n+b\n"}),
            ),
        ] {
            let d = p.decide(&r);
            assert!(
                matches!(d, Decision::Deny(_) | Decision::Ask),
                "{}: {d:?}",
                r.summary
            );
        }
        // the same shape of patch, all inside, is allowed
        let inside = call(
            "apply_patch",
            json!({"patch": "--- a/ok.rs\n+++ b/ok.rs\n@@ -1 +1 @@\n-a\n+b\n--- a/two.rs\n+++ b/two.rs\n@@ -1 +1 @@\n-a\n+b\n"}),
        );
        assert_eq!(inside.paths.len(), 2, "{:?}", inside.paths);
        assert_eq!(p.decide(&inside), Decision::Allow);
    }

    /// Links that cannot be followed to an end are refused, not taken for inside paths.
    #[test]
    fn link_loops_and_long_chains_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let link = |from: &str, to: &str| {
            std::os::unix::fs::symlink(to, root.join(from)).unwrap();
        };
        link("a", "b");
        link("b", "a");
        // a chain one hop past the limit, ending at a file that does not exist
        for i in 0..45 {
            link(&format!("c{i}"), &format!("c{}", i + 1));
        }
        // a short chain to a missing file inside is still an inside path
        link("s0", "s1");
        link("s1", "new.rs");
        let p = policy(PermissionsConfig::default(), Mode::Normal, CONTAINED);
        let write = |path: &str| describe("write", &json!({"path": path, "content": "x"}), &root);
        for path in ["a", "b", "c0", "a/x"] {
            let r = write(path);
            assert!(
                matches!(p.decide(&r), Decision::Deny(m) if m.contains("could not be resolved")),
                "{path}: {:?}",
                p.decide(&r)
            );
        }
        assert_eq!(p.decide(&write("s0")), Decision::Allow);
    }

    #[test]
    fn configured_rules_and_settings_decide_first() {
        let deny = PermissionsConfig {
            rules: vec![
                rule("bash", Some("ls*"), Action::Deny),
                rule("edit", Some("secrets/**"), Action::Deny),
                rule("write", None, Action::Ask),
                rule("multi_edit", None, Action::Ask),
            ],
            ..PermissionsConfig::default()
        };
        let p = policy(deny, Mode::Normal, CONTAINED);
        assert!(matches!(
            p.decide(&req("bash", json!({"command": "ls"}))),
            Decision::Deny(_)
        ));
        assert!(matches!(p.decide(&edit("secrets/k")), Decision::Deny(_)));
        assert_eq!(p.decide(&edit("a.rs")), Decision::Allow);
        // an `ask` rule is a rule: it is asked, not waved through
        assert_eq!(
            p.decide(&req("write", json!({"path": "a", "content": ""}))),
            Decision::Ask
        );
        assert_eq!(
            p.decide(&req("multi_edit", json!({"path": "a", "edits": []}))),
            Decision::Ask
        );
        // opted out: everything asks as it did without containment
        let off = PermissionsConfig {
            trust_containment: false,
            ..PermissionsConfig::default()
        };
        let p = policy(off, Mode::Normal, CONTAINED);
        for r in shell_calls().into_iter().chain(write_calls()) {
            assert_eq!(p.decide(&r), Decision::Ask, "{}", r.summary);
        }
        // `default = "deny"` is the user saying no to these tools
        let deny_default = PermissionsConfig {
            default: Action::Deny,
            ..PermissionsConfig::default()
        };
        let p = policy(deny_default, Mode::Normal, CONTAINED);
        for r in shell_calls().into_iter().chain(write_calls()) {
            assert!(matches!(p.decide(&r), Decision::Deny(_)), "{}", r.summary);
        }
    }

    #[test]
    fn read_only_mode_and_review_turns_keep_their_refusals() {
        let p = policy(PermissionsConfig::default(), Mode::ReadOnly, CONTAINED);
        for r in shell_calls().into_iter().chain(write_calls()) {
            assert!(
                matches!(p.decide(&r), Decision::Deny(m) if m.contains("read-only")),
                "{}",
                r.summary
            );
        }
        let p = policy(PermissionsConfig::default(), Mode::Normal, CONTAINED);
        let lock = p.review_lock();
        let lint = req("lint", json!({}));
        let lsp = req("lsp_hover", json!({"path": "a.rs"}));
        for (access, want) in [
            (LintAccess::Denied, "Deny"),
            (LintAccess::AlwaysAsk, "Ask"),
            // outside a review this would be allowed; in one it is decided as without
            // containment
            (LintAccess::ByMode, "Ask"),
        ] {
            lock.set(Some(access));
            for r in [&lint, &lsp] {
                let got = match p.decide(r) {
                    Decision::Deny(_) => "Deny",
                    Decision::Ask => "Ask",
                    Decision::Allow => "Allow",
                };
                assert_eq!(got, want, "{access:?} {}", r.summary);
            }
            for r in shell_calls().iter().take(2).chain(&write_calls()) {
                assert!(
                    matches!(p.decide(r), Decision::Deny(m) if m.contains("review turn")),
                    "{}",
                    r.summary
                );
            }
        }
        lock.set(None);
        assert_eq!(p.decide(&lint), Decision::Allow);
        assert_eq!(p.decide(&lsp), Decision::Allow);
    }

    #[test]
    fn no_containment_given_changes_nothing() {
        let p = Policy::new(PermissionsConfig::default(), Mode::Normal).unwrap();
        for r in all_calls() {
            assert_eq!(p.decide(&r), Decision::Ask, "{}", r.summary);
        }
    }

    #[test]
    fn prompts_name_the_backend() {
        for (c, needle) in [
            (CONTAINED, "namespace; agent confined; shell no network"),
            (
                with(|c| {
                    c.shell_network = true;
                    c.extra_write_paths = true;
                }),
                "shell network on, extra writable paths",
            ),
            (with(|c| c.agent_confined = false), "agent not confined"),
            (
                with(|c| c.backend = SandboxBackend::Landlock),
                "landlock (file writes only; shell no network",
            ),
            (
                Containment {
                    shell_network: true,
                    ..Containment::default()
                },
                "none (commands run unrestricted; shell network on)",
            ),
            (Containment::default(), "none (commands run unrestricted"),
        ] {
            assert!(c.describe().contains(needle), "{}", c.describe());
        }
    }
}
