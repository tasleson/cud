//! Refusals that no configuration or flag can override.
//!
//! The shell denylist is a seatbelt against a model that blunders into something
//! catastrophic, NOT a security boundary: a determined (or merely creative) command can
//! always be written to get around a pattern list. Real isolation needs an OS sandbox.

use crate::request::{Request, ToolClass, UNRESOLVABLE_REL};
use crate::shell;
use regex::RegexSet;
use std::sync::LazyLock;

const GIT_DIR: &str = ".git";

/// A root, home directory or `$HOME` as the target of a destructive command (after
/// [`normalize`]: quotes gone, `//` and `/.` folded to `/`).
const DANGEROUS_ROOT: &str = r"(/\*?|~/?\*?|\$HOME/?\*?|\$\{HOME\}/?\*?)";

/// Patterns matched against each command segment, normalized to single-space-joined words.
const BASH_DENY: &[(&str, &str)] = &[
    (
        // flags may come before or after the target (`rm / -rf`)
        r#"\brm\s+(\S+\s+)*DANGEROUS_ROOT([\s)"'`;&|]|$)"#,
        "removes the root or home directory",
    ),
    (r"\brm\s+.*--no-preserve-root", "rm --no-preserve-root"),
    (
        r"\bgit\s+push\b.*(\s--force\b|\s-[a-zA-Z]*f[a-zA-Z]*\b|\s\+\S)",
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
    (
        r"\bfind\s+(\S+\s+)*DANGEROUS_ROOT\s(.*\s)?-delete\b",
        "deletes everything under the root or home directory",
    ),
];

static BASH_SET: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new(
        BASH_DENY
            .iter()
            .map(|(p, _)| p.replace("DANGEROUS_ROOT", DANGEROUS_ROOT)),
    )
    .expect("valid denylist")
});

/// Fold the spellings of one path together so patterns see `/` for `//`, `/.` and `/./`.
fn normalize_path_word(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    let mut prev_slash = false;
    for c in word.chars() {
        if c == '/' && prev_slash {
            continue;
        }
        prev_slash = c == '/';
        out.push(c);
    }
    loop {
        if out.len() > 1 && out.ends_with("/.") {
            out.truncate(out.len() - 1);
        } else if out.contains("/./") {
            out = out.replace("/./", "/");
        } else {
            return out;
        }
    }
}

/// Words with quotes already removed by the lexer; `--` dropped, paths normalized.
fn normalize(words: &[String]) -> String {
    words
        .iter()
        .filter(|w| *w != "--")
        .map(|w| normalize_path_word(w))
        .collect::<Vec<_>>()
        .join(" ")
}

fn matching_reason(text: &str) -> Option<&'static str> {
    BASH_SET.matches(text).iter().next().map(|i| BASH_DENY[i].1)
}

/// `Some(reason)` when `command` (or any command in it, including the script of
/// `bash -c`/`eval`) matches the destructive-command denylist.
pub fn bash_hard_deny(command: &str) -> Option<&'static str> {
    let by_segment = shell::parse(command).ok().and_then(|parsed| {
        parsed
            .segments
            .iter()
            .find_map(|words| matching_reason(&normalize(words)))
    });
    // The raw string still catches what the lexer splits apart (a fork bomb) or hides
    // (substitution inside double quotes), and anything it could not parse.
    by_segment.or_else(|| matching_reason(command))
}

/// `Some(reason)` for write requests that touch `.git` or leave the workspace. Both the
/// lexical and the symlink-resolved form of each path are checked.
pub fn write_hard_deny(req: &Request) -> Option<String> {
    if req.class != ToolClass::Write {
        return None;
    }
    for p in req.paths.iter().chain(&req.canonical_paths) {
        if p == UNRESOLVABLE_REL {
            return Some(
                "symbolic links in the path could not be resolved (a loop or too long a chain)"
                    .into(),
            );
        }
        if p == ".." || p.starts_with("../") {
            return Some(format!("`{p}` is outside the workspace"));
        }
        if p.split('/').any(|c| c.eq_ignore_ascii_case(GIT_DIR)) {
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
            // spellings of the same targets
            "rm -rf -- /",
            "rm -rf ~/*",
            "rm -rf $HOME/*",
            "rm -rf \"$HOME\"",
            "rm -rf '/'",
            "rm -rf //",
            "rm -rf /.",
            "rm -rf /./",
            "rm -r -f '~'/ ; true",
            "rm / -rf",
            "git push -fu",
            "git push -uf origin x",
            "git push --force-with-lease",
            "git push --force-if-includes",
            "find / -delete",
            "find ~ -name x -delete",
            "find $HOME -delete",
            // inside other commands, wrappers and nested shells
            "echo hi; rm -rf \"$HOME\"",
            "ls && git push -f",
            "sudo rm -rf /",
            "FOO=1 rm -rf /",
            "bash -c 'rm -rf /'",
            "sh -c \"cd x; git push --force\"",
            "bash -lc 'echo ok; mkfs.ext4 /dev/sda1'",
            "eval rm -rf /",
            "eval 'git push -f'",
            "bash -c \"bash -c 'rm -rf /'\"",
            "echo \"$(rm -rf /)\"",
            "echo `rm -rf /`",
            "(rm -rf /)",
            "rm -rf 'unterminated /",
            // wrappers with options, program paths, xargs and find -exec
            "env -i rm -rf /",
            "nice -n 5 git push -f",
            "sudo -u root rm -rf /",
            "timeout 5 rm -rf ~",
            "setsid stdbuf -oL rm -rf /",
            "/bin/rm -rf /",
            "./git push --force",
            "busybox rm -rf /",
            "xargs rm -rf /",
            "find . -exec rm -rf / \\;",
            // ANSI-C and locale quoting
            "bash -c $'rm -rf /'",
            "echo $'\\''; rm -rf /; echo $'x'",
            "bash -c $\"git push -f\"",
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
            "rm -rf /tmp//foo",
            "rm -rf ./",
            "rm -rf ~/.cache/x",
            "rm -rf $HOME/.cache/x",
            "git push -u origin feature-f",
            "git push --follow-tags",
            "find . -name '*.o' -delete",
            "find /var/log -name x",
            "bash -c 'ls /'",
            "echo hi; git push origin main",
            "env -i ls /",
            "xargs rm -rf target",
            "sudo -u root ls /",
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
            (".GIT/config", true),
            ("sub/.Git/hooks/x", true),
            (".gIt", true),
            (".github/x", false),
        ] {
            let req = describe("write", &json!({"path": path, "content": ""}), root);
            assert_eq!(write_hard_deny(&req).is_some(), denied, "{path}");
        }
        // read-only tools may name these
        let req = describe("read_file", &json!({"path": ".git/config"}), root);
        assert!(write_hard_deny(&req).is_none());
    }
}
