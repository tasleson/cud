//! Built-in tools. To add a tool: implement [`codeforme_core::Tool`] in a new module,
//! then add one line to [`register_builtin`].

mod list_dir;
mod path;
mod read_file;

pub use list_dir::ListDir;
pub use path::resolve_in_workspace;
pub use read_file::ReadFile;

use codeforme_core::ToolRegistry;

/// Registry with every built-in tool.
pub fn builtin_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    register_builtin(&mut registry);
    registry
}

pub fn register_builtin(registry: &mut ToolRegistry) {
    registry.register(ReadFile).register(ListDir);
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
        assert_eq!(names, ["list_dir", "read_file"]);
    }
}
