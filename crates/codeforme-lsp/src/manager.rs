//! One server per language and project root, started on first use and kept for the
//! session; a server that dies is started again once, and one that fails to start is not
//! tried again for a while.

use crate::LspError;
use crate::fork_thread::ForkThread;
use crate::launcher::{LaunchRequest, Launcher, Transport};
use crate::server::{Server, SyncLimits, Timeouts};
use crate::spec::{ServerSpec, find_root};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Starts of a server that are allowed: the first, and one more after it crashed.
const MAX_STARTS: u32 = 2;
/// After a start fails (a program that cannot run, a handshake that never completes) the
/// same error is returned for this long instead of launching and waiting again.
const START_RETRY_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Slot {
    server: Option<Arc<Server>>,
    /// Successful starts so far.
    starts: u32,
    /// When the latest start failed, and how.
    failed: Option<(Instant, LspError)>,
}

/// The name of the thread that starts the servers.
const LAUNCHER_THREAD: &str = "codeforme-lsp-launcher";

type Key = (String, PathBuf);

/// A failed start's error as it is told again while the server is left alone.
fn remembered(error: &LspError, left: Duration) -> LspError {
    let note = format!("not trying again for {}s", left.as_secs().max(1));
    match error {
        LspError::Start { server, reason } => LspError::Start {
            server: server.clone(),
            reason: format!("{reason} ({note})"),
        },
        other => LspError::Protocol(format!("{other} ({note})")),
    }
}

/// The servers it starts die with it: they are forked, with `PR_SET_PDEATHSIG`, by a thread
/// of its own that lives exactly as long as the `Manager` does, and the kernel kills them
/// when that thread ends. A server is only to be used while the `Manager` is alive.
pub struct Manager {
    specs: Vec<Arc<ServerSpec>>,
    workspace: PathBuf,
    timeouts: Timeouts,
    launcher: Arc<dyn Launcher>,
    /// Where every server is forked (see `Manager`): never a runtime worker, which the
    /// runtime may retire while a server it started is still wanted.
    forker: ForkThread,
    start_cooldown: Duration,
    limits: SyncLimits,
    slots: Mutex<HashMap<Key, Arc<tokio::sync::Mutex<Slot>>>>,
}

impl Manager {
    /// `workspace` is the canonical workspace root; no server root lies above it.
    pub fn new(
        specs: Vec<ServerSpec>,
        workspace: PathBuf,
        timeouts: Timeouts,
        launcher: Arc<dyn Launcher>,
    ) -> Manager {
        Manager {
            specs: specs.into_iter().map(Arc::new).collect(),
            workspace,
            timeouts,
            launcher,
            forker: ForkThread::new(LAUNCHER_THREAD),
            start_cooldown: START_RETRY_COOLDOWN,
            limits: SyncLimits::default(),
            slots: Mutex::default(),
        }
    }

    /// How much text a server is given (the default suits most uses).
    pub fn with_sync_limits(mut self, limits: SyncLimits) -> Manager {
        self.limits = limits;
        self
    }

    /// How long a failed start is remembered instead of tried again.
    pub fn with_start_cooldown(mut self, cooldown: Duration) -> Manager {
        self.start_cooldown = cooldown;
        self
    }

    pub fn timeouts(&self) -> &Timeouts {
        &self.timeouts
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// The server that would handle `path`: the first enabled one for its extension whose
    /// program is installed. Fails with what to do when there is none.
    pub fn spec_for(&self, path: &Path) -> Result<Arc<ServerSpec>, LspError> {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let matching: Vec<&Arc<ServerSpec>> =
            self.specs.iter().filter(|s| s.handles(ext)).collect();
        let what = if ext.is_empty() {
            format!(
                "`{}`",
                path.file_name().unwrap_or_default().to_string_lossy()
            )
        } else {
            format!("`.{ext}` files")
        };
        if matching.is_empty() {
            return Err(LspError::NoServer { what });
        }
        let enabled: Vec<&Arc<ServerSpec>> =
            matching.iter().copied().filter(|s| s.enabled).collect();
        let Some(first) = enabled.first() else {
            return Err(LspError::Disabled(matching[0].name.clone()));
        };
        if let Some(found) = enabled
            .iter()
            .find(|s| self.launcher.locate(&s.command, &self.workspace).is_some())
        {
            return Ok((*found).clone());
        }
        let program = &first.command;
        let mut install = first.install.clone();
        let others: Vec<String> = enabled[1..]
            .iter()
            .map(|s| format!("`{}`", s.command))
            .collect();
        if !others.is_empty() && !install.contains("is tried") {
            install.push_str(&format!("; also not found: {}", others.join(", ")));
        }
        Err(LspError::Missing {
            server: first.name.clone(),
            program: program.clone(),
            install,
            path_note: if program.contains('/') {
                ""
            } else {
                " on PATH"
            },
        })
    }

    /// The server for `path`, started if it is not running.
    pub async fn server_for(
        &self,
        path: &Path,
        cancel: &CancellationToken,
    ) -> Result<Arc<Server>, LspError> {
        let spec = self.spec_for(path)?;
        let root = find_root(&spec, path, &self.workspace);
        let slot = self
            .slots
            .lock()
            .unwrap()
            .entry((spec.name.clone(), root.clone()))
            .or_default()
            .clone();
        let mut slot = slot.lock().await;
        if let Some(s) = slot.server.as_ref().filter(|s| s.is_alive()) {
            return Ok(s.clone());
        }
        if let Some(dead) = slot.server.take() {
            // it may have closed its pipes and kept running
            dead.kill();
            if slot.starts >= MAX_STARTS {
                return Err(LspError::CrashedAgain {
                    server: spec.name.clone(),
                });
            }
            tracing::warn!(target: "codeforme_lsp", server = %spec.name, "exited unexpectedly, starting it again");
        }
        if let Some((at, error)) = &slot.failed {
            let left = self.start_cooldown.saturating_sub(at.elapsed());
            if !left.is_zero() {
                return Err(remembered(error, left));
            }
        }
        match self.start(&spec, &root, cancel).await {
            Ok(server) => {
                slot.starts += 1;
                slot.failed = None;
                slot.server = Some(server.clone());
                Ok(server)
            }
            Err(LspError::Cancelled) => Err(LspError::Cancelled),
            Err(e) => {
                slot.failed = Some((Instant::now(), e.clone()));
                Err(e)
            }
        }
    }

    /// Fork the server on the launcher thread and wait, on the runtime, until it is ready to
    /// run. Nothing here blocks a runtime thread, so launches do not wait for one another
    /// and a current-thread runtime keeps running.
    async fn launch(
        &self,
        request: LaunchRequest,
        cancel: &CancellationToken,
    ) -> std::io::Result<Transport> {
        let launcher = self.launcher.clone();
        let mut transport = self.forker.run(move || launcher.launch(&request)).await??;
        transport.wait_ready(cancel).await?;
        Ok(transport)
    }

    async fn start(
        &self,
        spec: &Arc<ServerSpec>,
        root: &Path,
        cancel: &CancellationToken,
    ) -> Result<Arc<Server>, LspError> {
        let env: Vec<(String, String)> = spec
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let program = self
            .launcher
            .locate(&spec.command, root)
            .unwrap_or_else(|| PathBuf::from(&spec.command));
        let request = LaunchRequest {
            server: spec.name.clone(),
            program,
            args: spec.args.clone(),
            cwd: root.to_path_buf(),
            env,
        };
        let launched = self.launch(request, cancel).await;
        if cancel.is_cancelled() && launched.is_err() {
            return Err(LspError::Cancelled);
        }
        let transport = launched.map_err(|e| LspError::Start {
            server: spec.name.clone(),
            reason: e.to_string(),
        })?;
        Server::start(spec, root, transport, &self.timeouts, self.limits, cancel).await
    }

    /// Run `op` on the server for `path`. If the server dies while it runs, start it
    /// again (once per session) and run `op` once more.
    pub async fn with_server<T, F, Fut>(
        &self,
        path: &Path,
        cancel: &CancellationToken,
        op: F,
    ) -> Result<T, LspError>
    where
        F: Fn(Arc<Server>) -> Fut,
        Fut: Future<Output = Result<T, LspError>>,
    {
        let server = self.server_for(path, cancel).await?;
        match op(server).await {
            Err(e) if e.is_crash() => {
                let server = self.server_for(path, cancel).await?;
                op(server).await
            }
            other => other,
        }
    }

    fn running(&self) -> Vec<Arc<Server>> {
        let slots: Vec<_> = self.slots.lock().unwrap().values().cloned().collect();
        // a slot that is busy starting has no server to show yet
        slots
            .iter()
            .filter_map(|s| s.try_lock().ok().and_then(|s| s.server.clone()))
            .collect()
    }

    /// The files open in any running server, sorted.
    pub fn open_files(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = self.running().iter().flat_map(|s| s.open_files()).collect();
        v.sort();
        v.dedup();
        v
    }

    /// The names of the servers that are running.
    pub fn running_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .running()
            .iter()
            .map(|s| s.name().to_string())
            .collect();
        v.sort();
        v
    }

    /// Shut every server down at once, killing those that need longer than `grace`.
    pub async fn shutdown(&self, grace: Duration) {
        let servers = self.running();
        self.slots.lock().unwrap().clear();
        let mut set = tokio::task::JoinSet::new();
        for s in servers {
            set.spawn(async move { s.shutdown(grace).await });
        }
        while set.join_next().await.is_some() {}
    }
}
