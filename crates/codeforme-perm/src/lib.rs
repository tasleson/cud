//! Permission engine: decides whether a tool call is allowed, needs the user's approval,
//! or is refused outright.
//!
//! Order of evaluation for each call:
//! 1. Hard denies (writes into `.git`, writes outside the workspace, a short denylist of
//!    destructive shell commands). Nothing overrides these, not even `--yes`.
//! 2. Read-only mode refuses every write tool and the shell; so does a review turn (see
//!    [`ReviewLock`]). `lint` and the language server tools (`lsp_*`) run project code, so a
//!    review turn refuses them unless that was opted into ([`LintAccess`]).
//! 3. Configured `deny` rules. They come before any allow, so no session grant or
//!    earlier allow rule can unlock what the configuration forbids.
//! 4. Session grants ("always"). They are narrow: a shell program and subcommand (never
//!    for programs that run other programs or with dangerous flags), or the directory of
//!    the approved file.
//! 5. The other configured rules, first match wins.
//! 6. Containment, when `permissions.trust_containment` is on (the default) and no review
//!    turn is running: a call that matched no rule is allowed if the sandbox makes it
//!    low-risk, as described by the [`Containment`] the policy was given. A shell command,
//!    `lint` or a language server qualifies when the namespace backend is in use, the
//!    agent itself is confined, and the shell has no network, no `sandbox_write_paths`
//!    and no writable `.git`; an edit of a file inside the workspace qualifies when the
//!    namespace backend is in use and the agent is confined (edits are checkpointed). Network
//!    tools never qualify. `permissions.default = "deny"` is respected.
//! 7. The tool's built-in default: read-only tools are allowed, everything else follows
//!    `permissions.default` (itself `ask` unless configured).
//! 8. `--yes` turns a remaining "ask" into "allow".
//!
//! Allow rules and grants only ever apply to a *simple* shell command; see the `shell`
//! module for what that means.

pub mod auto;
mod containment;
mod gate;
mod hard_deny;
mod request;
mod rules;
mod shell;

pub use containment::{Containment, FastPath, SandboxBackend};
pub use gate::{
    Answer, FastPathNotice, LspCommandLookup, PermissionGate, Prompter, UnavailablePrompter,
};
pub use hard_deny::{bash_hard_deny, write_hard_deny};
pub use request::{
    LspCommandFor, Request, ToolClass, classify, describe, describe_with, escape_control,
    runs_project_code,
};
pub use rules::{
    Action, AskSource, Decision, Evaluation, LintAccess, Mode, PermissionsConfig, Policy,
    PolicyError, ReviewLock, Rule,
};
