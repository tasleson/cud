//! Refusals that no configuration or flag can override.
//!
//! The shell denylist is a seatbelt against a model that blunders into something
//! catastrophic, NOT a security boundary: a determined (or merely creative) command can
//! always be written to get around a pattern list. Real isolation needs an OS sandbox.

use crate::request::{Request, ToolClass};
use regex::RegexSet;
use std::sync::LazyLock;

const GIT_DIR: &str = ".git";

/// Patterns matched against the whole command string.
const BASH_DENY: &[(&str, &str)] = &[
    (
        r"\brm\s+(-[a-zA-Z]*\s+|--[a-z-]+\s+)*(/|/\*|~|~/|\$HOME|\$\{HOME\})(\s|$|;|&|\|)",
        "removes the root or home directory",
    ),
    (r"\brm\s+.*--no-preserve-root", "rm --no-preserve-root"),
    (
        r"\bgit\s+push\b.*(\s--force\b|\s-f\b|\s--force-with-lease\b|\s\+\S)",
        "force push",
    ),
    (r"\bmkfs(\.\w+)?\b", "formats a file system"),
    (r"\bdd\b[^|;&]*\bof=/dev/", "dd onto a device"),
    (r">\s*/dev/(sd|nvme|vd|hd)\w*", "writes to a block device"),
    (r":\s*\(\s*\)\s*\{[^}]*:\s*\|\s*:", "fork bomb"),
    (
        r"\bchmod\s+(-\w+\s+)*[0-7]*\s+/(\s|$)",
        "changes permissions of /",
    ),
    (
        r"\bchown\s+(-\w+\s+)*\S+\s+/(\s|$)",
        "changes ownership of /",
    ),
];

static BASH_SET: LazyLock<RegexSet> =
    LazyLock::new(|| RegexSet::new(BASH_DENY.iter().map(|(p, _)| *p)).expect("valid denylist"));

/// `Some(reason)` when `command` matches the destructive-command denylist.
pub fn bash_hard_deny(command: &str) -> Option<&'static str> {
    BASH_SET
        .matches(command)
        .iter()
        .next()
        .map(|i| BASH_DENY[i].1)
}

/// `Some(reason)` for write requests that touch `.git` or leave the workspace.
pub fn write_hard_deny(req: &Request) -> Option<String> {
    if req.class != ToolClass::Write {
        return None;
    }
    for p in &req.paths {
        if p == ".." || p.starts_with("../") {
            return Some(format!("`{p}` is outside the workspace"));
        }
        if p.split('/').any(|c| c == GIT_DIR) {
            return Some(format!(
                "`{p}` is inside .git, which the agent may not modify"
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_denylist_table() {
        let denied = [
            "rm -rf /",
            "rm -rf /*",
            "sudo rm -rf / --no-preserve-root",
            "rm -fr ~",
            "rm -rf $HOME",
            "cd x && rm -rf / ; echo",
            "git push --force",
            "git push origin main -f",
            "git push --force-with-lease origin main",
            "git push origin +main",
            "mkfs.ext4 /dev/sda1",
            "mkfs /dev/sdb",
            "dd if=/dev/zero of=/dev/sda bs=1M",
            "echo x > /dev/sda",
            ":(){ :|:& };:",
            "chmod -R 777 /",
        ];
        let allowed = [
            "rm -rf target",
            "rm -rf ./build",
            "rm file.txt",
            "rm -rf /tmp/foo",
            "git push",
            "git push origin main",
            "git status",
            "cargo build",
            "dd if=a of=b",
            "echo mkfsx",
            "ls /",
            "grep -rf patterns /usr",
        ];
        for c in denied {
            assert!(bash_hard_deny(c).is_some(), "should deny: {c}");
        }
        for c in allowed {
            assert!(
                bash_hard_deny(c).is_none(),
                "should allow: {c} ({:?})",
                bash_hard_deny(c)
            );
        }
    }

    #[test]
    fn write_denies_git_and_outside() {
        use crate::request::describe;
        use serde_json::json;
        let root = std::path::Path::new("/ws");
        for (path, denied) in [
            ("a.rs", false),
            (".gitignore", false),
            (".git/config", true),
            ("sub/.git/hooks/x", true),
            ("../x", true),
            ("/etc/x", true),
            ("/ws/.git/HEAD", true),
            ("/ws/ok.rs", false),
        ] {
            let req = describe("write", &json!({"path": path, "content": ""}), root);
            assert_eq!(write_hard_deny(&req).is_some(), denied, "{path}");
        }
        // read-only tools may name these
        let req = describe("read_file", &json!({"path": ".git/config"}), root);
        assert!(write_hard_deny(&req).is_none());
    }
}
