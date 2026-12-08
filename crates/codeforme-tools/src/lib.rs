//! Built-in tools. To add a tool: implement [`codeforme_core::Tool`] in a new module,
//! then add one line to [`register_builtin`].

mod env;
mod fsutil;
mod glob;
mod grep;
mod list_dir;
mod path;
mod read_file;
#[cfg(test)]
mod testutil;
mod walk;

pub use env::{FileStamp, NoRecorder, PathGuard, Recorder, ToolEnv};
pub use fsutil::{atomic_write, resolve_for_write};
pub use glob::Glob;
pub use grep::Grep;
pub use list_dir::ListDir;
pub use path::resolve_in_workspace;
pub use read_file::ReadFile;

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
        .register(Glob);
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
        assert_eq!(names, ["glob", "grep", "list_dir", "read_file"]);
    }
}
