//! Which language server handles which files, the built-in defaults, how the user's
//! `[lsp.<name>]` tables change them, and where a server's workspace root is.

use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The `Cargo.toml` that makes a root a cargo workspace.
const CARGO_MANIFEST: &str = "Cargo.toml";

/// One language server, as the user may write it under `[lsp.<name>]`. Every field is
/// optional for a built-in server; a new one needs `command` and `extensions`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ServerEntry {
    /// Program to run, a name on `PATH` or a path.
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    /// File extensions the server handles, without the dot.
    pub extensions: Option<Vec<String>>,
    /// The `languageId` sent for every one of the extensions (default: the built-in
    /// per-extension ids, else the extension itself).
    pub language_id: Option<String>,
    /// File names that mark the root of a project, nearest first wins. Default: the
    /// built-in markers; with none the workspace root.
    pub root_markers: Option<Vec<String>>,
    /// `false` switches the server off.
    pub enabled: Option<bool>,
    /// Sent as `initializationOptions`.
    pub initialization_options: Option<Value>,
    /// Answers `workspace/configuration` requests and is sent as `didChangeConfiguration`.
    pub settings: Option<Value>,
    /// Extra environment variables for the server.
    pub env: Option<BTreeMap<String, String>>,
}

/// A server as the manager uses it.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerSpec {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub extensions: Vec<String>,
    pub language_id: Option<String>,
    pub root_markers: Vec<String>,
    pub enabled: bool,
    /// How to get the program, for the "not installed" message.
    pub install: String,
    pub initialization_options: Option<Value>,
    pub settings: Option<Value>,
    pub env: BTreeMap<String, String>,
}

impl ServerSpec {
    fn builtin(
        name: &str,
        command: &str,
        args: &[&str],
        extensions: &[&str],
        root_markers: &[&str],
        install: &str,
    ) -> ServerSpec {
        ServerSpec {
            name: name.into(),
            command: command.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            extensions: extensions.iter().map(|a| a.to_string()).collect(),
            language_id: None,
            root_markers: root_markers.iter().map(|a| a.to_string()).collect(),
            enabled: true,
            install: install.into(),
            initialization_options: None,
            settings: None,
            env: BTreeMap::new(),
        }
    }

    /// The `languageId` for a file with this extension.
    pub fn language_id(&self, ext: &str) -> String {
        if let Some(id) = &self.language_id {
            return id.clone();
        }
        match ext {
            "rs" => "rust",
            "py" | "pyi" => "python",
            "ts" | "mts" | "cts" => "typescript",
            "tsx" => "typescriptreact",
            "js" | "mjs" | "cjs" => "javascript",
            "jsx" => "javascriptreact",
            "go" => "go",
            "c" | "h" => "c",
            "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
            other => other,
        }
        .to_string()
    }

    pub fn handles(&self, ext: &str) -> bool {
        self.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext))
    }
}

/// The servers that work without configuration, in the order they are preferred.
pub fn builtin_specs() -> Vec<ServerSpec> {
    let ts = ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"];
    vec![
        ServerSpec::builtin(
            "rust-analyzer",
            "rust-analyzer",
            &[],
            &["rs"],
            &[CARGO_MANIFEST, "rust-project.json"],
            "`rustup component add rust-analyzer`",
        ),
        ServerSpec::builtin(
            "pyright",
            "pyright-langserver",
            &["--stdio"],
            &["py", "pyi"],
            PYTHON_MARKERS,
            "`npm install -g pyright` or `pip install pyright`; python-lsp-server (`pylsp`) is tried when it is missing",
        ),
        ServerSpec::builtin(
            "pylsp",
            "pylsp",
            &[],
            &["py", "pyi"],
            PYTHON_MARKERS,
            "`pip install python-lsp-server`",
        ),
        ServerSpec::builtin(
            "typescript-language-server",
            "typescript-language-server",
            &["--stdio"],
            &ts,
            &["tsconfig.json", "jsconfig.json", "package.json"],
            "`npm install -g typescript-language-server typescript`",
        ),
        ServerSpec::builtin(
            "gopls",
            "gopls",
            &[],
            &["go"],
            &["go.work", "go.mod"],
            "`go install golang.org/x/tools/gopls@latest`",
        ),
        ServerSpec::builtin(
            "clangd",
            "clangd",
            &[],
            &["c", "h", "cc", "cpp", "cxx", "hpp", "hh", "hxx"],
            &["compile_commands.json", "compile_flags.txt", ".clangd"],
            "the `clangd` package of your distribution or LLVM",
        ),
    ]
}

const PYTHON_MARKERS: &[&str] = &[
    "pyrightconfig.json",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "requirements.txt",
];

/// The built-in servers with the user's tables applied. A table named like a built-in
/// changes only the fields it sets; any other name defines a new server, tried before the
/// built-in ones for its extensions.
pub fn merge_specs(user: &BTreeMap<String, ServerEntry>) -> Result<Vec<ServerSpec>, String> {
    let mut specs = builtin_specs();
    let mut added = Vec::new();
    for (name, e) in user {
        match specs.iter_mut().find(|s| s.name == *name) {
            Some(s) => apply(s, e),
            None => {
                let (Some(command), Some(extensions)) = (&e.command, &e.extensions) else {
                    return Err(format!(
                        "[lsp.{name}] is not a built-in server ({}), so it needs `command` and `extensions`",
                        builtin_specs()
                            .iter()
                            .map(|s| s.name.clone())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                };
                let mut s = ServerSpec::builtin(name, command, &[], &[], &[], "");
                s.extensions = extensions.clone();
                s.install = format!("see the documentation of `{command}`");
                apply(&mut s, e);
                added.push(s);
            }
        }
    }
    for s in specs.iter().chain(&added) {
        if s.extensions.is_empty() || s.command.trim().is_empty() {
            return Err(format!(
                "[lsp.{}] needs a `command` and at least one extension",
                s.name
            ));
        }
    }
    added.extend(specs);
    Ok(added)
}

fn apply(s: &mut ServerSpec, e: &ServerEntry) {
    if let Some(c) = &e.command {
        s.command.clone_from(c);
    }
    if let Some(a) = &e.args {
        s.args.clone_from(a);
    }
    if let Some(x) = &e.extensions {
        s.extensions = x
            .iter()
            .map(|x| x.trim_start_matches('.').to_string())
            .collect();
    }
    if e.language_id.is_some() {
        s.language_id.clone_from(&e.language_id);
    }
    if let Some(m) = &e.root_markers {
        s.root_markers.clone_from(m);
    }
    if let Some(en) = e.enabled {
        s.enabled = en;
    }
    if e.initialization_options.is_some() {
        s.initialization_options
            .clone_from(&e.initialization_options);
    }
    if e.settings.is_some() {
        s.settings.clone_from(&e.settings);
    }
    if let Some(env) = &e.env {
        s.env.clone_from(env);
    }
}

/// Whether the `Cargo.toml` text has a `[workspace]` table (or a `[workspace.*]` one).
fn declares_workspace(manifest: &str) -> bool {
    manifest.lines().any(|l| {
        l.trim()
            .strip_prefix("[workspace")
            .is_some_and(|r| r.starts_with(']') || r.starts_with('.'))
    })
}

/// The root of the project `file` belongs to: the nearest directory, at or below
/// `workspace`, that holds one of the server's root markers; for a cargo project the
/// directory of the enclosing `[workspace]` manifest if there is one. Without a marker, the
/// workspace root. Never a directory above `workspace`.
pub fn find_root(spec: &ServerSpec, file: &Path, workspace: &Path) -> PathBuf {
    let dirs: Vec<&Path> = file
        .parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .take_while(|d| d.starts_with(workspace))
        .collect();
    let has = |d: &Path| spec.root_markers.iter().any(|m| d.join(m).exists());
    let Some(nearest) = dirs.iter().copied().find(|d| has(d)) else {
        return workspace.to_path_buf();
    };
    if spec.root_markers.iter().any(|m| m == CARGO_MANIFEST) {
        // rust-analyzer wants the workspace root, not the member crate's directory
        let workspace_dir = dirs
            .iter()
            .copied()
            .skip_while(|d| *d != nearest)
            .find(|d| {
                std::fs::read_to_string(d.join(CARGO_MANIFEST))
                    .is_ok_and(|m| declares_workspace(&m))
            });
        return workspace_dir.unwrap_or(nearest).to_path_buf();
    }
    nearest.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn spec(name: &str) -> ServerSpec {
        builtin_specs()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap()
    }

    fn touch(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    #[test]
    fn root_is_the_cargo_workspace_not_the_member() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        touch(ws, "Cargo.toml", "[workspace]\nmembers = [\"crates/a\"]\n");
        touch(ws, "crates/a/Cargo.toml", "[package]\nname = \"a\"\n");
        touch(ws, "crates/a/src/lib.rs", "");
        touch(ws, "other/Cargo.toml", "[package]\nname = \"o\"\n");
        touch(ws, "other/src/main.rs", "");
        let ra = spec("rust-analyzer");
        assert_eq!(find_root(&ra, &ws.join("crates/a/src/lib.rs"), ws), ws);
        // a package of its own below the workspace root and not in a nested workspace:
        // the enclosing workspace manifest still wins, as cargo would
        assert_eq!(find_root(&ra, &ws.join("other/src/main.rs"), ws), ws);
        // a standalone project: its own directory
        let d2 = tempfile::tempdir().unwrap();
        touch(d2.path(), "p/Cargo.toml", "[package]\nname = \"p\"\n");
        touch(d2.path(), "p/src/lib.rs", "");
        assert_eq!(
            find_root(&ra, &d2.path().join("p/src/lib.rs"), d2.path()),
            d2.path().join("p")
        );
    }

    #[test]
    fn root_is_the_nearest_marker_and_never_above_the_workspace() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        touch(&ws, "svc/go.mod", "module x");
        touch(&ws, "svc/internal/a.go", "");
        touch(&ws, "loose/b.go", "");
        // a marker above the workspace must not be used
        touch(d.path(), "go.mod", "module outer");
        let gopls = spec("gopls");
        assert_eq!(
            find_root(&gopls, &ws.join("svc/internal/a.go"), &ws),
            ws.join("svc")
        );
        assert_eq!(find_root(&gopls, &ws.join("loose/b.go"), &ws), ws);
    }

    #[test]
    fn config_overrides_a_builtin_field_by_field_and_adds_servers() {
        let user: BTreeMap<String, ServerEntry> = serde_json::from_value(serde_json::json!({
            "rust-analyzer": {"command": "/opt/ra", "args": ["--log"], "root_markers": ["x.toml"]},
            "gopls": {"enabled": false},
            "zls": {"command": "zls", "extensions": [".zig"], "language_id": "zig"}
        }))
        .unwrap();
        let specs = merge_specs(&user).unwrap();
        assert_eq!(specs[0].name, "zls", "user servers come first");
        assert_eq!(specs[0].extensions, ["zig"]);
        assert_eq!(specs[0].language_id("zig"), "zig");
        let ra = specs.iter().find(|s| s.name == "rust-analyzer").unwrap();
        assert_eq!(ra.command, "/opt/ra");
        assert_eq!(ra.args, ["--log"]);
        assert_eq!(ra.extensions, ["rs"], "unset fields keep the default");
        assert_eq!(ra.root_markers, ["x.toml"]);
        assert!(!specs.iter().find(|s| s.name == "gopls").unwrap().enabled);
    }

    #[test]
    fn a_new_server_needs_a_command_and_extensions() {
        for entry in [
            serde_json::json!({"command": "zls"}),
            serde_json::json!({"extensions": ["zig"]}),
            serde_json::json!({"command": " ", "extensions": ["zig"]}),
        ] {
            let user =
                BTreeMap::from([("zls".to_string(), serde_json::from_value(entry).unwrap())]);
            let err = merge_specs(&user).unwrap_err();
            assert!(err.contains("zls") && err.contains("command"), "{err}");
        }
        assert!(serde_json::from_value::<ServerEntry>(serde_json::json!({"cmd": "x"})).is_err());
    }

    #[test]
    fn language_ids() {
        let ts = spec("typescript-language-server");
        for (ext, id) in [
            ("ts", "typescript"),
            ("tsx", "typescriptreact"),
            ("js", "javascript"),
            ("jsx", "javascriptreact"),
        ] {
            assert_eq!(ts.language_id(ext), id);
        }
        assert_eq!(spec("clangd").language_id("hpp"), "cpp");
        assert!(spec("pylsp").handles("PY"));
    }
}
