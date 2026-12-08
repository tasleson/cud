//! Errors, worded for the model that reads them in a tool result.

use std::time::Duration;

#[derive(Debug, Clone, thiserror::Error)]
pub enum LspError {
    /// No configured server handles this kind of file.
    #[error(
        "no language server is configured for {what}; add one under [lsp.<name>] in the config file (command, extensions)"
    )]
    NoServer { what: String },
    /// A server handles the file but is switched off.
    #[error("the language server `{0}` is disabled (`enabled = false` in [lsp.{0}])")]
    Disabled(String),
    /// The server's program is not installed.
    #[error(
        "language server `{server}` is not installed: `{program}` was not found{path_note}. Install it ({install}) or point to it with `command` in [lsp.{server}] in the config file; `enabled = false` there silences it"
    )]
    Missing {
        server: String,
        program: String,
        install: String,
        /// ` on PATH` for a bare name, empty for a path.
        path_note: &'static str,
    },
    #[error("cannot start language server `{server}`: {reason}")]
    Start { server: String, reason: String },
    /// The server ended while we were talking to it.
    #[error("language server `{0}` exited unexpectedly")]
    Crashed(String),
    #[error(
        "language server `{server}` crashed again after being restarted; it will not be restarted this session"
    )]
    CrashedAgain { server: String },
    #[error("`{method}` timed out after {}s; the server may still be indexing, retry later", .after.as_secs())]
    Timeout { method: String, after: Duration },
    #[error("cancelled")]
    Cancelled,
    /// The server answered with an error.
    #[error("language server error {code}: {message}")]
    Server { code: i64, message: String },
    #[error("language server `{server}` does not support {what}")]
    Unsupported { server: String, what: String },
    #[error("{0}")]
    Protocol(String),
    #[error("{0}")]
    Io(String),
}

/// JSON-RPC and LSP error codes that mean "ask again", not "failed".
pub const CONTENT_MODIFIED: i64 = -32801;
pub const SERVER_CANCELLED: i64 = -32802;

impl LspError {
    /// The server was busy or the document changed under the request.
    pub fn is_retryable(&self) -> bool {
        matches!(self, LspError::Server { code, .. } if *code == CONTENT_MODIFIED || *code == SERVER_CANCELLED)
    }

    /// The connection is gone, so the server may be started again.
    pub fn is_crash(&self) -> bool {
        matches!(self, LspError::Crashed(_))
    }
}
