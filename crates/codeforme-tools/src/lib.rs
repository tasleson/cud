//! Built-in tools. To add a tool: implement [`codeforme_core::Tool`] in a new module,
//! then add one line to [`register_builtin`].

mod apply_patch;
mod audit_dependencies;
mod bash;
mod code_metrics;
mod conversation;
mod diff;
mod edit;
mod env;
mod find_duplicates;
mod find_risky_code;
mod find_symbol;
mod find_todos;
mod fsutil;
mod git;
mod gitwatch;
mod glob;
mod grep;
mod limits;
mod lint;
mod list_dir;
mod lock;
mod lsp;
mod outline;
mod path;
mod process;
mod read_file;
mod sandbox;
mod scan;
mod scan_secrets;
mod scrub;
mod secrets;
mod session;
mod spell_check;
mod syntax;
#[cfg(test)]
mod testutil;
mod textfile;
mod walk;
mod web;
mod write;

pub use apply_patch::ApplyPatch;
pub use audit_dependencies::AuditDependencies;
pub use bash::Bash;
pub use code_metrics::CodeMetrics;
pub use codeforme_lsp::kill_all_servers as kill_language_servers;
pub use codeforme_web::{BackendConfig, CacheConfig, KeySource, WebConfig};
pub use conversation::{
    CONVERSATION_FILE, ConversationStats, ConversationWriter, LoadedConversation, UndoNote,
    user_turn,
};
pub use diff::Diff;
pub use edit::{Edit, MultiEdit};
pub use env::{FileStamp, NoRecorder, NoticeSink, PathGuard, Recorder, SavedFile, ToolEnv};
pub use find_duplicates::FindDuplicates;
pub use find_risky_code::FindRiskyCode;
pub use find_symbol::FindSymbol;
pub use find_todos::FindTodos;
pub use fsutil::{atomic_write, atomic_write_with_mode, resolve_for_read, resolve_for_write};
pub use git::{
    ChangeScope, ChangedFile, Changes, GitBlame, GitDiff, GitLog, GitStatus, changed_files,
};
pub use glob::Glob;
pub use grep::Grep;
pub use lint::Lint;
pub use list_dir::ListDir;
pub use lock::{LOCK_FILE, SessionLock};
pub use lsp::{
    DEFAULT_INDEX_WAIT_SECS as LSP_DEFAULT_INDEX_WAIT_SECS,
    DEFAULT_TIMEOUT_SECS as LSP_DEFAULT_TIMEOUT_SECS, Lsp, LspConfig,
    SandboxLauncher as LspSandboxLauncher, ServerEntry as LspServerEntry,
};
pub use outline::Outline;
pub use path::resolve_in_workspace;
pub use read_file::ReadFile;
pub use sandbox::{
    BackendKind, BackendReport, SandboxConfig, SandboxMode, SandboxTuning, backend_report,
    namespaces_supported, resolve_hide_and_expose, supported as landlock_supported,
};
pub use scan_secrets::ScanSecrets;
pub use secrets::redact_secrets;
pub use session::{
    Checkpoints, SessionError, SessionMeta, SessionStore, SessionSummary, UndoAction, UndoFile,
    UndoPlan, UndoReport,
};
pub use spell_check::SpellCheck;
pub use web::{Web, WebFetch, WebSearch, WebSettings};
pub use write::Write;

use codeforme_core::ToolRegistry;
use std::sync::Arc;

/// Registry with every built-in tool, no checkpointing and the default sandbox.
pub fn builtin_registry() -> ToolRegistry {
    registry_with_env(ToolEnv::detached(), SandboxConfig::default())
}

/// Registry whose tools share `env` (read tracking, locks, checkpoint recorder), with the
/// default language servers.
pub fn registry_with_env(env: Arc<ToolEnv>, sandbox: SandboxConfig) -> ToolRegistry {
    let lsp = Lsp::new(env.clone(), sandbox.clone(), LspConfig::default());
    registry_with_lsp(env, sandbox, &lsp, &Web::default())
}

/// [`registry_with_env`] with the language server tools on `lsp`, which the caller keeps
/// to shut the servers down when the session ends, and the web tools on `web`.
pub fn registry_with_lsp(
    env: Arc<ToolEnv>,
    sandbox: SandboxConfig,
    lsp: &Lsp,
    web: &Web,
) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    register_builtin(&mut registry, &env, sandbox, lsp, web);
    registry
}

pub fn register_builtin(
    registry: &mut ToolRegistry,
    env: &Arc<ToolEnv>,
    sandbox: SandboxConfig,
    lsp: &Lsp,
    web: &Web,
) {
    lsp.register(registry);
    web.register(registry);
    registry
        .register(ReadFile::new(env.clone()))
        .register(ListDir)
        .register(Grep)
        .register(Glob)
        .register(FindDuplicates)
        .register(ScanSecrets)
        .register(SpellCheck)
        .register(CodeMetrics)
        .register(Outline)
        .register(FindSymbol)
        .register(FindRiskyCode)
        .register(FindTodos)
        .register(AuditDependencies::default())
        .register(Lint::new(sandbox.clone()))
        .register(Edit::new(env.clone()))
        .register(MultiEdit::new(env.clone()))
        .register(Write::new(env.clone()))
        .register(ApplyPatch::new(env.clone()))
        .register(Bash::new(env.clone(), sandbox))
        .register(Diff)
        .register(GitStatus)
        .register(GitDiff)
        .register(GitLog)
        .register(GitBlame);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_is_sorted_and_complete() {
        let names: Vec<_> = builtin_registry()
            .specs()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(
            names,
            [
                "apply_patch",
                "audit_dependencies",
                "bash",
                "code_metrics",
                "diff",
                "edit",
                "find_duplicates",
                "find_risky_code",
                "find_symbol",
                "find_todos",
                "git_blame",
                "git_diff",
                "git_log",
                "git_status",
                "glob",
                "grep",
                "lint",
                "list_dir",
                "lsp_definition",
                "lsp_diagnostics",
                "lsp_hover",
                "lsp_references",
                "multi_edit",
                "outline",
                "read_file",
                "scan_secrets",
                "spell_check",
                "web_fetch",
                "write"
            ]
        );
    }
}
