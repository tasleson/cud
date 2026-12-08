//! Per-session checkpoints for undo, and the session list.
//!
//! Layout under the sessions directory (`$XDG_DATA_HOME/codeforme/sessions` by default):
//!
//! ```text
//! <session-id>/meta.json                       workspace root, start time, prompt
//! <session-id>/log.jsonl                       one JSON event per line (turns, shell runs, undo)
//! <session-id>/checkpoints/<turn>/index.json   files this turn changed, with their old state
//! <session-id>/checkpoints/<turn>/blobs/<n>    old content of each file that existed
//! ```
//!
//! A turn is the batch of tool calls from one model message. The first change to a path
//! within a turn records its previous content (or that it did not exist), so undoing the
//! turn restores that state. The git index is never touched. Shell commands can change
//! files in ways that cannot be captured; they are only noted in `log.jsonl`.

use crate::env::Recorder;
use crate::fsutil::atomic_write;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const META_FILE: &str = "meta.json";
const LOG_FILE: &str = "log.jsonl";
const CHECKPOINTS_DIR: &str = "checkpoints";
const INDEX_FILE: &str = "index.json";
const BLOBS_DIR: &str = "blobs";
const TURN_PREFIX: &str = "turn-";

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

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionMeta {
    pub id: String,
    pub workspace_root: PathBuf,
    /// Unix seconds.
    pub started_at: u64,
    pub prompt: String,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    /// Absolute path.
    path: PathBuf,
    existed: bool,
    /// Blob file name holding the old content, when the file existed.
    blob: Option<String>,
    mode: Option<u32>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TurnIndex {
    turn: u32,
    created_at: u64,
    entries: Vec<Entry>,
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
        fs::create_dir_all(dir.join(CHECKPOINTS_DIR)).map_err(io_err(format!(
            "cannot create session directory {}",
            dir.display()
        )))?;
        let json = serde_json::to_vec_pretty(meta).expect("serializable");
        atomic_write(&dir.join(META_FILE), &json)
            .map_err(io_err("cannot write session metadata"))?;
        Ok(Checkpoints {
            dir,
            state: Mutex::default(),
        })
    }

    pub fn session_dir(&self) -> &Path {
        &self.dir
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

impl Recorder for Checkpoints {
    fn before_write(&self, path: &Path) -> io::Result<()> {
        let mut st = self.state.lock().unwrap();
        if st.turn == 0 {
            // A write before any turn was announced still has to be undoable.
            st.turn = 1;
            st.index.turn = 1;
            st.index.created_at = now_secs();
        }
        if !st.seen.insert(path.to_path_buf()) {
            return Ok(());
        }
        let turn_dir = self.turn_dir(st.turn);
        let blobs = turn_dir.join(BLOBS_DIR);
        fs::create_dir_all(&blobs)?;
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
            },
            Err(e) => return Err(e),
        };
        st.index.entries.push(entry);
        let json = serde_json::to_vec_pretty(&st.index).expect("serializable");
        atomic_write(&turn_dir.join(INDEX_FILE), &json)?;
        let (turn, shown) = (st.turn, path.display().to_string());
        drop(st);
        self.log("checkpoint", &format!("turn {turn}: {shown}"));
        Ok(())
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
    blob: Option<PathBuf>,
    mode: Option<u32>,
}

#[derive(Debug)]
pub struct UndoPlan {
    pub meta: SessionMeta,
    /// Turns that will be reverted, newest first.
    pub turns: Vec<u32>,
    /// Files in path order.
    pub files: Vec<UndoFile>,
    turn_dirs: Vec<PathBuf>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct UndoReport {
    pub restored: usize,
    pub deleted: usize,
}

#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub meta: SessionMeta,
    /// Distinct files with a checkpoint that has not been undone.
    pub files_changed: usize,
    pub turns: usize,
}

pub struct SessionStore {
    dir: PathBuf,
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

    fn load_meta(&self, id: &str) -> Result<SessionMeta, SessionError> {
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
                Some(SessionSummary {
                    meta,
                    files_changed: files.len(),
                    turns: turns.len(),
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
    pub fn plan_undo(&self, id: &str, steps: usize) -> Result<UndoPlan, SessionError> {
        let meta = self.load_meta(id)?;
        let mut turns = self.turns(id);
        if turns.is_empty() {
            return Err(SessionError::Msg(format!(
                "session `{id}` has no changes to undo"
            )));
        }
        turns.reverse();
        turns.truncate(steps.max(1));
        // Walk newest to oldest so the oldest snapshot of each path wins.
        let mut by_path: BTreeMap<PathBuf, UndoFile> = BTreeMap::new();
        let mut turn_dirs = Vec::new();
        for t in &turns {
            let (dir, index) = self.load_index(id, *t)?;
            for e in index.entries {
                if !e.path.starts_with(&meta.workspace_root) {
                    return Err(SessionError::Msg(format!(
                        "checkpoint refers to {} which is outside the session's workspace {}; refusing to touch it",
                        e.path.display(),
                        meta.workspace_root.display()
                    )));
                }
                let file = UndoFile {
                    action: if e.existed {
                        UndoAction::Restore
                    } else {
                        UndoAction::Delete
                    },
                    blob: e.blob.map(|b| dir.join(BLOBS_DIR).join(b)),
                    mode: e.mode,
                    path: e.path.clone(),
                };
                by_path.insert(e.path, file);
            }
            turn_dirs.push(dir);
        }
        Ok(UndoPlan {
            meta,
            turns,
            files: by_path.into_values().collect(),
            turn_dirs,
        })
    }

    /// Carry out `plan` and discard the reverted checkpoints.
    pub fn apply_undo(&self, plan: &UndoPlan) -> Result<UndoReport, SessionError> {
        let mut report = UndoReport::default();
        for f in &plan.files {
            match (&f.action, &f.blob) {
                (UndoAction::Restore, Some(blob)) => {
                    let bytes = fs::read(blob).map_err(io_err(format!(
                        "cannot read checkpoint for {}",
                        f.path.display()
                    )))?;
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
                (UndoAction::Restore, None) => {
                    return Err(SessionError::Msg(format!(
                        "checkpoint for {} is incomplete",
                        f.path.display()
                    )));
                }
                (UndoAction::Delete, _) => match fs::remove_file(&f.path) {
                    Ok(()) => report.deleted += 1,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(io_err(format!("cannot delete {}", f.path.display()))(e));
                    }
                },
            }
        }
        for d in &plan.turn_dirs {
            let _ = fs::remove_dir_all(d);
        }
        let line = serde_json::json!({
            "ts": now_secs(), "event": "undo",
            "detail": format!("turns {:?}: {} restored, {} deleted", plan.turns, report.restored, report.deleted)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::{FileStamp, ToolEnv};
    use crate::{Edit, Write};
    use codeforme_core::{Tool, ToolContext};
    use serde_json::json;
    use std::sync::Arc;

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
            let plan = self.store.plan_undo("s1", steps).unwrap();
            self.store.apply_undo(&plan).unwrap()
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
        let plan = r.store.plan_undo("s1", 1).unwrap();
        assert_eq!(plan.turns, vec![3]);
        assert_eq!(plan.files.len(), 1);
        r.store.apply_undo(&plan).unwrap();
        assert_eq!(r.read("sub/n.txt"), "new\n");
        assert_eq!(r.read("a.txt"), "a3\n");

        // two more: back to the very beginning; created file is deleted
        let report = r.undo(2);
        assert_eq!(
            report,
            UndoReport {
                restored: 2,
                deleted: 1
            }
        );
        assert_eq!(r.read("a.txt"), "a0\n");
        assert_eq!(r.read("b.txt"), "b0\n");
        assert!(!r.ws.join("sub/n.txt").exists());
        // nothing left
        let e = r.store.plan_undo("s1", 1).unwrap_err().to_string();
        assert!(e.contains("no changes to undo"), "{e}");
        assert_eq!(r.store.list()[0].files_changed, 0);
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
        let plan = r.store.plan_undo("s1", 1).unwrap();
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
        assert_eq!(r.store.plan_undo("s1", 1).unwrap().files.len(), 2);
    }

    #[test]
    fn tampered_checkpoints_cannot_reach_outside_the_workspace() {
        let r = Rig::new(&[]);
        r.cp.begin_turn();
        let outside = r.ws.parent().unwrap().join("outside.txt");
        r.cp.before_write(&outside).unwrap();
        let e = r.store.plan_undo("s1", 1).unwrap_err().to_string();
        assert!(e.contains("outside the session's workspace"), "{e}");
    }

    #[test]
    fn unknown_session_and_notes() {
        let r = Rig::new(&[]);
        let e = r.store.plan_undo("nope", 1).unwrap_err().to_string();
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
}
