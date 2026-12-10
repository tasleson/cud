//! An unprivileged Linux namespace sandbox for codeforme's shell, in the manner of
//! bubblewrap but in Rust and without any privileged helper.
//!
//! The chain is: codeforme starts a copy of its own binary as the *helper* (first argument
//! [`HELPER_ARG`]), the helper creates the user, mount and PID (and optionally network)
//! namespaces and starts *init*, the first process of the new PID namespace, and init sets
//! up the mounts, drops every capability and runs the command. When init exits the kernel
//! kills everything else in the namespace, so no descendant outlives the command, however
//! it detached itself.
//!
//! The same chain can run the agent itself instead of a command (see [`agent`]): the terminal
//! stays the caller's, there is no process group of its own and no Landlock file rules, so
//! that the agent can start sandboxes of its own inside.
//!
//! The helper must start single-threaded (`unshare(CLONE_NEWUSER)` requires it), which is
//! why `main` dispatches to [`helper_main`] before it builds an async runtime.

pub mod agent;
pub mod confine;
mod helper;
mod init;
pub mod launch;
mod mounts;
pub mod pidfd;
pub mod spec;
pub mod status;
mod sys;

pub use helper::{EXIT_SETUP, SpecSource, helper_main, helper_source};
pub use spec::Spec;

/// The hidden first argument that makes the binary act as the helper, with the request on
/// its standard input (which the helper then replaces by `/dev/null`): the shell, whose
/// standard input is empty anyway.
pub const HELPER_ARG: &str = "__sandbox";
/// The same, with the request on the descriptor [`SPEC_FD`] and the standard input left to
/// the command: a language server talks to its client over standard input and output.
pub const HELPER_FD_ARG: &str = "__sandbox-spec-fd";
/// The descriptor that carries the request when the helper is started with
/// [`HELPER_FD_ARG`]: a memory file, read from its start.
pub const SPEC_FD: std::os::fd::RawFd = 4;
/// The descriptor on which the helper and init report to their caller (see [`status`]).
pub const STATUS_FD: std::os::fd::RawFd = 3;
/// Set to [`CONFINED_VALUE`] in the environment of an agent that init started: the process
/// is already inside the sandbox and must not start another around itself. Not an
/// inherited secret: codeforme removes every `CODEFORME_*` variable from the environment of
/// the commands it runs, so a nested codeforme confines itself again.
pub const CONFINED_ENV: &str = "CODEFORME_CONFINED";
/// What [`CONFINED_ENV`] says for the namespace backend.
pub const CONFINED_VALUE: &str = "namespace";
/// The environment variable that carries the per-launch token of an agent (see
/// [`agent::verify_token`]).
pub const AGENT_TOKEN_ENV: &str = "CODEFORME_CONFINED_TOKEN";
/// Where init leaves the same token for the agent to compare, in the sandbox's private
/// `/tmp`, which does not outlive the sandbox and which no process outside it sees.
pub const AGENT_TOKEN_FILE: &str = "/tmp/.codeforme-agent";
