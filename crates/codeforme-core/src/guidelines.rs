//! Code quality guidelines, the single source of truth for the system prompt and for the
//! review step. [`SYSTEM_GUIDELINES`] is sent with every request, so it stays short;
//! [`REVIEW_CHECKLIST`] is the longer form a reviewer works through item by item.

/// The system prompt section is sent with every request; keep it under this many bytes.
#[cfg(test)]
const MAX_SYSTEM_GUIDELINES_BYTES: usize = 1500;

/// Short form for the system prompt. Byte-stable, so provider-side prompt caching keeps
/// hitting.
pub const SYSTEM_GUIDELINES: &str = "Code quality, for every change:
- DRY: reuse existing helpers. After adding or moving much code, run find_duplicates on the changed \
directory and merge repeats.
- KISS: the simplest design that works, no needless abstraction. Run code_metrics on changed functions \
and simplify what it flags.
- YAGNI: build only what was asked, with no speculative options or hooks.
- Rust API guidelines (Rust code): conventional names, common traits, Result with informative errors, \
no unwrap in library code, no unsafe unless required.
- Secure coding (OWASP): validate input at trust boundaries; never build shell commands, SQL or paths \
from untrusted text; keep secrets out of source and logs; confine file access to the intended directory; \
never deserialize untrusted data into arbitrary types; use vetted crypto only.
- Before finishing: run lint on the changed files and fix its errors. In a git repository, if config, \
credentials or auth code changed, run scan_secrets with diff=true. If Cargo.lock changed, run \
audit_dependencies. Fix what they report.";

/// Longer form for a review of a diff. Every item is a question a reviewer can answer
/// yes or no for the changed code.
pub const REVIEW_CHECKLIST: &str = "Review the change against this checklist. \
Report each real violation with file:line, why it matters and a concrete fix. \
Do not report style nits a formatter would fix, and do not invent findings.

Correctness
- Does the code do what the change is meant to do, including empty, huge and malformed inputs?
- Are errors handled and reported with a message the user can act on, with no unwrap/expect on fallible input? Find them with find_risky_code.
- Are there race conditions, resource leaks, or off-by-one errors in the new code?
- Do the project's linters pass on the changed files? Check with lint.

DRY
- Is logic copied from elsewhere in the repository instead of reused? Check with find_duplicates.
- Do tests repeat the same setup that a table of cases would express once?

KISS
- Is there a simpler design with the same behaviour? Flag needless indirection, generics or layers.
- Are functions short enough to read at once, and is nesting shallow? Check with code_metrics.

YAGNI
- Does the change add options, parameters, traits or code paths nobody asked for?
- Is there dead code, a commented-out block or an unused dependency?
- Does the change leave TODO, FIXME or HACK markers behind, or are old ones now done? Check with find_todos.
- Are names, comments and strings spelled correctly? Check with spell_check.

Rust API guidelines (Rust code)
- Names follow convention (as_/to_/into_, getters without get_, iter/iter_mut/into_iter).
- Public types implement the expected common traits (Debug, Clone, PartialEq, Default, Display and Error for errors).
- Arguments are generic or borrowed where that avoids needless allocation; return types are concrete.
- Public items are documented, and fallible functions return Result with a meaningful error type.
- unsafe is justified by a comment stating the invariant, and is as small as possible. List it with find_risky_code.

Secure coding (OWASP)
- Input validation: is all external input (arguments, files, network, environment) validated for type, length and range?
- Injection: is any command line, SQL, path, format string or markup built from untrusted text without escaping or a safe API?
- Path traversal: can a path from outside escape the intended directory through `..`, absolute paths or symlinks?
- Secrets: are keys, tokens or passwords hard-coded, logged, echoed in errors or committed? Check with scan_secrets.
- Deserialization: is untrusted data parsed into types with side effects, or without size and depth limits?
- Cryptography and randomness: are vetted libraries used, with no home-made crypto and no weak hashes for passwords or predictable randomness for tokens?
- Authentication and authorization: is every privileged operation checked, and does it fail closed?
- Dependencies: are new dependencies necessary, maintained and free of known advisories? Check with audit_dependencies.
- Error and log output: does it leak internals, personal data or credentials?";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guidelines_name_the_required_topics() {
        for topic in ["DRY", "KISS", "YAGNI", "Rust API", "OWASP", "secrets"] {
            assert!(SYSTEM_GUIDELINES.contains(topic), "system: {topic}");
        }
        for topic in [
            "DRY",
            "KISS",
            "YAGNI",
            "Rust API",
            "Injection",
            "Path traversal",
            "Secrets",
            "Deserialization",
            "Input validation",
            "find_risky_code",
            "find_todos",
            "spell_check",
        ] {
            assert!(REVIEW_CHECKLIST.contains(topic), "checklist: {topic}");
        }
    }

    #[test]
    fn system_guidelines_stay_short() {
        assert!(
            SYSTEM_GUIDELINES.len() < MAX_SYSTEM_GUIDELINES_BYTES,
            "{}",
            SYSTEM_GUIDELINES.len()
        );
    }
}
