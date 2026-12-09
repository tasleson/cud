//! One running language server: its process, what it can do, the documents it has open,
//! and the queries the tools make.

use crate::LspError;
use crate::client::{CallOpts, Client};
use crate::launcher::Transport;
use crate::position::{Encoding, strip_bom};
use crate::spec::ServerSpec;
use crate::uri::{path_to_uri, uri_to_path};
use lsp_types::{Diagnostic, Location, Position, Uri};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio_util::sync::CancellationToken;

const LOG_TARGET: &str = "codeforme_lsp";
/// Pause between the tries of a request the server could not answer yet.
const RETRY_PAUSE: Duration = Duration::from_millis(400);
const MAX_TRIES: usize = 4;
/// Quiet time that counts as "done indexing" right after start, and later.
const FIRST_SETTLE: Duration = Duration::from_millis(600);
const LATER_SETTLE: Duration = Duration::from_millis(50);
/// Files older than this many open documents are not re-read on every query.
const MAX_RESYNC_DOCS: usize = 500;
/// Default largest file sent to a server, and most text kept open in one server at a time.
const DEFAULT_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const DEFAULT_MAX_OPEN_BYTES: usize = 16 * 1024 * 1024;

/// How much text a server is given.
#[derive(Debug, Clone, Copy)]
pub struct SyncLimits {
    /// A larger file is refused: it is generated or data, and would stall the server.
    pub max_file_bytes: u64,
    /// When the open documents together exceed this, the least recently used are closed.
    pub max_open_bytes: usize,
}

impl Default for SyncLimits {
    fn default() -> SyncLimits {
        SyncLimits {
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_open_bytes: DEFAULT_MAX_OPEN_BYTES,
        }
    }
}

/// Timeouts of the operations on a server.
#[derive(Debug, Clone)]
pub struct Timeouts {
    /// Each request.
    pub request: Duration,
    /// The `initialize` handshake.
    pub init: Duration,
    /// How long a query waits for a server that reports it is indexing.
    pub index_wait: Duration,
    /// How long diagnostics wait to be published.
    pub diagnostics_wait: Duration,
    /// Quiet time after a publication before it counts as final.
    pub diagnostics_settle: Duration,
}

impl Default for Timeouts {
    fn default() -> Timeouts {
        Timeouts {
            request: Duration::from_secs(30),
            init: Duration::from_secs(60),
            index_wait: Duration::from_secs(15),
            diagnostics_wait: Duration::from_secs(10),
            diagnostics_settle: Duration::from_millis(500),
        }
    }
}

/// What the server said it can do.
#[derive(Debug, Clone, Default)]
pub struct Capabilities {
    pub definition: bool,
    pub references: bool,
    pub hover: bool,
    /// `textDocument/diagnostic` (pull); otherwise diagnostics are pushed.
    pub pull_diagnostics: bool,
    /// Wants `didSave`.
    pub save: bool,
}

fn provided(v: Option<&Value>) -> bool {
    !matches!(v, None | Some(Value::Null | Value::Bool(false)))
}

impl Capabilities {
    fn from_json(c: &Value) -> Capabilities {
        let sync = c.get("textDocumentSync");
        Capabilities {
            definition: provided(c.get("definitionProvider")),
            references: provided(c.get("referencesProvider")),
            hover: provided(c.get("hoverProvider")),
            pull_diagnostics: provided(c.get("diagnosticProvider")),
            save: provided(sync.and_then(|s| s.get("save"))),
        }
    }
}

struct Doc {
    version: i32,
    text: String,
    stamp: Option<(u64, SystemTime)>,
    /// When it was last asked for, by [`Server::clock`], for closing the least recent.
    used: u64,
}

fn stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// A document the server has been given.
pub struct Synced {
    pub uri: Uri,
    pub text: String,
    /// The diagnostics publication number from before this sync; a publication above it
    /// comes from the text just sent.
    pub seq_before: u64,
    /// Whether this sync sent the server something (the file was opened or had changed).
    pub sent: bool,
    /// The version of the document the server has now.
    pub version: i32,
}

/// Process groups of every live server, so that a process that exits through a path that
/// runs no destructors can still take them down.
static LIVE: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());

fn kill_group(pgid: i32) {
    // SAFETY: plain syscall with integer arguments; a stale group id yields ESRCH.
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

/// Kill every language server started by this process. For exits that skip destructors.
/// A server in a PID namespace dies with its process group's leader, the sandbox helper:
/// init and with it the namespace follow (see `codeforme-sandbox`).
pub fn kill_all_servers() {
    let groups: Vec<i32> = std::mem::take(&mut *LIVE.lock().unwrap())
        .into_iter()
        .collect();
    for g in groups {
        kill_group(g);
    }
}

struct Process {
    child: tokio::process::Child,
    pgid: Option<i32>,
    /// See `Transport::guard`.
    guard: Option<Box<dyn Send>>,
}

impl Process {
    fn new(child: tokio::process::Child, guard: Option<Box<dyn Send>>) -> Process {
        let pgid = child.id().and_then(|p| i32::try_from(p).ok());
        if let Some(g) = pgid {
            LIVE.lock().unwrap().insert(g);
        }
        Process { child, pgid, guard }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // First: the guard ends a whole PID namespace through init, which reaches what left
        // the process group too.
        drop(self.guard.take());
        if let Some(g) = self.pgid {
            LIVE.lock().unwrap().remove(&g);
            kill_group(g);
        }
    }
}

pub struct Server {
    pub spec: Arc<ServerSpec>,
    pub root: PathBuf,
    client: Client,
    caps: Capabilities,
    encoding: Encoding,
    timeouts: Timeouts,
    limits: SyncLimits,
    docs: Mutex<HashMap<PathBuf, Doc>>,
    /// Counts the uses of documents.
    clock: AtomicU64,
    /// Serializes syncing, so that two queries cannot both open one file.
    sync_gate: tokio::sync::Mutex<()>,
    process: Mutex<Option<Process>>,
    waited_for_index: AtomicBool,
}

impl Server {
    /// Do the handshake over `transport`. The process is killed if it fails.
    pub async fn start(
        spec: &Arc<ServerSpec>,
        root: &Path,
        transport: Transport,
        timeouts: &Timeouts,
        limits: SyncLimits,
        cancel: &CancellationToken,
    ) -> Result<Arc<Server>, LspError> {
        let name = spec.name.clone();
        let guard = transport.guard;
        let why_it_ended = transport.why_it_ended;
        let process = transport.child.map(|c| Process::new(c, guard));
        if let Some(stderr) = transport.stderr {
            let name = name.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: LOG_TARGET, server = %name, "stderr: {line}");
                }
            });
        }
        let root_uri = path_to_uri(root);
        let client = Client::start(
            &name,
            root_uri.as_str(),
            spec.settings.clone(),
            transport.reader,
            transport.writer,
        );
        let start_err = |reason: String| LspError::Start {
            server: name.clone(),
            reason,
        };
        let opts = CallOpts {
            timeout: timeouts.init,
            cancel,
        };
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "codeforme", "version": env!("CARGO_PKG_VERSION")},
            "rootUri": root_uri.as_str(),
            "workspaceFolders": [{"uri": root_uri.as_str(), "name": "workspace"}],
            "initializationOptions": spec.initialization_options,
            "capabilities": client_capabilities(),
        });
        let result = client
            .request("initialize", params, opts)
            .await
            .map_err(|e| match e {
                LspError::Crashed(_) => {
                    let reason = match why_it_ended.and_then(|why| why()) {
                        Some(why) => format!("it exited during the handshake: {why}"),
                        None => "it exited during the handshake (see the log with -v)".into(),
                    };
                    start_err(reason)
                }
                LspError::Timeout { after, .. } => start_err(format!(
                    "no answer to `initialize` after {}s",
                    after.as_secs()
                )),
                LspError::Server { message, .. } => {
                    start_err(format!("`initialize` failed: {message}"))
                }
                other => other,
            })?;
        let caps_json = result.get("capabilities").cloned().unwrap_or(Value::Null);
        let encoding =
            Encoding::from_name(caps_json.get("positionEncoding").and_then(Value::as_str));
        client.notify("initialized", json!({}))?;
        if let Some(settings) = &spec.settings {
            client.notify(
                "workspace/didChangeConfiguration",
                json!({"settings": settings}),
            )?;
        }
        Ok(Arc::new(Server {
            spec: spec.clone(),
            root: root.to_path_buf(),
            client,
            caps: Capabilities::from_json(&caps_json),
            encoding,
            timeouts: timeouts.clone(),
            limits,
            docs: Mutex::default(),
            clock: AtomicU64::new(0),
            sync_gate: tokio::sync::Mutex::new(()),
            process: Mutex::new(process),
            waited_for_index: AtomicBool::new(false),
        }))
    }

    pub fn name(&self) -> &str {
        &self.spec.name
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn timeouts(&self) -> &Timeouts {
        &self.timeouts
    }

    pub fn is_alive(&self) -> bool {
        !self.client.is_closed()
    }

    /// The files this server has open, sorted.
    pub fn open_files(&self) -> Vec<PathBuf> {
        let mut v: Vec<_> = self.docs.lock().unwrap().keys().cloned().collect();
        v.sort();
        v
    }

    /// The process id, when it runs as a process.
    pub fn pid(&self) -> Option<u32> {
        self.process
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|p| p.child.id())
    }

    /// Kill the process and everything it started, now.
    pub fn kill(&self) {
        drop(self.process.lock().unwrap().take());
    }

    /// Ask the server to shut down, and kill it if it takes longer than `grace`.
    pub async fn shutdown(&self, grace: Duration) {
        if self.is_alive() {
            let cancel = CancellationToken::new();
            let opts = CallOpts {
                timeout: grace,
                cancel: &cancel,
            };
            if self
                .client
                .request("shutdown", Value::Null, opts)
                .await
                .is_ok()
            {
                let _ = self.client.notify("exit", Value::Null);
            }
        }
        let process = self.process.lock().unwrap().take();
        if let Some(mut p) = process
            && tokio::time::timeout(grace, p.child.wait()).await.is_err()
        {
            tracing::debug!(target: LOG_TARGET, server = %self.name(), "did not exit in time, killing it");
        }
        // dropping the process kills what is left of its group
    }

    fn language_id(&self, path: &Path) -> String {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        self.spec.language_id(ext)
    }

    /// Make the server's copy of `path` equal the file on disk, opening it if needed, and
    /// bring the other open files up to date too (edits made by tools are never announced:
    /// every query reads what is on disk). A file over the size limit is refused; when the
    /// open files together are over theirs, the least recently used are closed.
    pub async fn sync(&self, path: &Path) -> Result<Synced, LspError> {
        let _gate = self.sync_gate.lock().await;
        self.resync_others(path);
        // The stamp is taken before the text: a write in between leaves a stamp older than
        // the file, so that the next query reads it again rather than trusting stale text.
        let stamp = stamp(path);
        let max = self.limits.max_file_bytes;
        if let Some((len, _)) = stamp
            && len > max
        {
            // a copy sent earlier would go on answering for text that is no longer there
            self.close(path);
            return Err(LspError::Io(format!(
                "{} is {len} bytes, over the {max} byte limit for files sent to a language server",
                path.display()
            )));
        }
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|e| LspError::Io(format!("cannot read {}: {e}", path.display())))?;
        let Ok(text) = String::from_utf8(bytes) else {
            self.close(path);
            return Err(LspError::Io(format!(
                "{} is not valid UTF-8 text",
                path.display()
            )));
        };
        // a byte order mark is not a character of the first line, for us or for the server
        let text = strip_bom(&text).to_string();
        let uri = path_to_uri(path);
        let seq_before = self.client.diagnostics_seq();
        let (sent, version) = self.push(path, &uri, &text, stamp)?;
        self.evict_over_budget(path);
        Ok(Synced {
            uri,
            text,
            seq_before,
            sent,
            version,
        })
    }

    /// Send `text` for `path` if the server's copy differs. `(true, version)` when
    /// something was sent, with the version the server now has.
    fn push(
        &self,
        path: &Path,
        uri: &Uri,
        text: &str,
        stamp: Option<(u64, SystemTime)>,
    ) -> Result<(bool, i32), LspError> {
        let used = self.clock.fetch_add(1, Ordering::Relaxed);
        let mut docs = self.docs.lock().unwrap();
        match docs.get_mut(path) {
            None => {
                self.client.notify(
                    "textDocument/didOpen",
                    json!({"textDocument": {
                        "uri": uri.as_str(),
                        "languageId": self.language_id(path),
                        "version": 1,
                        "text": text,
                    }}),
                )?;
                docs.insert(
                    path.to_path_buf(),
                    Doc {
                        version: 1,
                        text: text.to_string(),
                        stamp,
                        used,
                    },
                );
                Ok((true, 1))
            }
            Some(doc) if doc.text != text => {
                doc.version += 1;
                doc.text = text.to_string();
                doc.stamp = stamp;
                doc.used = used;
                // one change without a range replaces the whole text, in every sync mode
                self.client.notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument": {"uri": uri.as_str(), "version": doc.version},
                        "contentChanges": [{"text": text}],
                    }),
                )?;
                if self.caps.save {
                    self.client.notify(
                        "textDocument/didSave",
                        json!({"textDocument": {"uri": uri.as_str()}}),
                    )?;
                }
                Ok((true, doc.version))
            }
            Some(doc) => {
                doc.stamp = stamp;
                doc.used = used;
                Ok((false, doc.version))
            }
        }
    }

    /// Stop the server's copy of `path`.
    fn close(&self, path: &Path) {
        self.docs.lock().unwrap().remove(path);
        let _ = self.client.notify(
            "textDocument/didClose",
            json!({"textDocument": {"uri": path_to_uri(path).as_str()}}),
        );
    }

    /// Close the least recently used documents other than `keep` until the open ones fit
    /// the limit.
    fn evict_over_budget(&self, keep: &Path) {
        loop {
            let victim = {
                let docs = self.docs.lock().unwrap();
                let total: usize = docs.values().map(|d| d.text.len()).sum();
                if total <= self.limits.max_open_bytes {
                    return;
                }
                docs.iter()
                    .filter(|(p, _)| p.as_path() != keep)
                    .min_by_key(|(_, d)| d.used)
                    .map(|(p, _)| p.clone())
            };
            let Some(victim) = victim else { return };
            tracing::debug!(target: LOG_TARGET, server = %self.name(), file = %victim.display(), "closing the least recently used file");
            self.close(&victim);
        }
    }

    /// Bring every other open file up to date when its size or modification time moved,
    /// and close those that were deleted or can no longer be sent.
    fn resync_others(&self, except: &Path) {
        let candidates: Vec<PathBuf> = {
            let docs = self.docs.lock().unwrap();
            if docs.len() > MAX_RESYNC_DOCS {
                return;
            }
            docs.iter()
                .filter(|(p, d)| p.as_path() != except && stamp(p) != d.stamp)
                .map(|(p, _)| p.clone())
                .collect()
        };
        for p in candidates {
            let uri = path_to_uri(&p);
            let before = stamp(&p);
            let read = match before {
                Some((len, _)) if len > self.limits.max_file_bytes => None,
                _ => std::fs::read(&p)
                    .ok()
                    .and_then(|b| String::from_utf8(b).ok()),
            };
            match read {
                Some(text) => {
                    let _ = self.push(&p, &uri, strip_bom(&text), before);
                }
                // deleted, no longer text, too big or unreadable: a stale copy would
                // answer for text that is gone
                None => self.close(&p),
            }
        }
    }

    /// Wait for a server that reports it is still indexing, for at most `index_wait`.
    async fn ready(&self, cancel: &CancellationToken) {
        let first = !self.waited_for_index.swap(true, Ordering::SeqCst);
        let opts = CallOpts {
            timeout: self.timeouts.index_wait,
            cancel,
        };
        let settle = if first { FIRST_SETTLE } else { LATER_SETTLE };
        if !self.client.wait_idle(settle, opts).await && !self.client.is_closed() {
            tracing::debug!(target: LOG_TARGET, server = %self.name(), "still busy: {:?}", self.client.busy());
        }
    }

    /// A request for something about a position, after the server is ready; asked again
    /// when the server was not ready or the document changed under it.
    async fn query(
        &self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.ready(cancel).await;
        let deadline = tokio::time::Instant::now() + self.timeouts.request;
        let mut tries = 0;
        loop {
            tries += 1;
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let opts = CallOpts {
                timeout: left,
                cancel,
            };
            match self.client.request(method, params.clone(), opts).await {
                Err(e) if e.is_retryable() && tries < MAX_TRIES && !left.is_zero() => {
                    tokio::select! {
                        () = tokio::time::sleep(RETRY_PAUSE) => {}
                        () = cancel.cancelled() => return Err(LspError::Cancelled),
                    }
                }
                other => return other,
            }
        }
    }

    fn unsupported(&self, what: &str) -> LspError {
        LspError::Unsupported {
            server: self.name().to_string(),
            what: what.to_string(),
        }
    }

    fn text_document_position(uri: &Uri, pos: Position) -> Value {
        json!({"textDocument": {"uri": uri.as_str()}, "position": pos})
    }

    pub async fn definition(
        &self,
        uri: &Uri,
        pos: Position,
        cancel: &CancellationToken,
    ) -> Result<Vec<Location>, LspError> {
        if !self.caps.definition {
            return Err(self.unsupported("go to definition"));
        }
        let v = self
            .query(
                "textDocument/definition",
                Self::text_document_position(uri, pos),
                cancel,
            )
            .await?;
        locations(&v)
    }

    pub async fn references(
        &self,
        uri: &Uri,
        pos: Position,
        include_declaration: bool,
        cancel: &CancellationToken,
    ) -> Result<Vec<Location>, LspError> {
        if !self.caps.references {
            return Err(self.unsupported("find references"));
        }
        let mut params = Self::text_document_position(uri, pos);
        params["context"] = json!({"includeDeclaration": include_declaration});
        let v = self
            .query("textDocument/references", params, cancel)
            .await?;
        locations(&v)
    }

    /// The hover text, flattened to markdown; `None` when the server has nothing there.
    pub async fn hover(
        &self,
        uri: &Uri,
        pos: Position,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, LspError> {
        if !self.caps.hover {
            return Err(self.unsupported("hover"));
        }
        let v = self
            .query(
                "textDocument/hover",
                Self::text_document_position(uri, pos),
                cancel,
            )
            .await?;
        Ok(hover_text(
            &v.get("contents").cloned().unwrap_or(Value::Null),
        ))
    }

    /// The diagnostics of a synced document: asked for when the server answers pull
    /// requests, otherwise the ones it pushed, waiting for them when the document was just
    /// sent. `None` when none arrived in time.
    pub async fn diagnostics(
        &self,
        synced: &Synced,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<Diagnostic>>, LspError> {
        self.ready(cancel).await;
        if self.caps.pull_diagnostics {
            let opts = CallOpts {
                timeout: self.timeouts.request,
                cancel,
            };
            let v = self
                .client
                .request(
                    "textDocument/diagnostic",
                    json!({"textDocument": {"uri": synced.uri.as_str()}}),
                    opts,
                )
                .await?;
            if v.get("kind").and_then(Value::as_str) == Some("full") {
                let items = v.get("items").cloned().unwrap_or(json!([]));
                return serde_json::from_value(items)
                    .map(Some)
                    .map_err(|e| LspError::Protocol(format!("bad diagnostics: {e}")));
            }
        }
        let opts = CallOpts {
            timeout: self.timeouts.diagnostics_wait,
            cancel,
        };
        let uri = synced.uri.as_str();
        // what was sent is judged by its own publications; what was already open and
        // unchanged by the last one
        let after = if synced.sent { synced.seq_before } else { 0 };
        let have = !synced.sent
            && self
                .client
                .published(uri)
                .is_some_and(|p| p.is_for(synced.version));
        let arrived = have
            || self
                .client
                .wait_published(
                    uri,
                    after,
                    synced.version,
                    self.timeouts.diagnostics_settle,
                    opts,
                )
                .await;
        if self.client.is_closed() {
            return Err(LspError::Crashed(self.name().to_string()));
        }
        Ok(arrived
            .then(|| self.client.published(uri).map(|p| p.items))
            .flatten())
    }
}

fn client_capabilities() -> Value {
    json!({
        "general": {"positionEncodings": ["utf-8", "utf-16", "utf-32"]},
        "workspace": {"configuration": true, "workspaceFolders": true},
        "window": {"workDoneProgress": true},
        "textDocument": {
            "synchronization": {"didSave": true},
            "definition": {"linkSupport": true},
            "references": {},
            "hover": {"contentFormat": ["markdown", "plaintext"]},
            "publishDiagnostics": {"versionSupport": true},
            "diagnostic": {"dynamicRegistration": false},
        },
    })
}

/// A definition or reference answer in any of its shapes as plain locations.
fn locations(v: &Value) -> Result<Vec<Location>, LspError> {
    let bad = |e: serde_json::Error| LspError::Protocol(format!("unexpected locations: {e}"));
    match v {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                if item.get("targetUri").is_some() {
                    // a LocationLink: the selected name, not the whole definition
                    let uri = serde_json::from_value(item["targetUri"].clone()).map_err(bad)?;
                    let range = item
                        .get("targetSelectionRange")
                        .or_else(|| item.get("targetRange"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    Ok(Location::new(
                        uri,
                        serde_json::from_value(range).map_err(bad)?,
                    ))
                } else {
                    serde_json::from_value(item.clone()).map_err(bad)
                }
            })
            .collect(),
        single => serde_json::from_value(single.clone())
            .map(|l| vec![l])
            .map_err(bad),
    }
}

fn marked(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Object(o) if o.contains_key("language") => format!(
            "```{}\n{}\n```",
            o["language"].as_str().unwrap_or(""),
            o.get("value").and_then(Value::as_str).unwrap_or("")
        ),
        Value::Object(o) => o
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

fn hover_text(contents: &Value) -> Option<String> {
    let text = match contents {
        Value::Array(items) => items.iter().map(marked).collect::<Vec<_>>().join("\n\n"),
        other => marked(other),
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// The path of a location's file, when it is a local one.
pub fn location_path(l: &Location) -> Option<PathBuf> {
    uri_to_path(&l.uri)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn locations_in_every_shape() {
        let loc = json!({"uri": "file:///a.rs", "range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5}}});
        let link = json!({
            "targetUri": "file:///b.rs",
            "targetRange": {"start": {"line": 0, "character": 0}, "end": {"line": 9, "character": 0}},
            "targetSelectionRange": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 8}}
        });
        assert!(locations(&Value::Null).unwrap().is_empty());
        let one = locations(&loc).unwrap();
        assert_eq!(one[0].range.start, Position::new(1, 2));
        let both = locations(&json!([loc, link])).unwrap();
        assert_eq!(both.len(), 2);
        assert_eq!(both[1].uri.as_str(), "file:///b.rs");
        assert_eq!(
            both[1].range.start,
            Position::new(3, 4),
            "the name, not the whole body"
        );
        assert!(locations(&json!("nonsense")).is_err());
    }

    #[test]
    fn hover_contents_in_every_shape() {
        for (v, want) in [
            (
                json!({"kind": "markdown", "value": " fn f() "}),
                Some("fn f()"),
            ),
            (json!("plain"), Some("plain")),
            (
                json!({"language": "rust", "value": "x: u8"}),
                Some("```rust\nx: u8\n```"),
            ),
            (
                json!(["a", {"language": "c", "value": "b"}]),
                Some("a\n\n```c\nb\n```"),
            ),
            (json!({"kind": "plaintext", "value": "  "}), None),
            (Value::Null, None),
        ] {
            assert_eq!(hover_text(&v).as_deref(), want, "{v}");
        }
    }

    #[test]
    fn capabilities_are_read_leniently() {
        let c = Capabilities::from_json(&json!({
            "definitionProvider": true,
            "referencesProvider": {"workDoneProgress": true},
            "hoverProvider": false,
            "diagnosticProvider": {"interFileDependencies": true},
            "textDocumentSync": {"openClose": true, "change": 2, "save": {"includeText": false}}
        }));
        assert!(c.definition && c.references && !c.hover && c.pull_diagnostics && c.save);
        let c = Capabilities::from_json(&json!({"textDocumentSync": 1}));
        assert!(!c.definition && !c.save);
    }
}
