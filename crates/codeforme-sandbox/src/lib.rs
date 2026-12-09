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
//! The helper must start single-threaded (`unshare(CLONE_NEWUSER)` requires it), which is
//! why `main` dispatches to [`helper_main`] before it builds an async runtime.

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
