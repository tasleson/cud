//! A small asynchronous Language Server Protocol client: the framing, JSON-RPC with
//! timeouts and cancellation, document sync, and a manager that starts one server per
//! language and project root on first use.
//!
//! It knows nothing of tools or permissions. How a server process is started is the
//! caller's business ([`Launcher`]), which is where the sandbox comes in.

mod client;
mod error;
mod fork_thread;
pub mod framing;
mod launcher;
mod manager;
pub mod position;
mod server;
mod spec;
mod uri;

#[cfg(feature = "testing")]
pub mod fake;

pub use client::{BoxRead, BoxWrite, CallOpts, Client, Published};
pub use error::LspError;
pub use fork_thread::ForkThread;
#[cfg(feature = "testing")]
pub use launcher::ProcessLauncher;
pub use launcher::{ExplainEnd, LaunchRequest, Launcher, ReadyCheck, Transport, locate_program};
pub use manager::Manager;
pub use server::{
    Capabilities, Server, SyncLimits, Synced, Timeouts, kill_all_servers, location_path,
};
pub use spec::{ServerEntry, ServerSpec, builtin_specs, find_root, merge_specs};
pub use uri::{path_to_uri, uri_to_path};

pub use lsp_types::{
    Diagnostic, DiagnosticSeverity, Location, NumberOrString, Position, Range, Uri,
};
