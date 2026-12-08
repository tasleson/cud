//! Permission engine: decides whether a tool call is allowed, needs the user's approval,
//! or is refused outright.
//!
//! Order of evaluation for each call:
//! 1. Hard denies (writes into `.git`, writes outside the workspace, a short denylist of
//!    destructive shell commands). Nothing overrides these, not even `--yes`.
//! 2. Read-only mode refuses every write tool and the shell.
//! 3. Session grants ("always") and then configured rules; the first match wins.
//! 4. The tool's built-in default: read-only tools are allowed, everything else follows
//!    `permissions.default` (itself `ask` unless configured).
//! 5. `--yes` turns a remaining "ask" into "allow".

mod gate;
mod hard_deny;
mod request;
mod rules;

pub use gate::{Answer, PermissionGate, Prompter, UnavailablePrompter};
pub use hard_deny::{bash_hard_deny, write_hard_deny};
pub use request::{Request, ToolClass, classify, describe};
pub use rules::{Action, Decision, Mode, PermissionsConfig, Policy, PolicyError, Rule};
