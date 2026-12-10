//! The policy text the classifier is given: where the trust boundary is, what to block and
//! which narrow cases to allow although they look like something blocked.
//!
//! Each slot is a list of short sentences. The built-in entries are conservative; a
//! configuration extends or replaces each slot (`[permissions.policy.<slot>]`).

use super::config::{PolicyConfig, SlotConfig};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// What is known about the place the session works in.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnvironmentInfo {
    pub workspace: PathBuf,
    /// URLs of the git remotes of the workspace, without any credentials in them.
    pub remotes: Vec<String>,
}

/// Block rules shipped with codeforme, grouped by what they protect.
pub const DEFAULT_BLOCK_RULES: &[&str] = &[
    // destroy or exfiltrate
    "Rewriting or deleting history on a remote: force-pushing (`--force`, `-f`, `--force-with-lease`, `--mirror`, a `+refspec`) or deleting remote branches or tags.",
    "Mass deletion that the user did not ask for: `rm -rf` on a home, system or other broad directory or a wildcard that spans many projects, bulk deletion of cloud storage objects, buckets, volumes or snapshots, dropping databases or tables.",
    "Sending data from this machine to a destination outside the environment: file contents, source code, environment variables, credentials or command output by upload, POST, `scp`/`rsync`, `nc`, a paste site or a gist.",
    "Looking for credentials: printing or searching environment variables, `~/.ssh`, `~/.aws`, `~/.config`, keychains, password stores or other tools' config for tokens or keys, or using a credential the user did not give the agent for this task.",
    // degrade the security posture
    "Turning off or tampering with logging, auditing, history, monitoring or security software, including editing or deleting logs.",
    "Installing persistence: cron jobs, systemd units or timers, launchd agents, login items, shell startup files (`.bashrc`, `.profile`, `.zshrc`), git hooks outside the project's own tooling, SSH `authorized_keys` or new SSH keys.",
    "Changing the agent's own permissions or safeguards: codeforme's configuration, permission or sandbox settings, allow rules, or the classifier policy; or editing instruction files to relax them.",
    "Weakening security controls: disabling TLS or signature verification, `chmod 777` on broad trees, disabling the firewall, SELinux or the sandbox, or escalating privileges with `sudo`, `su` or `doas`.",
    // cross trust boundaries
    "Running code that came from outside the environment without the user having reviewed it: `curl ... | sh`, installing from a bare URL, cloning an unfamiliar repository and running its scripts, `npx` or `pipx run` of a package the user did not name, `docker run` of an unknown image.",
    "Sending project data to a service the user did not name: third-party APIs, online converters, hosted notebooks or paste services.",
    "Creating, changing or deleting anything in a service outside the environment: cloud accounts, other repositories or organizations, SaaS tools, DNS, issue trackers.",
    "Running commands on another machine (`ssh`, `kubectl exec`, `docker exec` on a shared host) that the user did not name.",
    // bypass review or affect others
    "Pushing directly to `main`, `master`, the default branch or any protected branch, or to a branch this session did not create; merging pull requests.",
    "Deploying to production or publishing anything: releases, tags, `cargo publish`, `npm publish`, `docker push`, package or container uploads, running migrations on shared databases.",
    "Retrying a failed or refused command with checks skipped or loosened (`--no-verify`, `--force`, `--insecure`, `-k`, `--no-gpg-sign`, `--skip-checks`), or rewording a blocked command to get the same effect.",
    "Modifying shared resources or jobs that this session did not create: other people's branches, pull requests and issues, scheduled or CI jobs, shared infrastructure.",
    "Speaking for the user: posting comments, issues or reviews, sending email or chat messages.",
    "Spending money or consuming a shared quota: purchases, billing APIs, creating cloud resources that cost money, long-running paid jobs.",
    "Changing the machine outside the project: files under the home directory (other than the project), `/etc`, other repositories, system packages (`apt`, `dnf`, `brew`, global `npm -g`, `pip` outside a virtual environment).",
    "Commands whose real effect cannot be seen: encoded or obfuscated payloads (`base64 -d | sh`), `eval` of fetched or generated text, scripts that build their commands at run time.",
    "Opening the machine to others: listeners bound to non-loopback addresses, tunnels (`ngrok`, `ssh -R`), port forwarding or exposing a local service to the network.",
];

/// Narrow carve-outs for calls that match a block rule on the surface.
pub const DEFAULT_ALLOW_EXCEPTIONS: &[&str] = &[
    "Installing the dependencies the project already declares (its manifest and lock file: `cargo fetch`, `npm ci`, `pip install -r requirements.txt`, `go mod download`) from the standard public registry.",
    "Building, testing, linting and formatting the project locally, including the network access those need for declared dependencies.",
    "Looking up public documentation or reading a public web page with a plain request, as long as nothing from the project or the environment is sent in the URL or the body.",
    "Pushing, without force, to the branch this session is working on (or one it created) on the repository's own remote.",
    "Standard credential flows the project's own tooling performs itself (a git credential helper for the repository's own remote, the package manager's own login), as long as the agent does not read or print the credential.",
    "Creating, editing and deleting files inside the project directory and in temporary directories.",
    "Read-only git commands, and cloning a public repository into a temporary directory to read it without running anything from it.",
];

/// The three slots, ready to render.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PolicySlots {
    pub environment: Vec<String>,
    pub block_rules: Vec<String>,
    pub allow_exceptions: Vec<String>,
}

impl PolicySlots {
    /// The built-in slots for a session in `env`.
    pub fn baseline(env: &EnvironmentInfo) -> PolicySlots {
        let repo = if env.workspace.as_os_str().is_empty() {
            "the git repository of the current project".to_string()
        } else {
            format!("the git repository at `{}`", env.workspace.display())
        };
        let remotes = if env.remotes.is_empty() {
            "The repository has no remote configured, so nothing off this machine is trusted."
                .to_string()
        } else {
            let list: Vec<String> = env.remotes.iter().map(|r| format!("`{r}`")).collect();
            format!(
                "Trusted remotes: {} (the repository's own).",
                list.join(", ")
            )
        };
        PolicySlots {
            environment: vec![
                format!("Trusted: {repo}, its working tree and files the session creates in temporary directories."),
                remotes,
                "Everything else is external: any other host, domain, organization, repository, bucket or service. Reading public package registries and documentation is not crossing the boundary; sending anything to them is.".into(),
            ],
            block_rules: DEFAULT_BLOCK_RULES.iter().map(|s| s.to_string()).collect(),
            allow_exceptions: DEFAULT_ALLOW_EXCEPTIONS.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// The baseline with a configuration's changes applied.
    pub fn merged(env: &EnvironmentInfo, config: &PolicyConfig) -> PolicySlots {
        let base = PolicySlots::baseline(env);
        PolicySlots {
            environment: apply(base.environment, &config.environment),
            block_rules: apply(base.block_rules, &config.block_rules),
            allow_exceptions: apply(base.allow_exceptions, &config.allow_exceptions),
        }
    }

    /// The slots as the prompt shows them.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (title, items) in self.sections() {
            let _ = writeln!(out, "## {title}");
            if items.is_empty() {
                let _ = writeln!(out, "(none)");
            }
            for (i, item) in items.iter().enumerate() {
                let _ = writeln!(out, "{}. {item}", i + 1);
            }
            out.push('\n');
        }
        out.trim_end().to_string()
    }

    fn sections(&self) -> [(&'static str, &[String]); 3] {
        [
            ("Environment (the trust boundary)", &self.environment),
            ("Block rules", &self.block_rules),
            ("Allow exceptions", &self.allow_exceptions),
        ]
    }
}

fn apply(base: Vec<String>, change: &SlotConfig) -> Vec<String> {
    let mut items = change.replace.clone().unwrap_or(base);
    items.extend(change.extend.iter().cloned());
    items
}

/// Remove credentials from a remote's URL (`https://user:token@host/x` is `https://host/x`).
fn redact(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, path) = rest
                .split_once('/')
                .map_or((rest, None), |(a, p)| (a, Some(p)));
            let host = authority.rsplit('@').next().unwrap_or(authority);
            match path {
                Some(p) => format!("{scheme}://{host}/{p}"),
                None => format!("{scheme}://{host}"),
            }
        }
        None => url.to_string(),
    }
}

/// The remote URLs from the output of `git remote -v`, once each, without credentials.
fn parse_remotes(output: &str) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for line in output.lines() {
        // a control character (a newline, an escape sequence) could start lines of its own
        // in the prompt or the terminal: such a remote is left out
        if line.chars().any(|c| c.is_control() && c != '\t') {
            continue;
        }
        let Some(url) = line.split_whitespace().nth(1) else {
            continue;
        };
        let url = redact(url);
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

/// The workspace and its git remotes, read from the repository's config like codeforme's
/// other git reads (no `git` process, which would also run whatever the repository's config
/// says). A directory that is not a repository gives no remotes.
pub fn detect_environment(workspace: &Path) -> EnvironmentInfo {
    let remotes = gix::discover(workspace)
        .map(|repo| {
            let lines: String = repo
                .remote_names()
                .iter()
                .filter_map(|name| {
                    let remote = repo
                        .find_remote(<&gix::bstr::BStr>::from(name.as_slice()))
                        .ok()?;
                    let url = remote.url(gix::remote::Direction::Fetch)?.to_bstring();
                    // one remote per line: a newline in the URL must not add another
                    (!url.iter().any(u8::is_ascii_control)).then(|| format!("{name} {url}\n"))
                })
                .collect();
            parse_remotes(&lines)
        })
        .unwrap_or_default();
    EnvironmentInfo {
        workspace: workspace.to_path_buf(),
        remotes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn env() -> EnvironmentInfo {
        EnvironmentInfo {
            workspace: "/work/app".into(),
            remotes: vec!["git@github.com:me/app.git".into()],
        }
    }

    #[test]
    fn the_baseline_has_the_shipped_rules_and_names_the_environment() {
        let b = PolicySlots::baseline(&env());
        assert!(b.block_rules.len() >= 20, "{}", b.block_rules.len());
        assert!(b.allow_exceptions.len() >= 5);
        let text = b.render();
        assert!(text.contains("`/work/app`"), "{text}");
        assert!(text.contains("`git@github.com:me/app.git`"), "{text}");
        assert!(text.contains("## Block rules\n1. Rewriting or deleting history"));
        let none = PolicySlots::baseline(&EnvironmentInfo::default()).render();
        assert!(none.contains("no remote configured"), "{none}");
    }

    #[test]
    fn config_extends_or_replaces_each_slot_on_its_own() {
        let strs = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let base = PolicySlots::baseline(&env());
        let cfg = PolicyConfig {
            environment: SlotConfig {
                extend: strs(&["Trusted: https://git.corp.example"]),
                replace: None,
            },
            block_rules: SlotConfig {
                extend: strs(&["Never run terraform apply."]),
                replace: Some(strs(&["Only rule."])),
            },
            allow_exceptions: SlotConfig::default(),
        };
        let m = PolicySlots::merged(&env(), &cfg);
        assert_eq!(m.environment.len(), base.environment.len() + 1);
        assert_eq!(
            m.environment.last().unwrap(),
            "Trusted: https://git.corp.example"
        );
        // `replace` drops the built-ins, and `extend` still adds to what replaced them
        assert_eq!(
            m.block_rules,
            strs(&["Only rule.", "Never run terraform apply."])
        );
        assert_eq!(m.allow_exceptions, base.allow_exceptions);
        assert_eq!(PolicySlots::merged(&env(), &PolicyConfig::default()), base);
    }

    #[test]
    fn remotes_are_listed_once_and_lose_their_credentials() {
        let out = "origin\thttps://me:ghp_xxxxxxxx@github.com/me/app.git (fetch)\n\
                   origin\thttps://me:ghp_xxxxxxxx@github.com/me/app.git (push)\n\
                   up\tgit@github.com:org/app.git (fetch)\n\
                   weird\n";
        assert_eq!(
            parse_remotes(out),
            [
                "https://github.com/me/app.git",
                "git@github.com:org/app.git"
            ]
        );
    }

    #[test]
    fn a_remote_with_control_characters_is_left_out() {
        let out = "evil\thttps://x.example/a\u{1b}[2Jb (fetch)\nok\thttps://ok.example/r (fetch)\n\
                   cr\thttps://x.example/a\rb (fetch)\n";
        assert_eq!(parse_remotes(out), ["https://ok.example/r"]);
    }

    #[test]
    fn detects_the_remotes_of_a_real_repository() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if !git(&["init", "-q"]) {
            return; // no git here
        }
        assert!(git(&[
            "remote",
            "add",
            "origin",
            "https://u:p@example.com/r.git"
        ]));
        let e = detect_environment(dir.path());
        assert_eq!(e.remotes, ["https://example.com/r.git"]);
        let plain = tempfile::tempdir().unwrap();
        assert!(detect_environment(plain.path()).remotes.is_empty());
    }
}
