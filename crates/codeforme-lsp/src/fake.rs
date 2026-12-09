//! A scripted language server for tests, served over any pair of byte streams (an
//! in-memory duplex, or the process's own standard streams in `fake-lsp-server`).
//!
//! It keeps the text of the documents it was given and answers from it: definitions are
//! the line with `fn <word>`, references every whole-word occurrence, hover says which
//! word it saw at which position (so the tests can check the position encoding), and a
//! diagnostic is published for every line that contains `ERROR`.

use crate::client::{BoxRead, BoxWrite};
use crate::framing::{Decoder, encode};
use crate::launcher::{LaunchRequest, Launcher, Transport};
use crate::position::{Encoding, Lines, from_character};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

const CONTENT_MODIFIED: i64 = -32801;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Answer the client's offer of `utf-8` positions with `utf-8`.
    pub utf8: bool,
    /// Serve `textDocument/diagnostic` instead of pushing.
    pub pull_diagnostics: bool,
    /// After `initialized`, ask the client for its configuration, a progress token and a
    /// capability registration, and report progress for `progress_ms`.
    pub startup_requests: bool,
    pub progress_ms: u64,
    /// Methods that are never answered.
    pub hang_on: Vec<String>,
    /// Methods that end the server (as if it crashed) when they arrive.
    pub crash_on: Vec<String>,
    /// Answer `textDocument/definition` this many times with ContentModified first.
    pub content_modified: u32,
    /// Do not offer references.
    pub no_references: bool,
    /// Never answer `shutdown`.
    pub ignore_shutdown: bool,
    /// Never publish diagnostics.
    pub silent: bool,
    /// Name the document version in every publication.
    pub versioned: bool,
    /// Publish, ahead of the real diagnostics of a version, an empty set for the version
    /// before it, and send the real ones this many milliseconds later (needs `versioned`).
    pub stale_first_ms: u64,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The word at char index `at` of `line`, and the char index where it starts.
fn word_at(line: &str, at: usize) -> Option<(String, usize)> {
    let chars: Vec<char> = line.chars().collect();
    if !chars.get(at).copied().is_some_and(is_word) {
        return None;
    }
    let start = (0..=at).rev().take_while(|&i| is_word(chars[i])).last()?;
    let end = (at..chars.len())
        .take_while(|&i| is_word(chars[i]))
        .last()?
        + 1;
    Some((chars[start..end].iter().collect(), start))
}

/// Character offset (in `enc`) of char index `idx` of `line`.
fn offset(line: &str, idx: usize, enc: Encoding) -> usize {
    line.chars().take(idx).map(|c| enc.width(c)).sum()
}

fn find_words(text: &str, word: &str, enc: Encoding) -> Vec<(usize, usize, usize)> {
    let lines = Lines::new(text);
    let mut out = Vec::new();
    for l in 0..lines.count() {
        let line = lines.get(l).unwrap_or("");
        let chars: Vec<char> = line.chars().collect();
        let w: Vec<char> = word.chars().collect();
        let mut i = 0;
        while i + w.len() <= chars.len() {
            let whole = chars[i..i + w.len()] == w[..]
                && (i == 0 || !is_word(chars[i - 1]))
                && chars.get(i + w.len()).is_none_or(|c| !is_word(*c));
            if whole {
                out.push((l, offset(line, i, enc), offset(line, i + w.len(), enc)));
                i += w.len();
            } else {
                i += 1;
            }
        }
    }
    out
}

struct State {
    opts: Options,
    enc: Encoding,
    docs: BTreeMap<String, String>,
    content_modified_left: u32,
    out: mpsc::UnboundedSender<Vec<u8>>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
}

impl State {
    fn send(&self, v: &Value) {
        let _ = self.out.send(encode(v));
    }

    fn reply(&self, id: &Value, result: Value) {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn diagnostics(&self, text: &str) -> Vec<Value> {
        let lines = Lines::new(text);
        (0..lines.count())
            .filter_map(|l| {
                let line = lines.get(l)?;
                line.contains("ERROR").then(|| {
                    json!({
                        "range": {"start": {"line": l, "character": 0},
                                  "end": {"line": l, "character": offset(line, line.chars().count(), self.enc)}},
                        "severity": 1,
                        "source": "fake",
                        "code": "E0001",
                        "message": "ERROR on this line"
                    })
                })
            })
            .collect()
    }

    fn publish(&self, uri: &str, version: &Value) {
        if self.opts.pull_diagnostics || self.opts.silent {
            return;
        }
        let items = self.diagnostics(self.docs.get(uri).map_or("", String::as_str));
        let message = |version: &Value, items: Vec<Value>| {
            let mut params = json!({"uri": uri, "diagnostics": items});
            if self.opts.versioned {
                params["version"] = version.clone();
            }
            json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": params})
        };
        if self.opts.stale_first_ms == 0 {
            self.send(&message(version, items));
            return;
        }
        let before = json!(version.as_i64().unwrap_or(1) - 1);
        self.send(&message(&before, Vec::new()));
        let (out, real) = (self.out.clone(), message(version, items));
        let delay = Duration::from_millis(self.opts.stale_first_ms);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = out.send(encode(&real));
        });
    }

    /// (uri, text, line, char index, word) under the request's position.
    fn word_under(&self, params: &Value) -> Option<(String, usize, usize, String)> {
        let uri = params["textDocument"]["uri"].as_str()?.to_string();
        let line = params["position"]["line"].as_u64()? as usize;
        let character = params["position"]["character"].as_u64()? as u32;
        let text = self.docs.get(&uri)?;
        let line_text = Lines::new(text).get(line)?.to_string();
        let idx = from_character(&line_text, character, self.enc) - 1;
        let (word, _) = word_at(&line_text, idx)?;
        Some((uri, line, usize::try_from(character).ok()?, word))
    }

    fn range(l: usize, s: usize, e: usize) -> Value {
        json!({"start": {"line": l, "character": s}, "end": {"line": l, "character": e}})
    }

    /// `true` ends the server.
    fn handle(&mut self, msg: &Value) -> bool {
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = msg.get("id");
        let params = msg.get("params").unwrap_or(&Value::Null);
        if id.is_some() && method.is_empty() {
            (self.log)(&format!(
                "response {} result={} error={}",
                msg["id"],
                msg.get("result").unwrap_or(&Value::Null),
                msg.get("error").unwrap_or(&Value::Null)
            ));
            return false;
        }
        if self.opts.crash_on.iter().any(|m| m == method) {
            (self.log)(&format!("crashing on {method}"));
            return true;
        }
        if self.opts.hang_on.iter().any(|m| m == method) {
            (self.log)(&format!(
                "hanging on {method} {}",
                id.cloned().unwrap_or(Value::Null)
            ));
            return false;
        }
        match (method, id) {
            ("initialize", Some(id)) => {
                let offered_utf8 = params["capabilities"]["general"]["positionEncodings"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|e| e == "utf-8"));
                let mut caps = json!({
                    "definitionProvider": true,
                    "referencesProvider": !self.opts.no_references,
                    "hoverProvider": true,
                    "textDocumentSync": {"openClose": true, "change": 1, "save": {}},
                });
                if self.opts.utf8 && offered_utf8 {
                    caps["positionEncoding"] = json!("utf-8");
                    self.enc = Encoding::Utf8;
                }
                if self.opts.pull_diagnostics {
                    caps["diagnosticProvider"] =
                        json!({"interFileDependencies": false, "workspaceDiagnostics": false});
                }
                (self.log)(&format!("initialize root={}", params["rootUri"]));
                self.reply(
                    id,
                    json!({"capabilities": caps, "serverInfo": {"name": "fake"}}),
                );
            }
            ("initialized", None) => {
                if self.opts.startup_requests {
                    self.startup();
                }
            }
            ("shutdown", Some(id)) => {
                if !self.opts.ignore_shutdown {
                    self.reply(id, Value::Null);
                }
            }
            ("exit", None) => return true,
            ("textDocument/didOpen", None) => {
                let d = &params["textDocument"];
                let (uri, text) = (
                    d["uri"].as_str().unwrap_or(""),
                    d["text"].as_str().unwrap_or(""),
                );
                (self.log)(&format!(
                    "didOpen {uri} v{} {}",
                    d["version"], d["languageId"]
                ));
                self.docs.insert(uri.to_string(), text.to_string());
                self.publish(uri, &d["version"]);
            }
            ("textDocument/didChange", None) => {
                let uri = params["textDocument"]["uri"].as_str().unwrap_or("");
                let text = params["contentChanges"][0]["text"].as_str().unwrap_or("");
                (self.log)(&format!(
                    "didChange {uri} v{}",
                    params["textDocument"]["version"]
                ));
                self.docs.insert(uri.to_string(), text.to_string());
                self.publish(uri, &params["textDocument"]["version"]);
            }
            ("textDocument/didSave", None) => (self.log)("didSave"),
            ("textDocument/didClose", None) => {
                let uri = params["textDocument"]["uri"].as_str().unwrap_or("");
                (self.log)(&format!("didClose {uri}"));
                self.docs.remove(uri);
            }
            ("workspace/didChangeConfiguration", None) => {
                (self.log)(&format!("didChangeConfiguration {}", params["settings"]));
            }
            ("$/cancelRequest", None) => (self.log)(&format!("cancel {}", params["id"])),
            ("textDocument/diagnostic", Some(id)) => {
                let uri = params["textDocument"]["uri"].as_str().unwrap_or("");
                let items = self.diagnostics(self.docs.get(uri).map_or("", String::as_str));
                self.reply(id, json!({"kind": "full", "items": items}));
            }
            ("textDocument/definition", Some(id)) => {
                if self.content_modified_left > 0 {
                    self.content_modified_left -= 1;
                    self.send(&json!({"jsonrpc": "2.0", "id": id,
                        "error": {"code": CONTENT_MODIFIED, "message": "content modified"}}));
                    return false;
                }
                let found = self.word_under(params).and_then(|(_, _, _, word)| {
                    let needle = format!("fn {word}");
                    self.docs.iter().find_map(|(uri, text)| {
                        let lines = Lines::new(text);
                        (0..lines.count()).find_map(|l| {
                            let line = lines.get(l)?;
                            let at = line.find(&needle)? + 3;
                            let idx = line[..at].chars().count();
                            Some(json!({"uri": uri, "range": Self::range(
                                l,
                                offset(line, idx, self.enc),
                                offset(line, idx + word.chars().count(), self.enc))}))
                        })
                    })
                });
                self.reply(id, found.unwrap_or(Value::Null));
            }
            ("textDocument/references", Some(id)) => {
                let locations: Vec<Value> = self
                    .word_under(params)
                    .map(|(_, _, _, word)| {
                        self.docs
                            .iter()
                            .flat_map(|(uri, text)| {
                                find_words(text, &word, self.enc)
                                    .into_iter()
                                    .map(move |(l, s, e)| json!({"uri": uri, "range": Self::range(l, s, e)}))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.reply(id, Value::Array(locations));
            }
            ("textDocument/hover", Some(id)) => {
                let result = self.word_under(params).map_or(Value::Null, |(_, line, character, word)| {
                    json!({"contents": {"kind": "markdown", "value": format!("{word} at {line}:{character}")}})
                });
                self.reply(id, result);
            }
            (_, Some(id)) => self.send(&json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("no such method {method}")}})),
            _ => {}
        }
        false
    }

    fn startup(&self) {
        let out = self.out.clone();
        let ms = self.opts.progress_ms.max(1);
        tokio::spawn(async move {
            let send = |v: Value| {
                let _ = out.send(encode(&v));
            };
            send(
                json!({"jsonrpc": "2.0", "id": "cfg", "method": "workspace/configuration",
                "params": {"items": [{"section": "fake.setting"}, {}]}}),
            );
            send(
                json!({"jsonrpc": "2.0", "id": "prog", "method": "window/workDoneProgress/create",
                "params": {"token": "idx"}}),
            );
            send(
                json!({"jsonrpc": "2.0", "id": "reg", "method": "client/registerCapability",
                "params": {"registrations": []}}),
            );
            send(
                json!({"jsonrpc": "2.0", "id": "odd", "method": "fake/unknownRequest", "params": {}}),
            );
            send(json!({"jsonrpc": "2.0", "method": "$/progress",
                "params": {"token": "idx", "value": {"kind": "begin", "title": "Indexing"}}}));
            tokio::time::sleep(Duration::from_millis(ms)).await;
            send(json!({"jsonrpc": "2.0", "method": "$/progress",
                "params": {"token": "idx", "value": {"kind": "end"}}}));
        });
    }
}

/// Serve until `exit`, a crash scripted in `opts`, or the end of `reader`. `log` receives
/// a line for what the client sent that the tests want to see.
pub async fn serve<R, W, L>(opts: Options, mut reader: R, mut writer: W, log: L)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
    L: Fn(&str) + Send + Sync + 'static,
{
    let (out, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let writer_task = tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            if writer.write_all(&bytes).await.is_err() || writer.flush().await.is_err() {
                return;
            }
        }
        let _ = writer.shutdown().await;
    });
    let mut state = State {
        content_modified_left: opts.content_modified,
        opts,
        enc: Encoding::Utf16,
        docs: BTreeMap::new(),
        out,
        log: Arc::new(log),
    };
    let mut decoder = Decoder::default();
    let mut buf = vec![0u8; 8192];
    'serve: while let Ok(n) = reader.read(&mut buf).await {
        if n == 0 {
            break;
        }
        decoder.push(&buf[..n]);
        while let Ok(Some(msg)) = decoder.next_message() {
            if state.handle(&msg) {
                break 'serve;
            }
        }
    }
    // let what was queued go out, then close the stream
    drop(state);
    let _ = writer_task.await;
}

/// A launcher that serves from memory, each launch with the next entry of the options (the
/// last one repeats), and keeps what the server logged.
pub struct MemLauncher {
    options: Vec<Options>,
    launches: AtomicUsize,
    log: Arc<Mutex<Vec<String>>>,
    roots: Mutex<Vec<PathBuf>>,
}

impl MemLauncher {
    pub fn new(options: Vec<Options>) -> Arc<MemLauncher> {
        assert!(!options.is_empty());
        Arc::new(MemLauncher {
            options,
            launches: AtomicUsize::new(0),
            log: Arc::default(),
            roots: Mutex::default(),
        })
    }

    /// What the servers logged so far, over all launches.
    pub fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    pub fn launches(&self) -> usize {
        self.launches.load(Ordering::SeqCst)
    }

    /// The directory of each launch.
    pub fn roots(&self) -> Vec<PathBuf> {
        self.roots.lock().unwrap().clone()
    }
}

impl Launcher for Arc<MemLauncher> {
    fn locate(&self, program: &str, _: &Path) -> Option<PathBuf> {
        Some(PathBuf::from(program))
    }

    fn launch(&self, req: &LaunchRequest) -> std::io::Result<Transport> {
        let n = self.launches.fetch_add(1, Ordering::SeqCst);
        self.roots.lock().unwrap().push(req.cwd.to_path_buf());
        let opts = self.options[n.min(self.options.len() - 1)].clone();
        let (client_end, server_end) = tokio::io::duplex(1 << 20);
        let (server_r, server_w) = tokio::io::split(server_end);
        let (client_r, client_w) = tokio::io::split(client_end);
        let log = self.log.clone();
        tokio::spawn(serve(opts, server_r, server_w, move |l| {
            log.lock().unwrap().push(l.to_string());
        }));
        Ok(Transport {
            reader: Box::new(client_r) as BoxRead,
            writer: Box::new(client_w) as BoxWrite,
            stderr: None,
            child: None,
            guard: None,
            ready: None,
            why_it_ended: None,
        })
    }
}
