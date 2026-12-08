//! Built-in tools. To add a tool: implement [`codeforme_core::Tool`] in a new module,
//! then add one line to [`register_builtin`].

mod apply_patch;
mod diff;
mod edit;
mod env;
mod fsutil;
mod git;
mod glob;
mod grep;
mod limits;
mod list_dir;
mod path;
mod read_file;
mod session;
#[cfg(test)]
mod testutil;
mod textfile;
mod walk;
mod write;

pub use apply_patch::ApplyPatch;
pub use diff::Diff;
pub use edit::{Edit, MultiEdit};
pub use env::{FileStamp, NoRecorder, PathGuard, Recorder, ToolEnv};
pub use fsutil::{atomic_write, resolve_for_write};
pub use git::{GitBlame, GitDiff, GitLog, GitStatus};
pub use glob::Glob;
pub use grep::Grep;
pub use list_dir::ListDir;
pub use path::resolve_in_workspace;
pub use read_file::ReadFile;
pub use session::{
    Checkpoints, SessionError, SessionMeta, SessionStore, SessionSummary, UndoAction, UndoFile,
    UndoPlan, UndoReport,
};
pub use write::Write;

use codeforme_core::ToolRegistry;
use std::sync::Arc;

/// Registry with every built-in tool and no checkpointing.
pub fn builtin_registry() -> ToolRegistry {
    registry_with_env(ToolEnv::detached())
}

/// Registry whose tools share `env` (read tracking, locks, checkpoint recorder).
pub fn registry_with_env(env: Arc<ToolEnv>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    register_builtin(&mut registry, &env);
    registry
}

pub fn register_builtin(registry: &mut ToolRegistry, env: &Arc<ToolEnv>) {
    registry
        .register(ReadFile::new(env.clone()))
        .register(ListDir)
        .register(Grep)
        .register(Glob)
        .register(Edit::new(env.clone()))
        .register(MultiEdit::new(env.clone()))
        .register(Write::new(env.clone()))
        .register(ApplyPatch::new(env.clone()))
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
                "diff",
                "edit",
                "git_blame",
                "git_diff",
                "git_log",
                "git_status",
                "glob",
                "grep",
                "list_dir",
                "multi_edit",
                "read_file",
                "write"
            ]
        );
    }
}
