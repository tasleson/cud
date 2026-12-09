//! Language server tools: `lsp_definition`, `lsp_references`, `lsp_hover` and
//! `lsp_diagnostics`, on the client of `codeforme-lsp`.
//!
//! A language server runs the project's own code (cargo build scripts and proc macros,
//! plugins), so the processes start the way `lint` starts its linters: in the shell
//! sandbox (the namespace backend where it works, else Landlock with a note), without a
//! terminal, with credentials removed from the environment, and in a process group that is
//! killed when the server ends or the session does (in the namespace backend its whole PID
//! namespace is). The permission
//! layer classes the tools with `lint` (see `codeforme-perm`).

mod tools;

use crate::env::ToolEnv;
use crate::process::{Limits, Spec, spawn_namespace_server, spawn_with_stdin};
use crate::sandbox::{Prepared, RESTRICT_FAILED_ERRNO, SandboxConfig, prepare};
use crate::scrub::{runtime_dir_hidden, scrubbed_vars};
use crate::walk::MAX_SCAN_FILE_BYTES;
use codeforme_core::{ToolError, ToolRegistry};
use codeforme_lsp::{
    BoxRead, LaunchRequest, Launcher, Manager, ServerSpec, SyncLimits, Timeouts, Transport,
    merge_specs,
};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub use codeforme_lsp::ServerEntry;
pub use tools::{LspDefinition, LspDiagnostics, LspHover, LspReferences};

/// Seconds a request to a server may take, unless configured.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Seconds a query waits for a server that is still indexing, unless configured.
pub const DEFAULT_INDEX_WAIT_SECS: u64 = 15;
pub const MAX_TIMEOUT_SECS: u64 = 600;
/// How long a server gets to exit after `shutdown` before it is killed.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// What the configuration says about language servers.
#[derive(Debug, Clone, Default)]
pub struct LspConfig {
    /// `[lsp.<name>]` tables: changes to the built-in servers and new ones.
    pub servers: BTreeMap<String, ServerEntry>,
    /// Timeout of each request (seconds).
    pub timeout_secs: Option<u64>,
    /// How long a query waits for indexing to finish (seconds).
    pub index_wait_secs: Option<u64>,
}

impl LspConfig {
    /// The servers as they will be used, or why the configuration is wrong.
    pub fn specs(&self) -> Result<Vec<ServerSpec>, String> {
        merge_specs(&self.servers)
    }

    fn timeouts(&self) -> Timeouts {
        let secs = |v: Option<u64>, default: u64| {
            Duration::from_secs(v.unwrap_or(default).clamp(1, MAX_TIMEOUT_SECS))
        };
        let request = secs(self.timeout_secs, DEFAULT_TIMEOUT_SECS);
        Timeouts {
            request,
            init: request.max(Duration::from_secs(60)),
            index_wait: secs(self.index_wait_secs, DEFAULT_INDEX_WAIT_SECS),
            diagnostics_wait: request.min(Duration::from_secs(10)),
            ..Timeouts::default()
        }
    }
}

/// Starts servers under the shell sandbox, as `lint` starts linters: in the namespace
/// backend where it works, else under Landlock (with a note), as `sandbox` says.
pub struct SandboxLauncher {
    sandbox: SandboxConfig,
    workspace: PathBuf,
    /// What the user should be told once: the sandbox could not be applied, or only in part.
    notes: Arc<Mutex<Vec<String>>>,
}

impl SandboxLauncher {
    pub fn new(sandbox: SandboxConfig, workspace: PathBuf) -> SandboxLauncher {
        SandboxLauncher {
            sandbox,
            workspace,
            notes: Arc::default(),
        }
    }

    fn with_notes(
        sandbox: SandboxConfig,
        workspace: PathBuf,
        notes: Arc<Mutex<Vec<String>>>,
    ) -> SandboxLauncher {
        SandboxLauncher {
            sandbox,
            workspace,
            notes,
        }
    }

    /// What the user should be told about how servers were started (empty when everything
    /// asked for was applied).
    pub fn notes(&self) -> Vec<String> {
        self.notes.lock().unwrap().clone()
    }
}

/// Remember `new` for every tool result, unless a note of this kind is there already.
fn add_notes(notes: &Mutex<Vec<String>>, new: impl IntoIterator<Item = String>) {
    let mut notes = notes.lock().unwrap();
    for n in new {
        if !notes.contains(&n) {
            notes.push(n);
        }
    }
}

impl Launcher for SandboxLauncher {
    fn launch(&self, req: &LaunchRequest) -> std::io::Result<Transport> {
        let args: Vec<OsString> = req.args.iter().map(OsString::from).collect();
        let env: Vec<(&str, &str)> = req
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let prepared = prepare(&self.sandbox, &self.workspace);
        // a credential the user put in this server's own `env` is theirs to give
        let mut remove = scrubbed_vars(&self.sandbox);
        if let Prepared::Namespace(plan) = &prepared {
            remove.extend(runtime_dir_hidden(&self.sandbox, &plan.hide_paths));
        }
        remove.retain(|k| !req.env.iter().any(|(name, _)| k.to_str() == Some(name)));
        let spec = Spec {
            program: req.program.as_os_str(),
            args: &args,
            cwd: &req.cwd,
            env: &env,
            env_remove: &remove,
            scrub_secrets: false,
            timeout: Duration::ZERO,
            stdout: Limits::default(),
            stderr: Limits::default(),
        };
        match prepared {
            Prepared::Refused(msg) => Err(std::io::Error::other(msg)),
            Prepared::Namespace(plan) => {
                tracing::debug!("starting {:?} in the namespace sandbox", spec.program);
                let server = spawn_namespace_server(&spec, &plan, &self.workspace)?;
                let why_it_ended = server.why_it_ended();
                let notes = self.notes.clone();
                let ready = server.ready(move |new| add_notes(&notes, new));
                let mut child = server.child;
                Ok(Transport {
                    writer: Box::new(child.stdin.take().expect("piped")),
                    reader: Box::new(child.stdout.take().expect("piped")),
                    stderr: child.stderr.take().map(|s| Box::new(s) as BoxRead),
                    child: Some(child),
                    guard: Some(Box::new(server.guard)),
                    ready: Some(ready),
                    why_it_ended: Some(why_it_ended),
                })
            }
            other => self.launch_landlock(&spec, other),
        }
    }
}

impl SandboxLauncher {
    /// Landlock alone, or nothing: the fallback of `auto` (with its note), the `landlock`
    /// mode and `off`.
    fn launch_landlock(&self, spec: &Spec<'_>, prepared: Prepared) -> std::io::Result<Transport> {
        let sandboxed = matches!(prepared, Prepared::Enforced(..));
        let note = match &prepared {
            Prepared::Unavailable(why) => Some(unsandboxed_note(why)),
            Prepared::Enforced(_, Some(fallback)) => Some(format!("[sandbox: {fallback}]")),
            _ => None,
        };
        let (mut child, _) = spawn_with_stdin(spec, prepared, Stdio::piped(), true).map_err(|e| {
            if sandboxed && e.raw_os_error() == Some(RESTRICT_FAILED_ERRNO) {
                std::io::Error::other(format!(
                    "Landlock restriction failed ({e}); set sandbox = \"off\" to run unsandboxed"
                ))
            } else {
                e
            }
        })?;
        add_notes(&self.notes, note);
        Ok(Transport {
            writer: Box::new(child.stdin.take().expect("piped")),
            reader: Box::new(child.stdout.take().expect("piped")),
            stderr: child.stderr.take().map(|s| Box::new(s) as BoxRead),
            child: Some(child),
            guard: None,
            ready: None,
            why_it_ended: None,
        })
    }
}

/// The line every language server tool result carries when Landlock could not be applied.
fn unsandboxed_note(reason: &str) -> String {
    format!("[sandbox: {reason}; the language server runs WITHOUT write restrictions]")
}

struct Service {
    env: Arc<ToolEnv>,
    sandbox: SandboxConfig,
    config: LspConfig,
    /// Replaces the sandboxed launcher (tests serve from memory).
    launcher: Option<Arc<dyn Launcher>>,
    notes: Arc<Mutex<Vec<String>>>,
    /// Created on first use, when the workspace root is known.
    manager: OnceLock<Result<Manager, String>>,
}

/// The language servers of one session, shared by the four tools. Dropping the last handle
/// kills the servers; [`Lsp::shutdown`] ends them politely first.
#[derive(Clone)]
pub struct Lsp(Arc<Service>);

impl Lsp {
    pub fn new(env: Arc<ToolEnv>, sandbox: SandboxConfig, config: LspConfig) -> Lsp {
        Lsp(Arc::new(Service {
            env,
            sandbox,
            config,
            launcher: None,
            notes: Arc::default(),
            manager: OnceLock::new(),
        }))
    }

    #[cfg(test)]
    fn with_launcher(env: Arc<ToolEnv>, config: LspConfig, launcher: Arc<dyn Launcher>) -> Lsp {
        Lsp(Arc::new(Service {
            env,
            sandbox: SandboxConfig::default(),
            config,
            launcher: Some(launcher),
            notes: Arc::default(),
            manager: OnceLock::new(),
        }))
    }

    /// Register the four tools.
    pub fn register(&self, registry: &mut ToolRegistry) {
        registry
            .register(LspDefinition::new(self.clone()))
            .register(LspReferences::new(self.clone()))
            .register(LspHover::new(self.clone()))
            .register(LspDiagnostics::new(self.clone()));
    }

    /// Ask every running server to shut down, and kill those that do not within
    /// [`SHUTDOWN_GRACE`].
    pub async fn shutdown(&self) {
        if let Some(Ok(manager)) = self.0.manager.get() {
            manager.shutdown(SHUTDOWN_GRACE).await;
        }
    }

    /// The manager, created on first use for the workspace of `workspace_root`.
    fn manager(&self, workspace_root: &Path) -> Result<&Manager, ToolError> {
        let s = &self.0;
        s.manager
            .get_or_init(|| {
                let specs = s
                    .config
                    .specs()
                    .map_err(|e| format!("invalid language server configuration: {e}"))?;
                let workspace = workspace_root
                    .canonicalize()
                    .map_err(|e| format!("workspace root unavailable: {e}"))?;
                let launcher = s.launcher.clone().unwrap_or_else(|| {
                    Arc::new(SandboxLauncher::with_notes(
                        s.sandbox.clone(),
                        workspace.clone(),
                        s.notes.clone(),
                    ))
                });
                Ok(
                    Manager::new(specs, workspace, s.config.timeouts(), launcher).with_sync_limits(
                        SyncLimits {
                            max_file_bytes: MAX_SCAN_FILE_BYTES,
                            ..SyncLimits::default()
                        },
                    ),
                )
            })
            .as_ref()
            .map_err(|e| ToolError::Failed(e.clone()))
    }

    /// Notes that belong in every tool result (the sandbox could not be applied).
    fn notes(&self) -> Vec<String> {
        self.0.notes.lock().unwrap().clone()
    }

    /// The command line of the server that would handle the file at `path` (relative to
    /// the workspace or absolute): the first enabled server for its extension, installed
    /// or not. For the permission prompt, which names what is about to be started.
    pub fn server_command(&self, path: &str) -> Option<String> {
        let ext = Path::new(path).extension()?.to_str()?;
        let specs = self.0.config.specs().ok()?;
        let spec = specs.iter().find(|s| s.enabled && s.handles(ext))?;
        Some(
            std::iter::once(spec.command.as_str())
                .chain(spec.args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" "),
        )
    }

    fn env(&self) -> &ToolEnv {
        &self.0.env
    }
}

#[cfg(test)]
mod tests;
