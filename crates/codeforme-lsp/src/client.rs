//! JSON-RPC over a byte stream: requests with timeouts and cancellation, notifications,
//! and what the server tells us unasked (diagnostics, progress, requests for settings).

use crate::LspError;
use crate::framing::{Decoder, encode};
use lsp_types::Diagnostic;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

pub type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
pub type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

const READ_CHUNK: usize = 16 * 1024;
const METHOD_NOT_FOUND: i64 = -32601;
/// `$/progress` and the `window/*` messages are not interesting enough to log above this.
const LOG_TARGET: &str = "codeforme_lsp";

/// A response that is an error, or the end of the connection.
enum Failure {
    Error { code: i64, message: String },
    Closed,
}

type Reply = Result<Value, Failure>;

/// The last diagnostics a server pushed for one document.
#[derive(Debug, Clone)]
pub struct Published {
    /// Increases with every publication of every document of this server.
    pub seq: u64,
    pub version: Option<i32>,
    pub items: Vec<Diagnostic>,
    at: Instant,
}

impl Published {
    /// Whether this is for document version `min_version` or a later one (a publication
    /// that names no version is taken as current).
    pub fn is_for(&self, min_version: i32) -> bool {
        self.version.is_none_or(|v| v >= min_version)
    }
}

struct State {
    diagnostics: HashMap<String, Published>,
    seq: u64,
    /// Work in progress by token, with its title.
    progress: BTreeMap<String, String>,
    /// When anything in this state last changed.
    last_change: Instant,
}

struct Inner {
    name: String,
    root_uri: String,
    /// Answers to `workspace/configuration`, by dotted section name.
    settings: Option<Value>,
    out: mpsc::UnboundedSender<Vec<u8>>,
    next_id: AtomicI64,
    pending: Mutex<HashMap<i64, oneshot::Sender<Reply>>>,
    state: Mutex<State>,
    /// Counts changes of `state` and of `closed`, to wake the waiters.
    changed: watch::Sender<u64>,
    closed: AtomicBool,
}

/// What an operation waits for and how it ends early.
#[derive(Clone, Copy)]
pub struct CallOpts<'a> {
    pub timeout: Duration,
    pub cancel: &'a CancellationToken,
}

/// One connection to a language server. Cheap to clone.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

impl Inner {
    fn bump(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    fn touch(state: &mut State) {
        state.last_change = Instant::now();
    }

    fn send(&self, msg: &Value) -> bool {
        !self.closed.load(Ordering::SeqCst) && self.out.send(encode(msg)).is_ok()
    }

    /// The connection ended: fail what waits for an answer and wake whoever waits for news.
    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let pending: Vec<_> = self.pending.lock().unwrap().drain().collect();
        for (_, tx) in pending {
            let _ = tx.send(Err(Failure::Closed));
        }
        self.bump();
    }

    fn dispatch(&self, msg: Value) {
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").filter(|v| !v.is_null());
        match (method, id) {
            (Some(method), Some(id)) => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let reply = match self.answer_request(method, &params) {
                    Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                    Err((code, message)) => {
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
                    }
                };
                self.send(&reply);
            }
            (Some(method), None) => {
                self.notification(method, msg.get("params").unwrap_or(&Value::Null));
            }
            (None, Some(id)) => self.response(id, &msg),
            (None, None) => {
                tracing::debug!(target: LOG_TARGET, server = %self.name, "ignoring a message with neither method nor id")
            }
        }
    }

    fn response(&self, id: &Value, msg: &Value) {
        let Some(id) = id
            .as_i64()
            .or_else(|| id.as_str().and_then(|s| s.parse().ok()))
        else {
            return;
        };
        let Some(tx) = self.pending.lock().unwrap().remove(&id) else {
            // answered after a timeout or cancel
            return;
        };
        let reply = match msg.get("error") {
            Some(e) => Err(Failure::Error {
                code: e.get("code").and_then(Value::as_i64).unwrap_or(0),
                message: e
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("no message")
                    .to_string(),
            }),
            None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
        };
        let _ = tx.send(reply);
    }

    /// Defaults that keep a server going: we have no settings UI, no editor and no write
    /// access to the files through the server.
    fn answer_request(&self, method: &str, params: &Value) -> Result<Value, (i64, String)> {
        match method {
            "workspace/configuration" => {
                let items = params
                    .get("items")
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice);
                Ok(Value::Array(
                    items
                        .iter()
                        .map(|item| self.setting(item.get("section").and_then(Value::as_str)))
                        .collect(),
                ))
            }
            "workspace/workspaceFolders" => {
                Ok(json!([{"uri": self.root_uri, "name": "workspace"}]))
            }
            "window/workDoneProgress/create"
            | "client/registerCapability"
            | "client/unregisterCapability"
            | "window/showMessageRequest"
            | "workspace/semanticTokens/refresh"
            | "workspace/inlayHint/refresh"
            | "workspace/codeLens/refresh"
            | "workspace/inlineValue/refresh" => Ok(Value::Null),
            "workspace/diagnostic/refresh" => {
                self.bump();
                Ok(Value::Null)
            }
            "workspace/applyEdit" => Ok(json!({
                "applied": false,
                "failureReason": "this client is read-only"
            })),
            "window/showDocument" => Ok(json!({"success": false})),
            _ => Err((METHOD_NOT_FOUND, format!("unsupported request `{method}`"))),
        }
    }

    fn setting(&self, section: Option<&str>) -> Value {
        let Some(settings) = &self.settings else {
            return Value::Null;
        };
        let Some(section) = section.filter(|s| !s.is_empty()) else {
            return settings.clone();
        };
        section
            .split('.')
            .try_fold(settings, |v, key| v.get(key))
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn notification(&self, method: &str, params: &Value) {
        match method {
            "textDocument/publishDiagnostics" => {
                let Some(uri) = params.get("uri").and_then(Value::as_str) else {
                    return;
                };
                let items = params
                    .get("diagnostics")
                    .cloned()
                    .and_then(|d| serde_json::from_value(d).ok())
                    .unwrap_or_default();
                let mut state = self.state.lock().unwrap();
                state.seq += 1;
                let published = Published {
                    seq: state.seq,
                    version: params
                        .get("version")
                        .and_then(Value::as_i64)
                        .and_then(|v| i32::try_from(v).ok()),
                    items,
                    at: Instant::now(),
                };
                state.diagnostics.insert(uri.to_string(), published);
                Self::touch(&mut state);
                drop(state);
                self.bump();
            }
            "$/progress" => {
                let token = match params.get("token") {
                    Some(Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                    None => return,
                };
                let value = params.get("value").unwrap_or(&Value::Null);
                let mut state = self.state.lock().unwrap();
                match value.get("kind").and_then(Value::as_str) {
                    Some("begin") => {
                        let title = value.get("title").and_then(Value::as_str).unwrap_or("");
                        state.progress.insert(token, title.to_string());
                    }
                    Some("end") => {
                        state.progress.remove(&token);
                    }
                    _ => {}
                }
                Self::touch(&mut state);
                drop(state);
                self.bump();
            }
            "window/logMessage" | "window/showMessage" => {
                if let Some(m) = params.get("message").and_then(Value::as_str) {
                    tracing::debug!(target: LOG_TARGET, server = %self.name, "{m}");
                }
            }
            _ => {}
        }
    }
}

/// Cancels a request that stops being waited for, whatever the reason: timeout, the agent
/// cancelling, or the future being dropped.
struct CancelOnDrop {
    inner: Arc<Inner>,
    id: i64,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed
            && self
                .inner
                .pending
                .lock()
                .unwrap()
                .remove(&self.id)
                .is_some()
        {
            self.inner.send(&json!({
                "jsonrpc": "2.0",
                "method": "$/cancelRequest",
                "params": {"id": self.id}
            }));
        }
    }
}

impl Client {
    /// Start talking over `reader` and `writer`. `root` and `settings` shape the answers
    /// to the server's own requests. Must run inside a tokio runtime.
    pub fn start(
        name: &str,
        root_uri: &str,
        settings: Option<Value>,
        mut reader: BoxRead,
        mut writer: BoxWrite,
    ) -> Client {
        let (out, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (changed, _) = watch::channel(0);
        let inner = Arc::new(Inner {
            name: name.to_string(),
            root_uri: root_uri.to_string(),
            settings,
            out,
            next_id: AtomicI64::new(1),
            pending: Mutex::default(),
            state: Mutex::new(State {
                diagnostics: HashMap::new(),
                seq: 0,
                progress: BTreeMap::new(),
                last_change: Instant::now(),
            }),
            changed,
            closed: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&inner);
        tokio::spawn(async move {
            let mut decoder = Decoder::default();
            let mut buf = vec![0u8; READ_CHUNK];
            'read: loop {
                let n = match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let Some(inner) = weak.upgrade() else { return };
                decoder.push(&buf[..n]);
                loop {
                    match decoder.next_message() {
                        Ok(Some(msg)) => inner.dispatch(msg),
                        Ok(None) => break,
                        Err(e) if e.is_fatal() => {
                            tracing::warn!(target: LOG_TARGET, server = %inner.name, "dropping the connection: {e}");
                            break 'read;
                        }
                        Err(e) => {
                            tracing::warn!(target: LOG_TARGET, server = %inner.name, "{e}");
                        }
                    }
                }
            }
            if let Some(inner) = weak.upgrade() {
                inner.close();
            }
        });
        let weak = Arc::downgrade(&inner);
        tokio::spawn(async move {
            while let Some(bytes) = rx.recv().await {
                if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
                    break;
                }
            }
            if let Some(inner) = weak.upgrade() {
                inner.close();
            }
            let _ = writer.shutdown().await;
        });
        Client { inner }
    }

    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// Whether the connection has ended (the server exited or its pipes broke).
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    /// Wait until the connection ends.
    pub async fn closed(&self) {
        let mut rx = self.inner.changed.subscribe();
        while !self.is_closed() {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    pub fn notify(&self, method: &str, params: impl Serialize) -> Result<(), LspError> {
        let params = serde_json::to_value(params).map_err(|e| LspError::Protocol(e.to_string()))?;
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        if self.inner.send(&msg) {
            Ok(())
        } else {
            Err(LspError::Crashed(self.inner.name.clone()))
        }
    }

    /// Send a request and wait for its answer. After `opts.timeout`, or when
    /// `opts.cancel` fires, or when this future is dropped, the server is told to stop
    /// working on it (`$/cancelRequest`).
    pub async fn request(
        &self,
        method: &str,
        params: impl Serialize,
        opts: CallOpts<'_>,
    ) -> Result<Value, LspError> {
        let crashed = || LspError::Crashed(self.inner.name.clone());
        let params = serde_json::to_value(params).map_err(|e| LspError::Protocol(e.to_string()))?;
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().unwrap().insert(id, tx);
        // armed before sending, so that whatever happens next the pending entry goes
        let mut guard = CancelOnDrop {
            inner: self.inner.clone(),
            id,
            armed: true,
        };
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if !self.inner.send(&msg) {
            guard.armed = false;
            self.inner.pending.lock().unwrap().remove(&id);
            return Err(crashed());
        }
        let reply = tokio::select! {
            r = rx => r,
            () = tokio::time::sleep(opts.timeout) => {
                return Err(LspError::Timeout { method: method.to_string(), after: opts.timeout });
            }
            () = opts.cancel.cancelled() => return Err(LspError::Cancelled),
        };
        guard.armed = false;
        match reply {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(Failure::Error { code, message })) => Err(LspError::Server { code, message }),
            Ok(Err(Failure::Closed)) | Err(_) => Err(crashed()),
        }
    }

    /// A request with typed parameters and result.
    pub async fn call<R: lsp_types::request::Request>(
        &self,
        params: R::Params,
        opts: CallOpts<'_>,
    ) -> Result<R::Result, LspError> {
        let value = self.request(R::METHOD, params, opts).await?;
        serde_json::from_value(value)
            .map_err(|e| LspError::Protocol(format!("unexpected answer to `{}`: {e}", R::METHOD)))
    }

    /// The diagnostics last pushed for `uri`.
    pub fn published(&self, uri: &str) -> Option<Published> {
        self.inner
            .state
            .lock()
            .unwrap()
            .diagnostics
            .get(uri)
            .cloned()
    }

    /// The number of the latest publication of any document (0 before the first).
    pub fn diagnostics_seq(&self) -> u64 {
        self.inner.state.lock().unwrap().seq
    }

    /// Titles of the work the server reports as running.
    pub fn busy(&self) -> Vec<String> {
        self.inner
            .state
            .lock()
            .unwrap()
            .progress
            .values()
            .cloned()
            .collect()
    }

    /// Wait for a publication for `uri` numbered above `after` that no newer one follows
    /// within `settle` (servers publish in several rounds: syntax first, then types). One
    /// that names a document version older than `min_version` is for text that has been
    /// replaced, and does not count. `false` when none came in time, the connection ended,
    /// or `cancel` fired.
    pub async fn wait_published(
        &self,
        uri: &str,
        after: u64,
        min_version: i32,
        settle: Duration,
        opts: CallOpts<'_>,
    ) -> bool {
        self.wait(opts, |s| {
            s.diagnostics
                .get(uri)
                .filter(|p| p.seq > after && p.is_for(min_version))
                .map(|p| settle.saturating_sub(p.at.elapsed()))
        })
        .await
    }

    /// Wait until the server reports no work in progress, and nothing changed for
    /// `settle` (it may start the next piece right after finishing one).
    pub async fn wait_idle(&self, settle: Duration, opts: CallOpts<'_>) -> bool {
        self.wait(opts, |s| {
            s.progress
                .is_empty()
                .then(|| settle.saturating_sub(s.last_change.elapsed()))
        })
        .await
    }

    /// Wait for `ready` to return `Some(Duration::ZERO)`; `Some(d)` asks to look again after
    /// `d` or the next change, `None` to wait for the next change.
    async fn wait(&self, opts: CallOpts<'_>, ready: impl Fn(&State) -> Option<Duration>) -> bool {
        let deadline = Instant::now() + opts.timeout;
        let mut rx = self.inner.changed.subscribe();
        loop {
            if self.is_closed() {
                return false;
            }
            let wait = match ready(&self.inner.state.lock().unwrap()) {
                Some(d) if d.is_zero() => return true,
                Some(d) => d,
                None => Duration::MAX,
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            tokio::select! {
                _ = rx.changed() => {}
                () = tokio::time::sleep(wait.min(left)) => {}
                () = opts.cancel.cancelled() => return false,
            }
        }
    }
}
