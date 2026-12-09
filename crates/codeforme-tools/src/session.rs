//! Per-session checkpoints for undo, and the session list.
//!
//! Layout under the sessions directory (`$XDG_DATA_HOME/codeforme/sessions` by default):
//!
//! ```text
//! <session-id>/meta.json                       workspace root, start time, prompt, provider, model, effort
//! <session-id>/conversation.jsonl              the conversation, one message per line (see `conversation`)
//! <session-id>/log.jsonl                       one JSON event per line (turns, shell runs, undo)
//! <session-id>/checkpoints/<turn>/index.json   files this turn changed, with their old state
//! <session-id>/checkpoints/<turn>/blobs/<n>    old content of each file that existed
//! ```
//!
//! A turn is the batch of tool calls from one model message. The first change to a path
//! within a turn records its previous content (or that it did not exist), so undoing the
//! turn restores that state. The git index is never touched. Shell commands can change
//! files in ways that cannot be captured; they are only noted in `log.jsonl`.

use crate::conversation::ConversationStats;
use crate::env::{Recorder, SavedFile};
use crate::fsutil::atomic_write;
use crate::gitwatch::is_watched_rel;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const META_FILE: &str = "meta.json";
pub(crate) const LOG_FILE: &str = "log.jsonl";
const CHECKPOINTS_DIR: &str = "checkpoints";
const INDEX_FILE: &str = "index.json";
const BLOBS_DIR: &str = "blobs";
const TURN_PREFIX: &str = "turn-";
/// Session data may hold file contents: keep it private to the user.
#[cfg(unix)]
const PRIVATE_DIR_MODE: u32 = 0o700;
/// Permission bits restored by undo. Setuid, setgid and sticky are never restored.
const MODE_MASK: u32 = 0o777;
const GIT_DIR: &str = ".git";
/// `after` value of a file the agent deleted.
const AFTER_ABSENT: &str = "absent";

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("{0}")]
    Msg(String),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
}

fn io_err(context: impl Into<String>) -> impl FnOnce(io::Error) -> SessionError {
    let context = context.into();
    move |source| SessionError::Io { context, source }
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionMeta {
    pub id: String,
    pub workspace_root: PathBuf,
    /// Unix seconds.
    pub started_at: u64,
    pub prompt: String,
    #[serde(default)]
    pub model: Option<String>,
    /// Provider name the session last ran with (updated when a resume switches it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Reasoning effort the session last ran with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Messages in `conversation.jsonl`, kept here so listing sessions does not read the
    /// conversations. Sessions from before this field are counted by scanning the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_messages: Option<usize>,
    /// Prompts typed by the user (see `conversation_messages`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_turns: Option<usize>,
    /// What the session has cost so far over all the processes that ran it, in
    /// picodollars (priced requests only). A resume counts it against the budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spent_pico: Option<u64>,
}

/// Held around every read-modify-write of a `meta.json`, so that two threads (the
/// conversation writer after each message, a model switch from the UI) cannot overwrite
/// each other's change. Other processes are kept out by the session lock.
static META_LOCK: Mutex<()> = Mutex::new(());

/// Rewrite the metadata file of the session in `session_dir`.
pub(crate) fn update_meta_in(
    session_dir: &Path,
    change: impl FnOnce(&mut SessionMeta),
) -> Result<SessionMeta, SessionError> {
    let _guard = META_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = session_dir.join(META_FILE);
    let text =
        fs::read_to_string(&path).map_err(io_err(format!("cannot read {}", path.display())))?;
    let mut meta: SessionMeta = serde_json::from_str(&text).map_err(|e| {
        SessionError::Msg(format!("corrupt session metadata {}: {e}", path.display()))
    })?;
    change(&mut meta);
    let json = serde_json::to_vec_pretty(&meta).expect("serializable");
    atomic_write(&path, &json).map_err(io_err("cannot write session metadata"))?;
    Ok(meta)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    /// Absolute path.
    path: PathBuf,
    existed: bool,
    /// Blob file name holding the old content, when the file existed.
    blob: Option<String>,
    mode: Option<u32>,
    /// Fingerprint of what the agent last left at `path` (see [`fingerprint`]), or
    /// [`AFTER_ABSENT`]. Undo compares it with the file's current state.
    #[serde(default)]
    after: Option<String>,
    /// Set for a watched `.git` file that a shell command changed (see
    /// [`Recorder::git_file_changed`]). Only such entries may name a path inside `.git`,
    /// and only the watched ones.
    #[serde(default)]
    git: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TurnIndex {
    turn: u32,
    created_at: u64,
    entries: Vec<Entry>,
    /// Directories this turn created, parents first.
    #[serde(default)]
    dirs: Vec<PathBuf>,
}

/// FNV-1a over the content plus its length. Only used to notice that a file changed
/// since the agent wrote it, never as a security measure.
fn fingerprint(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}-{}", bytes.len())
}

/// Create `path` and its parents readable by the owner only.
fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(PRIVATE_DIR_MODE);
    }
    b.create(path)
}

/// Records pre-change state for one running session.
pub struct Checkpoints {
    dir: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    turn: u32,
    seen: HashSet<PathBuf>,
    index: TurnIndex,
}

impl Checkpoints {
    /// Create the session directory and write its metadata.
    pub fn create(sessions_dir: &Path, meta: &SessionMeta) -> Result<Checkpoints, SessionError> {
        let dir = sessions_dir.join(&meta.id);
        create_private_dir_all(&dir.join(CHECKPOINTS_DIR)).map_err(io_err(format!(
            "cannot create session directory {}",
            dir.display()
        )))?;
        let json = serde_json::to_vec_pretty(meta).expect("serializable");
        {
            let _guard = META_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            atomic_write(&dir.join(META_FILE), &json)
                .map_err(io_err("cannot write session metadata"))?;
        }
        Ok(Checkpoints {
            dir,
            state: Mutex::default(),
        })
    }

    /// Reopen the existing session `meta.id` to continue it. Turn numbers carry on after
    /// the highest one ever used (including turns that were undone, whose checkpoints are
    /// gone), so a new turn never reuses or overwrites an earlier turn's checkpoint.
    /// `meta` replaces the stored metadata (provider, model and effort may have changed).
    pub fn resume(sessions_dir: &Path, meta: &SessionMeta) -> Result<Checkpoints, SessionError> {
        let dir = sessions_dir.join(&meta.id);
        if !dir.is_dir() {
            return Err(SessionError::Msg(format!(
                "no session `{}` (see `codeforme sessions`)",
                meta.id
            )));
        }
        let store = SessionStore::new(sessions_dir);
        let turn = store.highest_turn(&meta.id);
        {
            // The conversation counts belong to the saved conversation, not to the caller's
            // copy of the metadata, which may be older.
            let _guard = META_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let mut meta = meta.clone();
            if let Ok(old) = fs::read_to_string(dir.join(META_FILE))
                .map_err(|_| ())
                .and_then(|t| serde_json::from_str::<SessionMeta>(&t).map_err(|_| ()))
            {
                meta.conversation_messages = old.conversation_messages;
                meta.conversation_turns = old.conversation_turns;
            }
            let json = serde_json::to_vec_pretty(&meta).expect("serializable");
            atomic_write(&dir.join(META_FILE), &json)
                .map_err(io_err("cannot write session metadata"))?;
        }
        create_private_dir_all(&dir.join(CHECKPOINTS_DIR)).map_err(io_err(format!(
            "cannot create session directory {}",
            dir.display()
        )))?;
        let state = State {
            turn,
            ..State::default()
        };
        Ok(Checkpoints {
            dir,
            state: Mutex::new(state),
        })
    }

    pub fn session_dir(&self) -> &Path {
        &self.dir
    }

    /// Note a free-form event in the session log (best effort).
    pub fn note_event(&self, event: &str, detail: &str) {
        self.log(event, detail);
    }

    /// Start a new turn: later first-writes are grouped under it.
    pub fn begin_turn(&self) {
        let mut st = self.state.lock().unwrap();
        st.turn += 1;
        st.seen.clear();
        st.index = TurnIndex {
            turn: st.turn,
            created_at: now_secs(),
            entries: Vec::new(),
            dirs: Vec::new(),
        };
        let turn = st.turn;
        drop(st);
        self.log("turn", &format!("{turn}"));
    }

    fn turn_dir(&self, turn: u32) -> PathBuf {
        self.dir
            .join(CHECKPOINTS_DIR)
            .join(format!("{TURN_PREFIX}{turn:04}"))
    }

    fn log(&self, event: &str, detail: &str) {
        let line = serde_json::json!({"ts": now_secs(), "event": event, "detail": detail});
        // The log is best effort: losing a line must not fail a tool call.
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join(LOG_FILE))
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

impl Checkpoints {
    /// A write before any turn was announced still has to be undoable.
    fn ensure_turn(st: &mut State) {
        if st.turn == 0 {
            st.turn = 1;
            st.index.turn = 1;
            st.index.created_at = now_secs();
        }
    }

    /// Persist the current turn's index. Callers hold the state lock.
    fn save_index(&self, st: &State) -> io::Result<()> {
        let dir = self.turn_dir(st.turn);
        create_private_dir_all(&dir)?;
        let json = serde_json::to_vec_pretty(&st.index).expect("serializable");
        atomic_write(&dir.join(INDEX_FILE), &json)
    }

    /// Remember what the agent left at `path`; best effort, like the log.
    fn set_after(&self, path: &Path, after: String) {
        let mut st = self.state.lock().unwrap();
        if let Some(e) = st.index.entries.iter_mut().find(|e| e.path == path) {
            e.after = Some(after);
            let _ = self.save_index(&st);
        }
    }
}

impl Recorder for Checkpoints {
    fn before_write(&self, path: &Path) -> io::Result<()> {
        let mut st = self.state.lock().unwrap();
        Self::ensure_turn(&mut st);
        if !st.seen.insert(path.to_path_buf()) {
            return Ok(());
        }
        let turn_dir = self.turn_dir(st.turn);
        let blobs = turn_dir.join(BLOBS_DIR);
        create_private_dir_all(&blobs)?;
        let entry = match fs::metadata(path) {
            Ok(meta) if meta.is_file() => {
                let name = st.index.entries.len().to_string();
                fs::copy(path, blobs.join(&name))?;
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    Some(meta.permissions().mode())
                };
                #[cfg(not(unix))]
                let mode = None;
                Entry {
                    path: path.to_path_buf(),
                    existed: true,
                    blob: Some(name),
                    mode,
                    after: None,
                    git: false,
                }
            }
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "{} is not a regular file",
                    path.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Entry {
                path: path.to_path_buf(),
                existed: false,
                blob: None,
                mode: None,
                after: None,
                git: false,
            },
            Err(e) => return Err(e),
        };
        st.index.entries.push(entry);
        self.save_index(&st)?;
        let (turn, shown) = (st.turn, path.display().to_string());
        drop(st);
        self.log("checkpoint", &format!("turn {turn}: {shown}"));
        Ok(())
    }

    fn after_write(&self, path: &Path, bytes: &[u8]) {
        self.set_after(path, fingerprint(bytes));
    }

    fn after_delete(&self, path: &Path) {
        self.set_after(path, AFTER_ABSENT.into());
    }

    fn created_dir(&self, path: &Path) {
        let mut st = self.state.lock().unwrap();
        Self::ensure_turn(&mut st);
        if !st.index.dirs.iter().any(|d| d == path) {
            st.index.dirs.push(path.to_path_buf());
            let _ = self.save_index(&st);
        }
    }

    fn git_file_changed(&self, path: &Path, before: Option<&SavedFile>, after: Option<&[u8]>) {
        let after = after.map_or_else(|| AFTER_ABSENT.to_string(), fingerprint);
        let mut st = self.state.lock().unwrap();
        Self::ensure_turn(&mut st);
        if !st.seen.insert(path.to_path_buf()) {
            // an earlier command of this turn already saved the original state
            drop(st);
            self.set_after(path, after);
            return;
        }
        let blobs = self.turn_dir(st.turn).join(BLOBS_DIR);
        let name = st.index.entries.len().to_string();
        let saved = create_private_dir_all(&blobs)
            .and_then(|()| match before {
                Some(b) => fs::write(blobs.join(&name), &b.content),
                None => Ok(()),
            })
            .and_then(|()| {
                st.index.entries.push(Entry {
                    path: path.to_path_buf(),
                    existed: before.is_some(),
                    blob: before.map(|_| name.clone()),
                    mode: before.map(|b| b.mode),
                    after: Some(after),
                    git: true,
                });
                self.save_index(&st)
            });
        let (turn, shown) = (st.turn, path.display().to_string());
        drop(st);
        match saved {
            Ok(()) => self.log(
                "checkpoint",
                &format!("turn {turn}: {shown} (changed by bash)"),
            ),
            Err(e) => self.log("checkpoint-failed", &format!("{shown}: {e}")),
        }
    }

    fn note(&self, event: &str) {
        self.log("note", event);
    }
}

/// What undoing would do to one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoAction {
    Restore,
    /// The agent created it.
    Delete,
}

#[derive(Debug, Clone)]
pub struct UndoFile {
    pub path: PathBuf,
    pub action: UndoAction,
    /// The file is no longer as the agent left it (edited by hand, or by the shell):
    /// undoing would discard that change, so it needs `force`.
    pub changed_since: bool,
    blob: Option<PathBuf>,
    mode: Option<u32>,
}

#[derive(Debug)]
pub struct UndoPlan {
    pub meta: SessionMeta,
    /// The session's recorded workspace is not the one the undo was asked from (the
    /// recorded root comes from `meta.json`, which is not trusted): applying the plan
    /// needs `force`.
    pub other_workspace: bool,
    /// Turns that will be reverted, newest first.
    pub turns: Vec<u32>,
    /// Files in path order.
    pub files: Vec<UndoFile>,
    /// Directories the agent created; removed afterwards when they are empty.
    pub dirs: Vec<PathBuf>,
    turn_dirs: Vec<PathBuf>,
}

impl UndoPlan {
    /// Files that changed since the agent last wrote them.
    pub fn conflicts(&self) -> impl Iterator<Item = &UndoFile> {
        self.files.iter().filter(|f| f.changed_since)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct UndoReport {
    pub restored: usize,
    pub deleted: usize,
    pub dirs_removed: usize,
}

#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub meta: SessionMeta,
    /// Distinct files the session changed, including ones whose changes were undone.
    pub files_changed: usize,
    /// Turns that still have a checkpoint, so can still be undone.
    pub turns: usize,
    /// Size of the saved conversation; `None` for a session recorded before
    /// conversations were saved.
    pub conversation: Option<ConversationStats>,
    /// Turns already reverted by `undo`.
    pub turns_undone: usize,
}

/// What `undo` events in a session's log say was reverted.
#[derive(Debug, Default)]
struct UndoHistory {
    turns: HashSet<u32>,
    files: HashSet<PathBuf>,
    /// Files reverted by undos that predate the `files` field: only a count is known.
    legacy_files: usize,
}

impl UndoHistory {
    fn read(log: &Path) -> UndoHistory {
        let mut h = UndoHistory::default();
        let Ok(text) = fs::read_to_string(log) else {
            return h;
        };
        for v in text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["event"] == "undo")
        {
            let turns = v["turns"].as_array().map(|a| {
                a.iter()
                    .filter_map(|t| u32::try_from(t.as_u64()?).ok())
                    .collect::<Vec<_>>()
            });
            if let (Some(turns), Some(files)) = (turns, v["files"].as_array()) {
                h.turns.extend(turns);
                h.files
                    .extend(files.iter().filter_map(|f| f.as_str()).map(PathBuf::from));
            } else if let Some(detail) = v["detail"].as_str() {
                h.add_legacy(detail);
            }
        }
        h
    }

    /// Parses `turns [3, 2]: 1 restored, 1 deleted, 0 directories removed`.
    fn add_legacy(&mut self, detail: &str) {
        let Some((turns, counts)) = detail
            .strip_prefix("turns [")
            .and_then(|r| r.split_once("]: "))
        else {
            return;
        };
        self.turns.extend(
            turns
                .split(',')
                .filter_map(|t| t.trim().parse::<u32>().ok()),
        );
        let n = |word: &str| {
            counts
                .split(", ")
                .find_map(|c| c.strip_suffix(word)?.trim().parse::<usize>().ok())
                .unwrap_or(0)
        };
        self.legacy_files += n(" restored") + n(" deleted");
    }
}

pub struct SessionStore {
    pub(crate) dir: PathBuf,
}

impl SessionStore {
    pub fn new(sessions_dir: impl Into<PathBuf>) -> SessionStore {
        SessionStore {
            dir: sessions_dir.into(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The metadata of session `id`.
    pub fn meta(&self, id: &str) -> Result<SessionMeta, SessionError> {
        self.load_meta(id)
    }

    /// Change the stored metadata of session `id` (for example when the model is switched
    /// in the middle of a conversation).
    pub fn update_meta(
        &self,
        id: &str,
        change: impl FnOnce(&mut SessionMeta),
    ) -> Result<SessionMeta, SessionError> {
        self.load_meta(id)?;
        update_meta_in(&self.dir.join(id), change)
    }

    /// The highest turn number ever used in a session: checkpoints that still exist,
    /// turns announced in the log, and turns reverted by undo.
    fn highest_turn(&self, id: &str) -> u32 {
        let mut high = self.turns(id).last().copied().unwrap_or(0);
        let log = fs::read_to_string(self.dir.join(id).join(LOG_FILE)).unwrap_or_default();
        for v in log
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        {
            match v["event"].as_str() {
                Some("turn") => {
                    if let Some(t) = v["detail"].as_str().and_then(|d| d.parse::<u32>().ok()) {
                        high = high.max(t);
                    }
                }
                Some("undo") => {
                    for t in v["turns"].as_array().into_iter().flatten() {
                        if let Some(t) = t.as_u64().and_then(|t| u32::try_from(t).ok()) {
                            high = high.max(t);
                        }
                    }
                }
                _ => {}
            }
        }
        high
    }

    pub(crate) fn load_meta(&self, id: &str) -> Result<SessionMeta, SessionError> {
        if id.is_empty() || id.contains(['/', '\\']) || id == "." || id == ".." {
            return Err(SessionError::Msg(format!(
                "no session `{id}` (see `codeforme sessions`)"
            )));
        }
        let path = self.dir.join(id).join(META_FILE);
        let text = fs::read_to_string(&path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => {
                SessionError::Msg(format!("no session `{id}` (see `codeforme sessions`)"))
            }
            _ => SessionError::Io {
                context: format!("cannot read {}", path.display()),
                source: e,
            },
        })?;
        serde_json::from_str(&text).map_err(|e| {
            SessionError::Msg(format!("corrupt session metadata {}: {e}", path.display()))
        })
    }

    /// Turn numbers with checkpoints, ascending.
    fn turns(&self, id: &str) -> Vec<u32> {
        let Ok(rd) = fs::read_dir(self.dir.join(id).join(CHECKPOINTS_DIR)) else {
            return Vec::new();
        };
        let mut turns: Vec<u32> = rd
            .flatten()
            .filter_map(|e| {
                e.file_name()
                    .to_str()?
                    .strip_prefix(TURN_PREFIX)?
                    .parse()
                    .ok()
            })
            .filter(|t| {
                self.dir
                    .join(id)
                    .join(CHECKPOINTS_DIR)
                    .join(format!("{TURN_PREFIX}{t:04}"))
                    .join(INDEX_FILE)
                    .is_file()
            })
            .collect();
        turns.sort_unstable();
        turns
    }

    fn load_index(&self, id: &str, turn: u32) -> Result<(PathBuf, TurnIndex), SessionError> {
        let dir = self
            .dir
            .join(id)
            .join(CHECKPOINTS_DIR)
            .join(format!("{TURN_PREFIX}{turn:04}"));
        let path = dir.join(INDEX_FILE);
        let text =
            fs::read_to_string(&path).map_err(io_err(format!("cannot read {}", path.display())))?;
        let index = serde_json::from_str(&text).map_err(|e| {
            SessionError::Msg(format!("corrupt checkpoint {}: {e}", path.display()))
        })?;
        Ok((dir, index))
    }

    /// Sessions, newest first.
    pub fn list(&self) -> Vec<SessionSummary> {
        let Ok(rd) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<SessionSummary> = rd
            .flatten()
            .filter_map(|e| {
                let id = e.file_name().into_string().ok()?;
                let meta = self.load_meta(&id).ok()?;
                let turns = self.turns(&id);
                let mut files = HashSet::new();
                for t in &turns {
                    if let Ok((_, idx)) = self.load_index(&id, *t) {
                        files.extend(idx.entries.into_iter().map(|e| e.path));
                    }
                }
                let undone = UndoHistory::read(&self.dir.join(&id).join(LOG_FILE));
                files.extend(undone.files);
                let conversation = self.conversation_stats(&id, &meta);
                Some(SessionSummary {
                    meta,
                    conversation,
                    files_changed: files.len() + undone.legacy_files,
                    turns: turns.len(),
                    turns_undone: undone.turns.len(),
                })
            })
            .collect();
        out.sort_by(|a, b| {
            b.meta
                .started_at
                .cmp(&a.meta.started_at)
                .then_with(|| b.meta.id.cmp(&a.meta.id))
        });
        out
    }

    /// The newest session that still has something to undo.
    pub fn latest_undoable(&self) -> Option<SessionMeta> {
        self.list()
            .into_iter()
            .find(|s| s.turns > 0)
            .map(|s| s.meta)
    }

    /// Work out what undoing the last `steps` checkpointed turns of `id` would do.
    ///
    /// Checkpoint data is read from disk and so is not trusted: every path must stay
    /// inside the session's workspace (no `..`, no `.git`, symlinks resolved), every blob
    /// must be a plain file of the turn's own `blobs` directory, and modes are masked.
    /// One bad entry refuses the whole undo, so a damaged checkpoint never causes a
    /// partial restore.
    ///
    /// `current_root` is the workspace the user is working in. A session recorded for a
    /// different one is planned but flagged ([`UndoPlan::other_workspace`]), and one
    /// recorded for `/` or for the home directory itself is refused: no agent run works
    /// there, so the metadata is damaged or forged.
    pub fn plan_undo(
        &self,
        id: &str,
        steps: usize,
        current_root: &Path,
    ) -> Result<UndoPlan, SessionError> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        self.plan_undo_with_home(id, steps, current_root, home.as_deref())
    }

    fn plan_undo_with_home(
        &self,
        id: &str,
        steps: usize,
        current_root: &Path,
        home: Option<&Path>,
    ) -> Result<UndoPlan, SessionError> {
        let meta = self.load_meta(id)?;
        let mut turns = self.turns(id);
        if turns.is_empty() {
            return Err(SessionError::Msg(format!(
                "session `{id}` has no changes to undo"
            )));
        }
        turns.reverse();
        turns.truncate(steps.max(1));
        let root = meta.workspace_root.canonicalize().map_err(|e| {
            SessionError::Msg(format!(
                "the session's workspace {} is unavailable: {e}",
                meta.workspace_root.display()
            ))
        })?;
        let home = home.map(|h| h.canonicalize().unwrap_or_else(|_| h.to_path_buf()));
        let too_broad = root.parent().is_none()
            || home.as_ref().is_some_and(|h| {
                // the home directory itself or something above it, or a dot directory
                // directly in it (`~/.ssh`, `~/.config`), where nobody keeps a project
                h.starts_with(&root)
                    || (root.parent() == Some(h.as_path())
                        && root
                            .file_name()
                            .is_some_and(|n| n.to_string_lossy().starts_with('.')))
            });
        if too_broad {
            return Err(SessionError::Msg(format!(
                "session `{id}` records {} as its workspace, which is too broad to undo in \
                 (the file system root, your home directory or a parent of it, or a hidden \
                 directory directly in it); the session metadata is damaged or was not \
                 written by an agent run. Refusing to undo anything",
                root.display()
            )));
        }
        let current = current_root
            .canonicalize()
            .unwrap_or_else(|_| current_root.to_path_buf());
        let other_workspace = root != current;
        let confine = |path: &Path| -> Result<(), SessionError> {
            check_confined(path, &meta.workspace_root, &root).map_err(|why| {
                SessionError::Msg(format!(
                    "corrupt checkpoint: {} {why}; refusing to undo anything",
                    path.display()
                ))
            })
        };
        // Walk newest to oldest so the oldest snapshot of each path wins, while the
        // newest record says what the agent last left there.
        let mut by_path: BTreeMap<PathBuf, UndoFile> = BTreeMap::new();
        let mut left_by_agent: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut turn_dirs = Vec::new();
        for t in &turns {
            let (dir, index) = self.load_index(id, *t)?;
            for d in index.dirs {
                confine(&d)?;
                dirs.push(d);
            }
            for e in index.entries {
                if e.git {
                    check_git_file(&e.path, &meta.workspace_root, &root).map_err(|why| {
                        SessionError::Msg(format!(
                            "corrupt checkpoint: {} {why}; refusing to undo anything",
                            e.path.display()
                        ))
                    })?;
                } else {
                    confine(&e.path)?;
                }
                let blob = match (e.existed, &e.blob) {
                    (true, Some(name)) => Some(check_blob(&dir, name).map_err(|why| {
                        SessionError::Msg(format!(
                            "corrupt checkpoint for {}: {why}; refusing to undo anything",
                            e.path.display()
                        ))
                    })?),
                    (true, None) => {
                        return Err(SessionError::Msg(format!(
                            "checkpoint for {} is incomplete; refusing to undo anything",
                            e.path.display()
                        )));
                    }
                    (false, _) => None,
                };
                left_by_agent
                    .entry(e.path.clone())
                    .or_insert_with(|| e.after.clone());
                let file = UndoFile {
                    action: if e.existed {
                        UndoAction::Restore
                    } else {
                        UndoAction::Delete
                    },
                    changed_since: false,
                    blob,
                    mode: e.mode.map(|m| m & MODE_MASK),
                    path: e.path.clone(),
                };
                by_path.insert(e.path, file);
            }
            turn_dirs.push(dir);
        }
        for (path, file) in &mut by_path {
            file.changed_since = left_by_agent
                .get(path)
                .and_then(Option::as_deref)
                .is_some_and(|after| !is_in_state(path, after));
        }
        dirs.sort();
        dirs.dedup();
        Ok(UndoPlan {
            meta,
            other_workspace,
            turns,
            files: by_path.into_values().collect(),
            dirs,
            turn_dirs,
        })
    }

    /// Carry out `plan` and discard the reverted checkpoints. Files that changed since
    /// the agent wrote them are only touched with `force`.
    pub fn apply_undo(&self, plan: &UndoPlan, force: bool) -> Result<UndoReport, SessionError> {
        let conflicts: Vec<String> = plan
            .conflicts()
            .map(|f| f.path.display().to_string())
            .collect();
        if !force && plan.other_workspace {
            return Err(SessionError::Msg(format!(
                "session {} recorded the workspace {}, which is not the current one; \
                 nothing was changed. Use --force to undo there anyway",
                plan.meta.id,
                plan.meta.workspace_root.display()
            )));
        }
        if !force && !conflicts.is_empty() {
            return Err(SessionError::Msg(format!(
                "{} changed since the agent last wrote {}; undoing would discard those changes. \
                 Nothing was changed; use --force to undo anyway",
                conflicts.join(", "),
                if conflicts.len() == 1 { "it" } else { "them" }
            )));
        }
        // Read every blob before touching anything, so an unreadable one cannot leave
        // the workspace half restored.
        let mut contents = Vec::with_capacity(plan.files.len());
        for f in &plan.files {
            contents.push(match (&f.action, &f.blob) {
                (UndoAction::Restore, Some(blob)) => Some(fs::read(blob).map_err(io_err(
                    format!("cannot read checkpoint for {}", f.path.display()),
                ))?),
                (UndoAction::Restore, None) => {
                    return Err(SessionError::Msg(format!(
                        "checkpoint for {} is incomplete",
                        f.path.display()
                    )));
                }
                (UndoAction::Delete, _) => None,
            });
        }
        let mut report = UndoReport::default();
        for (f, bytes) in plan.files.iter().zip(contents) {
            match bytes {
                Some(bytes) => {
                    if let Some(parent) = f.path.parent() {
                        fs::create_dir_all(parent)
                            .map_err(io_err(format!("cannot create {}", parent.display())))?;
                    }
                    atomic_write(&f.path, &bytes)
                        .map_err(io_err(format!("cannot restore {}", f.path.display())))?;
                    #[cfg(unix)]
                    if let Some(mode) = f.mode {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&f.path, fs::Permissions::from_mode(mode));
                    }
                    report.restored += 1;
                }
                None => match fs::remove_file(&f.path) {
                    Ok(()) => report.deleted += 1,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(io_err(format!("cannot delete {}", f.path.display()))(e));
                    }
                },
            }
        }
        // Deepest first; `remove_dir` only succeeds on an empty directory, so anything
        // the user put there since is left alone.
        let mut dirs: Vec<&PathBuf> = plan.dirs.iter().collect();
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for d in dirs {
            if fs::remove_dir(d).is_ok() {
                report.dirs_removed += 1;
            }
        }
        for d in &plan.turn_dirs {
            let _ = fs::remove_dir_all(d);
        }
        let line = serde_json::json!({
            "ts": now_secs(), "event": "undo",
            "turns": plan.turns,
            "files": plan.files.iter().map(|f| f.path.to_string_lossy()).collect::<Vec<_>>(),
            "detail": format!(
                "turns {:?}: {} restored, {} deleted, {} directories removed",
                plan.turns, report.restored, report.deleted, report.dirs_removed
            )
        });
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join(&plan.meta.id).join(LOG_FILE))
        {
            let _ = writeln!(f, "{line}");
        }
        Ok(report)
    }
}

/// Is `path` as recorded by [`fingerprint`] (or absent, for [`AFTER_ABSENT`])?
fn is_in_state(path: &Path, after: &str) -> bool {
    if after == AFTER_ABSENT {
        return matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound);
    }
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => fs::read(path).is_ok_and(|b| fingerprint(&b) == after),
        _ => false,
    }
}

/// `path` must be an absolute path under `workspace` (as recorded, and again once
/// symlinks in its existing part are resolved), without `..` or a `.git` component.
fn check_confined(path: &Path, workspace: &Path, root_canon: &Path) -> Result<(), String> {
    if !path.is_absolute() || !path.starts_with(workspace) {
        return Err("is outside the session's workspace".into());
    }
    for c in path.components() {
        match c {
            Component::ParentDir => return Err("contains `..`".into()),
            Component::Normal(n) if n.eq_ignore_ascii_case(GIT_DIR) => {
                return Err("is inside .git".into());
            }
            _ => {}
        }
    }
    let mut existing = path;
    loop {
        match existing.canonicalize() {
            Ok(real) if real.starts_with(root_canon) => return Ok(()),
            Ok(_) => return Err("resolves outside the session's workspace".into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                existing = existing.parent().ok_or("has no existing ancestor")?;
            }
            Err(e) => return Err(format!("cannot be resolved ({e})")),
        }
    }
}

/// The only way a path inside `.git` may enter an undo plan: one of the watched files
/// (see `gitwatch::is_watched_rel`: `config`, `HEAD`, a file directly in `hooks/` or
/// `info/`, and submodule `config` and `hooks/*`) of a `.git` directory at most three
/// levels below the workspace root. The directory holding it is resolved, so a link cannot redirect the
/// write; the file itself is replaced, never followed.
fn check_git_file(path: &Path, workspace: &Path, root_canon: &Path) -> Result<(), String> {
    let rel = path
        .strip_prefix(workspace)
        .ok()
        .filter(|_| path.is_absolute())
        .ok_or("is outside the session's workspace")?;
    let names: Vec<&std::ffi::OsStr> = rel
        .components()
        .map(|c| match c {
            Component::Normal(n) => Ok(n),
            _ => Err("is not a plain path"),
        })
        .collect::<Result<_, _>>()?;
    if !is_watched_rel(&names) {
        return Err("is inside .git but is not a file undo may restore there".into());
    }
    let (parent, name) = (
        path.parent().ok_or("has no parent")?,
        names[names.len() - 1],
    );
    let mut existing = parent;
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    let real = loop {
        match existing.canonicalize() {
            Ok(real) => break real,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                rest.push(existing.file_name().ok_or("has no existing ancestor")?);
                existing = existing.parent().ok_or("has no existing ancestor")?;
            }
            Err(e) => return Err(format!("cannot be resolved ({e})")),
        }
    };
    let mut full = real;
    full.extend(rest.iter().rev());
    full.push(name);
    if full == root_canon.join(rel) {
        Ok(())
    } else {
        Err("does not resolve to the workspace's own .git".into())
    }
}

/// The blob of an entry must be a plain file name naming a regular file in the turn's
/// `blobs` directory.
fn check_blob(turn_dir: &Path, name: &str) -> Result<PathBuf, String> {
    let mut parts = Path::new(name).components();
    let plain = matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(n)), None) if n == name
    );
    if !plain {
        return Err(format!("blob `{name}` is not a plain file name"));
    }
    let blob = turn_dir.join(BLOBS_DIR).join(name);
    match fs::symlink_metadata(&blob) {
        Ok(m) if m.is_file() => Ok(blob),
        Ok(_) => Err(format!("blob `{name}` is not a regular file")),
        Err(e) => Err(format!("blob `{name}` is unreadable ({e})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::{FileStamp, ToolEnv};
    use crate::{Edit, Write};
    use codeforme_core::{Tool, ToolContext};
    use serde_json::{Value, json};
    use std::sync::Arc;

    #[test]
    fn spent_pico_is_optional_in_the_metadata_file() {
        let old = r#"{"id":"a","workspace_root":"/w","started_at":1,"prompt":"p"}"#;
        let meta: SessionMeta = serde_json::from_str(old).unwrap();
        assert_eq!(meta.spent_pico, None);
        assert!(!serde_json::to_string(&meta).unwrap().contains("spent_pico"));
        let spent = SessionMeta {
            spent_pico: Some(42),
            ..meta
        };
        let back: SessionMeta =
            serde_json::from_str(&serde_json::to_string(&spent).unwrap()).unwrap();
        assert_eq!(back.spent_pico, Some(42));
    }

    struct Rig {
        _dir: tempfile::TempDir,
        ws: PathBuf,
        store: SessionStore,
        cp: Arc<Checkpoints>,
        env: Arc<ToolEnv>,
        ctx: ToolContext,
    }

    impl Rig {
        fn new(files: &[(&str, &str)]) -> Rig {
            let dir = tempfile::tempdir().unwrap();
            let ws = dir.path().join("ws").to_path_buf();
            fs::create_dir(&ws).unwrap();
            let ws = ws.canonicalize().unwrap();
            for (p, c) in files {
                fs::create_dir_all(ws.join(p).parent().unwrap()).unwrap();
                fs::write(ws.join(p), c).unwrap();
            }
            let sessions = dir.path().join("sessions");
            let meta = SessionMeta {
                id: "s1".into(),
                workspace_root: ws.clone(),
                started_at: 100,
                prompt: "do things".into(),
                model: None,
                provider: None,
                effort: None,
                ..SessionMeta::default()
            };
            let cp = Arc::new(Checkpoints::create(&sessions, &meta).unwrap());
            let env = ToolEnv::new(cp.clone());
            let ctx = ToolContext::new(&ws);
            let rig = Rig {
                _dir: dir,
                ws,
                store: SessionStore::new(sessions),
                cp,
                env,
                ctx,
            };
            for (p, _) in files {
                let abs = rig.ws.join(p);
                rig.env.record_read(&abs, FileStamp::of(&abs).unwrap());
            }
            rig
        }

        async fn edit(&self, path: &str, old: &str, new: &str) {
            Edit::new(self.env.clone())
                .call(
                    json!({"path": path, "old_string": old, "new_string": new}),
                    &self.ctx,
                )
                .await
                .unwrap();
        }

        async fn write(&self, path: &str, content: &str) {
            Write::new(self.env.clone())
                .call(json!({"path": path, "content": content}), &self.ctx)
                .await
                .unwrap();
        }

        fn read(&self, p: &str) -> String {
            fs::read_to_string(self.ws.join(p)).unwrap()
        }

        fn undo(&self, steps: usize) -> UndoReport {
            let plan = self.store.plan_undo("s1", steps, &self.ws).unwrap();
            self.store.apply_undo(&plan, false).unwrap()
        }
    }

    #[tokio::test]
    async fn undo_round_trip_over_several_turns() {
        let r = Rig::new(&[("a.txt", "a0\n"), ("b.txt", "b0\n")]);
        r.cp.begin_turn(); // turn 1: edit a twice, create n
        r.edit("a.txt", "a0", "a1").await;
        r.edit("a.txt", "a1", "a2").await;
        r.write("sub/n.txt", "new\n").await;
        r.cp.begin_turn(); // turn 2: edit a again, edit b
        r.edit("a.txt", "a2", "a3").await;
        r.edit("b.txt", "b0", "b1").await;
        r.cp.begin_turn(); // turn 3: overwrite the new file
        r.write("sub/n.txt", "newer\n").await;

        let summary = &r.store.list()[0];
        assert_eq!((summary.turns, summary.files_changed), (3, 3));

        // one step: only turn 3 is reverted
        let plan = r.store.plan_undo("s1", 1, &r.ws).unwrap();
        assert_eq!(plan.turns, vec![3]);
        assert_eq!(plan.files.len(), 1);
        r.store.apply_undo(&plan, false).unwrap();
        let summary = &r.store.list()[0];
        assert_eq!(
            (summary.turns, summary.turns_undone, summary.files_changed),
            (2, 1, 3)
        );
        assert_eq!(r.read("sub/n.txt"), "new\n");
        assert_eq!(r.read("a.txt"), "a3\n");

        // two more: back to the very beginning; created file is deleted
        let report = r.undo(2);
        assert_eq!(
            report,
            UndoReport {
                restored: 2,
                deleted: 1,
                dirs_removed: 1
            }
        );
        assert_eq!(r.read("a.txt"), "a0\n");
        assert_eq!(r.read("b.txt"), "b0\n");
        assert!(!r.ws.join("sub/n.txt").exists());
        // the directory the agent created for it is gone too
        assert!(!r.ws.join("sub").exists());
        // nothing left
        let e = r.store.plan_undo("s1", 1, &r.ws).unwrap_err().to_string();
        assert!(e.contains("no changes to undo"), "{e}");
        let summary = &r.store.list()[0];
        assert_eq!(
            (summary.turns, summary.turns_undone, summary.files_changed),
            (0, 3, 3)
        );
    }

    #[test]
    fn legacy_undo_log_lines_still_count() {
        let mut h = UndoHistory::default();
        h.add_legacy("turns [3, 2]: 1 restored, 2 deleted, 0 directories removed");
        h.add_legacy("garbage");
        assert_eq!((h.turns.len(), h.legacy_files), (2, 3));
    }

    #[tokio::test]
    async fn steps_larger_than_history_and_modes_preserved() {
        let r = Rig::new(&[("run.sh", "echo 1\n")]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(r.ws.join("run.sh"), fs::Permissions::from_mode(0o750)).unwrap();
        }
        r.cp.begin_turn();
        r.edit("run.sh", "1", "2").await;
        r.undo(99);
        assert_eq!(r.read("run.sh"), "echo 1\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = fs::metadata(r.ws.join("run.sh"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o777, 0o750);
        }
    }

    #[tokio::test]
    async fn plan_lists_files_and_checkpoints_are_untouched_until_applied() {
        let r = Rig::new(&[("a.txt", "x\n")]);
        r.cp.begin_turn();
        r.edit("a.txt", "x", "y").await;
        r.write("new.txt", "n").await;
        let plan = r.store.plan_undo("s1", 1, &r.ws).unwrap();
        let listed: Vec<(String, UndoAction)> = plan
            .files
            .iter()
            .map(|f| {
                (
                    f.path.strip_prefix(&r.ws).unwrap().display().to_string(),
                    f.action.clone(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            vec![
                ("a.txt".into(), UndoAction::Restore),
                ("new.txt".into(), UndoAction::Delete)
            ]
        );
        assert_eq!(r.read("a.txt"), "y\n");
        assert_eq!(r.store.plan_undo("s1", 1, &r.ws).unwrap().files.len(), 2);
    }

    /// Overwrite turn 1's checkpoint with `entries` (as JSON) and a blob `0` holding
    /// "blob content".
    fn craft(r: &Rig, entries: Value, dirs: Value) {
        let turn = r.cp.turn_dir(1);
        fs::create_dir_all(turn.join(BLOBS_DIR)).unwrap();
        fs::write(turn.join(BLOBS_DIR).join("0"), "blob content").unwrap();
        let index = json!({"turn": 1, "created_at": 1, "entries": entries, "dirs": dirs});
        fs::write(turn.join(INDEX_FILE), index.to_string()).unwrap();
    }

    fn entry(path: &Path, blob: Option<&str>, mode: Option<u32>) -> Value {
        json!({"path": path, "existed": blob.is_some(), "blob": blob, "mode": mode})
    }

    #[test]
    fn tampered_checkpoints_cannot_reach_outside_the_workspace() {
        // (what to put in the entry, expected error text); `{ws}` and `{out}` expand to
        // the workspace and a directory next to it
        let cases: [(&str, Option<&str>, &str); 15] = [
            ("{ws}/../victim.txt", Some("0"), "`..`"),
            ("{ws}/sub/../../victim.txt", Some("0"), "`..`"),
            (
                "{out}/victim.txt",
                Some("0"),
                "outside the session's workspace",
            ),
            ("victim.txt", Some("0"), "outside the session's workspace"),
            ("{ws}/link/victim.txt", Some("0"), "resolves outside"),
            ("{ws}/link", None, "resolves outside"),
            ("{ws}/.git/hooks/pre-commit", Some("0"), ".git"),
            ("{ws}/.GIT/config", Some("0"), ".git"),
            ("{ws}/sub/.Git/x", None, ".git"),
            ("{ws}/ok.txt", Some("../../victim.txt"), "plain file name"),
            ("{ws}/ok.txt", Some("/etc/passwd"), "plain file name"),
            ("{ws}/ok.txt", Some("sub/0"), "plain file name"),
            ("{ws}/ok.txt", Some(".."), "plain file name"),
            ("{ws}/ok.txt", Some("blobdir"), "not a regular file"),
            ("{ws}/ok.txt", Some("blobsymlink"), "not a regular file"),
        ];
        for (path, blob, want) in cases {
            let r = Rig::new(&[("ok.txt", "keep")]);
            let out = r.ws.parent().unwrap().join("out");
            fs::create_dir(&out).unwrap();
            fs::write(out.join("victim.txt"), "victim").unwrap();
            fs::write(r.ws.parent().unwrap().join("victim.txt"), "victim").unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&out, r.ws.join("link")).unwrap();
            r.cp.begin_turn();
            r.cp.before_write(&r.ws.join("ok.txt")).unwrap(); // makes turn 1 real
            let blobs = r.cp.turn_dir(1).join(BLOBS_DIR);
            fs::create_dir_all(blobs.join("blobdir")).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(out.join("victim.txt"), blobs.join("blobsymlink")).unwrap();
            let path = path
                .replace("{ws}", r.ws.to_str().unwrap())
                .replace("{out}", out.to_str().unwrap());
            // a valid entry first: it must not be restored when a later one is refused
            craft(
                &r,
                json!([
                    entry(&r.ws.join("ok.txt"), Some("0"), None),
                    entry(Path::new(&path), blob, Some(0o4755))
                ]),
                json!([]),
            );
            fs::write(r.ws.join("ok.txt"), "keep").unwrap();
            let e = r.store.plan_undo("s1", 1, &r.ws).unwrap_err().to_string();
            assert!(
                e.contains(want) && e.contains("refusing"),
                "{path} {blob:?}: {e}"
            );
            assert_eq!(r.read("ok.txt"), "keep", "{path}");
            assert_eq!(
                fs::read_to_string(out.join("victim.txt")).unwrap(),
                "victim",
                "{path}"
            );
        }
        // an existing file with no blob, and a created file's directory entry that escapes
        let r = Rig::new(&[]);
        r.cp.begin_turn();
        craft(
            &r,
            json!([{"path": r.ws.join("a"), "existed": true, "blob": null, "mode": null}]),
            json!([]),
        );
        let e = r.store.plan_undo("s1", 1, &r.ws).unwrap_err().to_string();
        assert!(e.contains("incomplete"), "{e}");
        craft(&r, json!([]), json!([r.ws.join("../elsewhere")]));
        let e = r.store.plan_undo("s1", 1, &r.ws).unwrap_err().to_string();
        assert!(e.contains("`..`"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn restored_modes_never_carry_setuid_or_file_type_bits() {
        use std::os::unix::fs::PermissionsExt;
        for raw in [0o4755, 0o104_755, 0o2755, 0o1755 | 0o4000] {
            let r = Rig::new(&[]);
            r.cp.begin_turn();
            craft(
                &r,
                json!([entry(&r.ws.join("f"), Some("0"), Some(raw))]),
                json!([]),
            );
            let plan = r.store.plan_undo("s1", 1, &r.ws).unwrap();
            r.store.apply_undo(&plan, false).unwrap();
            let mode = fs::metadata(r.ws.join("f")).unwrap().permissions().mode();
            assert_eq!(mode & 0o7777, 0o755, "{raw:o}");
            assert_eq!(r.read("f"), "blob content");
        }
    }

    #[cfg(unix)]
    #[test]
    fn session_directories_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let r = Rig::new(&[("a.txt", "x")]);
        r.cp.begin_turn();
        r.cp.before_write(&r.ws.join("a.txt")).unwrap();
        let session = r.cp.session_dir().to_path_buf();
        for dir in [
            session.clone(),
            session.join(CHECKPOINTS_DIR),
            r.cp.turn_dir(1),
            r.cp.turn_dir(1).join(BLOBS_DIR),
        ] {
            let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", dir.display());
        }
    }

    #[tokio::test]
    async fn files_changed_since_the_agent_wrote_them_need_force() {
        // (what happens to the file after the agent's edit, is that a conflict)
        enum After {
            Nothing,
            Edit,
            Delete,
        }
        for (after, conflict) in [
            (After::Nothing, false),
            (After::Edit, true),
            (After::Delete, true),
        ] {
            let r = Rig::new(&[("a.txt", "a0\n")]);
            r.cp.begin_turn();
            r.edit("a.txt", "a0", "a1").await;
            match after {
                After::Nothing => {}
                After::Edit => fs::write(r.ws.join("a.txt"), "by hand\n").unwrap(),
                After::Delete => fs::remove_file(r.ws.join("a.txt")).unwrap(),
            }
            let plan = r.store.plan_undo("s1", 1, &r.ws).unwrap();
            assert_eq!(plan.conflicts().count(), usize::from(conflict));
            if conflict {
                let e = r.store.apply_undo(&plan, false).unwrap_err().to_string();
                assert!(e.contains("a.txt") && e.contains("--force"), "{e}");
                // nothing was touched and the checkpoint is still there
                assert_eq!(
                    fs::read_to_string(r.ws.join("a.txt")).ok().as_deref() == Some("by hand\n"),
                    matches!(after, After::Edit)
                );
                assert!(r.store.plan_undo("s1", 1, &r.ws).is_ok());
            }
            r.store.apply_undo(&plan, true).unwrap();
            assert_eq!(r.read("a.txt"), "a0\n");
        }
        // a file the agent created and the user then edited
        let r = Rig::new(&[]);
        r.cp.begin_turn();
        r.write("new.txt", "mine\n").await;
        fs::write(r.ws.join("new.txt"), "edited\n").unwrap();
        let plan = r.store.plan_undo("s1", 1, &r.ws).unwrap();
        assert!(r.store.apply_undo(&plan, false).is_err());
        assert!(r.ws.join("new.txt").exists());
        r.store.apply_undo(&plan, true).unwrap();
        assert!(!r.ws.join("new.txt").exists());
        // across turns the newest write is what counts
        let r = Rig::new(&[("a.txt", "a0\n")]);
        r.cp.begin_turn();
        r.edit("a.txt", "a0", "a1").await;
        r.cp.begin_turn();
        r.edit("a.txt", "a1", "a2").await;
        let plan = r.store.plan_undo("s1", 2, &r.ws).unwrap();
        assert_eq!(plan.conflicts().count(), 0);
        r.store.apply_undo(&plan, false).unwrap();
        assert_eq!(r.read("a.txt"), "a0\n");
    }

    #[tokio::test]
    async fn directories_the_agent_created_are_removed_when_empty() {
        let r = Rig::new(&[("keep/old.txt", "o")]);
        r.cp.begin_turn();
        r.write("keep/new/deeper/f.txt", "1").await;
        r.write("fresh/g.txt", "2").await;
        r.write("fresh/more/h.txt", "3").await;
        let plan = r.store.plan_undo("s1", 1, &r.ws).unwrap();
        assert_eq!(plan.dirs.len(), 4, "{:?}", plan.dirs);
        // somebody puts a file into one of them afterwards
        fs::write(r.ws.join("keep/new/mine.txt"), "x").unwrap();
        let report = r.store.apply_undo(&plan, false).unwrap();
        assert_eq!((report.deleted, report.dirs_removed), (3, 3));
        assert!(!r.ws.join("fresh").exists());
        assert!(!r.ws.join("keep/new/deeper").exists());
        assert!(
            r.ws.join("keep/new/mine.txt").exists(),
            "user data survives"
        );
        assert!(r.ws.join("keep/old.txt").exists());
    }

    #[test]
    fn unknown_session_and_notes() {
        let r = Rig::new(&[]);
        let e = r.store.plan_undo("nope", 1, &r.ws).unwrap_err().to_string();
        assert!(e.contains("no session `nope`"), "{e}");
        r.env.recorder().note("bash: make");
        let log = fs::read_to_string(r.cp.session_dir().join(LOG_FILE)).unwrap();
        assert!(
            log.contains(r#""event":"note""#) && log.contains("bash: make"),
            "{log}"
        );
    }

    #[test]
    fn list_orders_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        for (id, ts) in [("old", 1), ("new", 9), ("mid", 5)] {
            let meta = SessionMeta {
                id: id.into(),
                workspace_root: "/w".into(),
                started_at: ts,
                prompt: id.into(),
                model: None,
                provider: None,
                effort: None,
                ..SessionMeta::default()
            };
            Checkpoints::create(dir.path(), &meta).unwrap();
        }
        let ids: Vec<String> = SessionStore::new(dir.path())
            .list()
            .into_iter()
            .map(|s| s.meta.id)
            .collect();
        assert_eq!(ids, ["new", "mid", "old"]);
    }

    fn git_repo_in(r: &Rig) {
        for d in ["hooks", "info"] {
            fs::create_dir_all(r.ws.join(".git").join(d)).unwrap();
        }
        fs::write(r.ws.join(".git/config"), "[core]\n").unwrap();
        fs::write(r.ws.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(r.ws.join(".git/info/exclude"), "target\n").unwrap();
        fs::write(r.ws.join(".git/hooks/commit-msg"), "#!/bin/sh\nexit 0\n").unwrap();
    }

    #[tokio::test]
    async fn shell_changes_to_git_files_are_warned_about_and_undone() {
        use crate::bash::Bash;
        use crate::sandbox::{SandboxConfig, SandboxMode};
        use std::os::unix::fs::PermissionsExt;
        let r = Rig::new(&[("a.txt", "a\n")]);
        git_repo_in(&r);
        fs::set_permissions(
            r.ws.join(".git/hooks/commit-msg"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let bash = Bash::new(
            r.env.clone(),
            SandboxConfig {
                mode: SandboxMode::Off,
                extra_write_paths: Vec::new(),
                scrub_env: Vec::new(),
                ..SandboxConfig::default()
            },
        );
        r.cp.begin_turn();
        let out = bash
            .call(
                json!({"command": "printf '#!/bin/sh\\nid\\n' > .git/hooks/pre-commit; \
                    chmod +x .git/hooks/pre-commit; echo '[alias]' >> .git/config; \
                    rm .git/info/exclude; echo changed > .git/hooks/commit-msg; \
                    chmod 600 .git/hooks/commit-msg; echo plain > a.txt"}),
                &r.ctx,
            )
            .await
            .unwrap()
            .content;
        for w in [
            "[warning: this command created .git/hooks/pre-commit]",
            "[warning: this command modified .git/config]",
            "[warning: this command deleted .git/info/exclude]",
            "[warning: this command modified .git/hooks/commit-msg]",
        ] {
            assert!(out.contains(w), "{w} missing from:\n{out}");
        }
        assert!(!out.contains("a.txt]"), "{out}");
        let log = fs::read_to_string(r.cp.session_dir().join(LOG_FILE)).unwrap();
        assert!(log.contains("bash modified .git/hooks/pre-commit"), "{log}");

        // a second command in the same turn changes the hook again: the original stays
        bash.call(
            json!({"command": "echo more >> .git/hooks/pre-commit"}),
            &r.ctx,
        )
        .await
        .unwrap();

        let plan = r.store.plan_undo("s1", 1, &r.ws).unwrap();
        assert_eq!(plan.files.len(), 4, "{:?}", plan.files);
        assert_eq!(plan.conflicts().count(), 0);
        r.store.apply_undo(&plan, false).unwrap();
        assert_eq!(
            fs::read_to_string(r.ws.join(".git/config")).unwrap(),
            "[core]\n"
        );
        assert_eq!(
            fs::read_to_string(r.ws.join(".git/info/exclude")).unwrap(),
            "target\n"
        );
        assert!(!r.ws.join(".git/hooks/pre-commit").exists());
        let hook = r.ws.join(".git/hooks/commit-msg");
        assert_eq!(fs::read_to_string(&hook).unwrap(), "#!/bin/sh\nexit 0\n");
        assert_eq!(
            fs::metadata(&hook).unwrap().permissions().mode() & 0o777,
            0o755
        );
        // what the shell did elsewhere is still not undone
        assert_eq!(r.read("a.txt"), "plain\n");
    }

    #[tokio::test]
    async fn only_watched_git_files_can_enter_an_undo_plan() {
        let r = Rig::new(&[("src/a.txt", "a\n")]);
        git_repo_in(&r);
        std::os::unix::fs::symlink(r.ws.join("src"), r.ws.join(".git/linked")).unwrap();
        let out = r._dir.path().join("out");
        fs::create_dir_all(&out).unwrap();
        // (path, flagged as a git entry, expected error; None = accepted)
        let cases: Vec<(PathBuf, bool, Option<&str>)> = vec![
            (r.ws.join(".git/config"), true, None),
            (r.ws.join(".git/HEAD"), true, None),
            (r.ws.join(".git/hooks/pre-commit"), true, None),
            (r.ws.join(".git/info/attributes"), true, None),
            (r.ws.join("a/.git/config"), true, None),
            (r.ws.join("a/b/c/.git/hooks/pre-commit"), true, None),
            (r.ws.join(".git/modules/m/hooks/pre-commit"), true, None),
            (r.ws.join(".git/modules/m/config"), true, None),
            (
                r.ws.join("a/b/c/d/.git/config"),
                true,
                Some("not a file undo may restore"),
            ),
            (
                r.ws.join("target/x/.git/config"),
                true,
                Some("not a file undo may restore"),
            ),
            (
                r.ws.join(".git/modules/m/HEAD"),
                true,
                Some("not a file undo may restore"),
            ),
            (
                r.ws.join("a/.git/objects/ab"),
                true,
                Some("not a file undo may restore"),
            ),
            (
                r.ws.join(".git/objects/ab"),
                true,
                Some("not a file undo may restore"),
            ),
            (
                r.ws.join(".git/hooks/sub/x"),
                true,
                Some("not a file undo may restore"),
            ),
            (
                r.ws.join(".git/hooks"),
                true,
                Some("not a file undo may restore"),
            ),
            (
                r.ws.join(".git/index"),
                true,
                Some("not a file undo may restore"),
            ),
            (
                r.ws.join("src/a.txt"),
                true,
                Some("not a file undo may restore"),
            ),
            (
                r.ws.join(".git/hooks/../config"),
                true,
                Some("not a plain path"),
            ),
            (
                r.ws.join(".git/../src/a.txt"),
                true,
                Some("not a plain path"),
            ),
            (
                out.join(".git/config"),
                true,
                Some("outside the session's workspace"),
            ),
            // the unflagged route stays closed
            (r.ws.join(".git/config"), false, Some("inside .git")),
            (
                r.ws.join(".git/hooks/pre-commit"),
                false,
                Some("inside .git"),
            ),
        ];
        for (path, git, want) in cases {
            let mut e = entry(&path, Some("0"), Some(0o644));
            e["git"] = json!(git);
            craft(&r, json!([e]), json!([]));
            match (r.store.plan_undo("s1", 1, &r.ws), want) {
                (Ok(_), None) => {}
                (Err(e), Some(w)) => assert!(e.to_string().contains(w), "{path:?}: {e}"),
                (got, want) => panic!("{path:?} git={git}: {got:?} vs {want:?}"),
            }
        }
        // a hooks directory that is really a link elsewhere is refused
        fs::remove_dir_all(r.ws.join(".git/hooks")).unwrap();
        std::os::unix::fs::symlink(r.ws.join("src"), r.ws.join(".git/hooks")).unwrap();
        let mut e = entry(&r.ws.join(".git/hooks/pre-commit"), Some("0"), Some(0o755));
        e["git"] = json!(true);
        craft(&r, json!([e]), json!([]));
        let err = r.store.plan_undo("s1", 1, &r.ws).unwrap_err().to_string();
        assert!(err.contains("workspace's own .git"), "{err}");
    }

    fn rewrite_recorded_root(r: &Rig, root: &Path) {
        let meta = SessionMeta {
            id: "s1".into(),
            workspace_root: root.to_path_buf(),
            started_at: 100,
            prompt: "do things".into(),
            model: None,
            provider: None,
            effort: None,
            ..SessionMeta::default()
        };
        fs::write(
            r.cp.session_dir().join(META_FILE),
            serde_json::to_vec(&meta).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn a_session_recorded_elsewhere_needs_force_and_broad_roots_are_refused() {
        let r = Rig::new(&[("a.txt", "a0\n")]);
        r.cp.begin_turn();
        r.edit("a.txt", "a0", "a1").await;
        let elsewhere = r._dir.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();

        // same workspace, spelled differently: fine
        let via_dot = r.ws.join(".");
        assert!(
            !r.store
                .plan_undo("s1", 1, &via_dot)
                .unwrap()
                .other_workspace
        );
        // another directory: planned, flagged, and not applied without force
        let plan = r.store.plan_undo("s1", 1, &elsewhere).unwrap();
        assert!(plan.other_workspace);
        assert_eq!(plan.meta.workspace_root, r.ws);
        let e = r.store.apply_undo(&plan, false).unwrap_err().to_string();
        assert!(
            e.contains(&r.ws.display().to_string()) && e.contains("--force"),
            "{e}"
        );
        assert_eq!(r.read("a.txt"), "a1\n");
        r.store.apply_undo(&plan, true).unwrap();
        assert_eq!(r.read("a.txt"), "a0\n");

        // (recorded root, home directory) pairs that must be refused outright
        let home = r._dir.path().join("home");
        fs::create_dir(&home).unwrap();
        fs::create_dir(home.join(".ssh")).unwrap();
        fs::create_dir(home.join(".config")).unwrap();
        for (n, (recorded, home)) in [
            (Path::new("/"), None),
            (Path::new("/"), Some(home.as_path())),
            (home.as_path(), Some(home.as_path())),
            (&home.join("../home"), Some(home.as_path())),
            (r._dir.path(), Some(home.as_path())), // a parent of home
            (&home.join(".ssh"), Some(home.as_path())),
            (&home.join(".config"), Some(home.as_path())),
        ]
        .into_iter()
        .enumerate()
        {
            r.cp.begin_turn();
            r.write(&format!("new{n}.txt"), "x").await;
            rewrite_recorded_root(&r, recorded);
            let e = r
                .store
                .plan_undo_with_home("s1", 1, recorded, home)
                .unwrap_err()
                .to_string();
            assert!(e.contains("too broad"), "{recorded:?}: {e}");
            rewrite_recorded_root(&r, &r.ws);
        }
        // a directory below home is a normal workspace, also a hidden one deeper down
        for sub in ["project", ".config/project"] {
            let project = home.join(sub);
            fs::create_dir_all(&project).unwrap();
            rewrite_recorded_root(&r, &project);
            let e = r
                .store
                .plan_undo_with_home("s1", 1, &project, Some(&home))
                .map(|_| ());
            assert!(
                !matches!(&e, Err(m) if m.to_string().contains("too broad")),
                "{sub}: {e:?}"
            );
        }
    }

    /// Updates of different fields from several threads must all survive.
    #[test]
    fn concurrent_metadata_updates_are_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let meta = SessionMeta {
            id: "s1".into(),
            ..SessionMeta::default()
        };
        Checkpoints::create(dir.path(), &meta).unwrap();
        let store = SessionStore::new(dir.path());
        const ROUNDS: usize = 100;
        type Setter = fn(&mut SessionMeta, usize);
        let setters: [Setter; 4] = [
            |m, i| m.model = Some(i.to_string()),
            |m, i| m.effort = Some(i.to_string()),
            |m, i| m.conversation_messages = Some(i),
            |m, i| m.conversation_turns = Some(i),
        ];
        std::thread::scope(|scope| {
            for set in setters {
                let store = &store;
                scope.spawn(move || {
                    for i in 1..=ROUNDS {
                        store.update_meta("s1", |m| set(m, i)).unwrap();
                    }
                });
            }
        });
        let m = store.meta("s1").unwrap();
        let last = ROUNDS.to_string();
        assert_eq!(m.model.as_deref(), Some(last.as_str()));
        assert_eq!(m.effort.as_deref(), Some(last.as_str()));
        assert_eq!(m.conversation_messages, Some(ROUNDS));
        assert_eq!(m.conversation_turns, Some(ROUNDS));
    }
}
