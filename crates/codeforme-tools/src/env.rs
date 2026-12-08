//! State shared by the tools of one session: what the agent has read, per-path locks
//! that serialize mutations, and the hook that checkpoints files before they change.

use crate::fsutil::atomic_write_with_mode;
use codeforme_core::ToolError;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::UNIX_EPOCH;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// A file as it was before a shell command changed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedFile {
    pub content: Vec<u8>,
    /// Permission bits.
    pub mode: u32,
}

/// Observes mutations. The CLI implements this to checkpoint files for undo.
pub trait Recorder: Send + Sync {
    /// Called with the absolute path right before a tool replaces or creates it.
    fn before_write(&self, path: &Path) -> std::io::Result<()>;
    /// Called after the tool wrote `bytes` to `path`: the state the agent leaves behind.
    fn after_write(&self, _path: &Path, _bytes: &[u8]) {}
    /// Called after the tool deleted `path`.
    fn after_delete(&self, _path: &Path) {}
    /// Called after the tool created the directory `path` (parents before children).
    fn created_dir(&self, _path: &Path) {}
    /// A shell command changed `path`, one of the watched files of the workspace's `.git`
    /// (hooks, config, info, HEAD). `before` is its previous state, `None` when the command
    /// created it; `after` is the content now, `None` when the command deleted it. Lets
    /// the recorder keep `before` so that undo can restore it.
    fn git_file_changed(&self, _path: &Path, _before: Option<&SavedFile>, _after: Option<&[u8]>) {}
    /// Free-form side effect that cannot be undone (e.g. a shell command ran).
    fn note(&self, _event: &str) {}
}

/// Recorder that does nothing.
pub struct NoRecorder;

impl Recorder for NoRecorder {
    fn before_write(&self, _path: &Path) -> std::io::Result<()> {
        Ok(())
    }
}

/// Cheap fingerprint of a file's state: size and modification time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    len: u64,
    mtime_ns: i128,
}

impl FileStamp {
    pub fn from_metadata(meta: &std::fs::Metadata) -> FileStamp {
        let mtime_ns = meta
            .modified()
            .map_or(0, |t| match t.duration_since(UNIX_EPOCH) {
                Ok(d) => d.as_nanos() as i128,
                Err(e) => -(e.duration().as_nanos() as i128),
            });
        FileStamp {
            len: meta.len(),
            mtime_ns,
        }
    }

    pub fn of(path: &Path) -> std::io::Result<FileStamp> {
        std::fs::metadata(path).map(|m| FileStamp::from_metadata(&m))
    }
}

/// Holds the locks of one mutation; released on drop.
pub struct PathGuard {
    _guards: Vec<OwnedMutexGuard<()>>,
}

/// Receives warnings meant for the person at the keyboard (e.g. that a shell command changed
/// `.git`). Without one they go to stderr; a full-screen UI supplies its own.
pub type NoticeSink = Arc<dyn Fn(&str) + Send + Sync>;

pub struct ToolEnv {
    reads: Mutex<HashMap<PathBuf, FileStamp>>,
    /// Files the edit tools wrote this session, for tools that report on what changed.
    written: Mutex<BTreeSet<PathBuf>>,
    /// Weak, so a path's lock disappears once nobody holds or awaits it and the map
    /// cannot grow with every path ever touched.
    locks: Mutex<HashMap<PathBuf, Weak<AsyncMutex<()>>>>,
    recorder: Arc<dyn Recorder>,
    notices: Option<NoticeSink>,
}

impl ToolEnv {
    pub fn new(recorder: Arc<dyn Recorder>) -> Arc<ToolEnv> {
        Self::with_notices(recorder, None)
    }

    /// Like [`ToolEnv::new`], with warnings for the user going to `notices` (stderr when `None`).
    pub fn with_notices(recorder: Arc<dyn Recorder>, notices: Option<NoticeSink>) -> Arc<ToolEnv> {
        Arc::new(ToolEnv {
            reads: Mutex::default(),
            written: Mutex::default(),
            locks: Mutex::default(),
            recorder,
            notices,
        })
    }

    /// Tell the user something that should not wait for the model to relay it.
    pub fn notice(&self, text: &str) {
        match &self.notices {
            Some(sink) => sink(text),
            None => eprintln!("{text}"),
        }
    }

    /// An environment with no checkpointing.
    pub fn detached() -> Arc<ToolEnv> {
        Self::new(Arc::new(NoRecorder))
    }

    pub fn recorder(&self) -> &dyn Recorder {
        self.recorder.as_ref()
    }

    /// How many path locks are currently alive (held or awaited).
    #[cfg(test)]
    fn live_locks(&self) -> usize {
        let mut locks = self.locks.lock().unwrap();
        locks.retain(|_, w| w.strong_count() > 0);
        locks.len()
    }

    /// Remember that the agent has seen `path` in the given state.
    pub fn record_read(&self, path: &Path, stamp: FileStamp) {
        self.reads.lock().unwrap().insert(path.to_path_buf(), stamp);
    }

    /// The files written through [`Self::commit`] so far, in path order.
    pub fn written_files(&self) -> Vec<PathBuf> {
        self.written.lock().unwrap().iter().cloned().collect()
    }

    /// Fail unless the agent has read `path` and it is unchanged since. `shown` is the
    /// name used in the message.
    pub fn check_fresh(&self, path: &Path, shown: &str) -> Result<(), ToolError> {
        let seen = self.reads.lock().unwrap().get(path).copied();
        let Some(seen) = seen else {
            return Err(ToolError::Failed(format!(
                "{shown} has not been read in this session; call read_file on it first"
            )));
        };
        let now = FileStamp::of(path)
            .map_err(|e| ToolError::Failed(format!("cannot stat {shown}: {e}")))?;
        if now != seen {
            return Err(ToolError::Failed(format!(
                "{shown} changed on disk since you last read it; call read_file again before modifying it"
            )));
        }
        Ok(())
    }

    /// Lock all `paths` (sorted, so concurrent multi-file mutations cannot deadlock).
    /// Hold the guard across the read-check-write sequence.
    pub async fn lock(&self, paths: &[PathBuf]) -> PathGuard {
        let sorted: BTreeSet<&PathBuf> = paths.iter().collect();
        let mutexes: Vec<_> = {
            let mut locks = self.locks.lock().unwrap();
            locks.retain(|_, w| w.strong_count() > 0);
            sorted
                .into_iter()
                .map(|p| match locks.get(p).and_then(Weak::upgrade) {
                    Some(m) => m,
                    None => {
                        let m = Arc::new(AsyncMutex::new(()));
                        locks.insert(p.clone(), Arc::downgrade(&m));
                        m
                    }
                })
                .collect()
        };
        let mut guards = Vec::with_capacity(mutexes.len());
        for m in mutexes {
            guards.push(m.lock_owned().await);
        }
        PathGuard { _guards: guards }
    }

    /// Create the missing parent directories of `path`, telling the recorder which ones
    /// are new so that undo can remove them again when they are empty.
    pub fn create_parents(&self, path: &Path, shown: &str) -> Result<(), ToolError> {
        let Some(parent) = path.parent() else {
            return Ok(());
        };
        let mut missing = Vec::new();
        let mut cur = Some(parent);
        while let Some(dir) = cur.filter(|d| !d.exists()) {
            missing.push(dir.to_path_buf());
            cur = dir.parent();
        }
        let made = std::fs::create_dir_all(parent);
        for dir in missing.iter().rev().filter(|d| d.is_dir()) {
            self.recorder.created_dir(dir);
        }
        made.map_err(|e| ToolError::Failed(format!("cannot create directories for {shown}: {e}")))
    }

    /// Checkpoint, delete and tell the recorder.
    pub fn remove(&self, path: &Path, shown: &str) -> Result<(), ToolError> {
        self.recorder
            .before_write(path)
            .map_err(|e| ToolError::Failed(format!("cannot checkpoint {shown}: {e}")))?;
        std::fs::remove_file(path)
            .map_err(|e| ToolError::Failed(format!("cannot delete {shown}: {e}")))?;
        self.recorder.after_delete(path);
        Ok(())
    }

    /// Checkpoint, atomically write and mark as read: the agent knows what it wrote.
    pub fn commit(&self, path: &Path, bytes: &[u8], shown: &str) -> Result<(), ToolError> {
        self.commit_with_mode(path, bytes, shown, None)
    }

    /// [`Self::commit`] giving a file that does not exist yet the permission bits `mode`.
    pub fn commit_with_mode(
        &self,
        path: &Path,
        bytes: &[u8],
        shown: &str,
        mode: Option<u32>,
    ) -> Result<(), ToolError> {
        self.recorder
            .before_write(path)
            .map_err(|e| ToolError::Failed(format!("cannot checkpoint {shown}: {e}")))?;
        atomic_write_with_mode(path, bytes, mode)
            .map_err(|e| ToolError::Failed(format!("cannot write {shown}: {e}")))?;
        self.recorder.after_write(path, bytes);
        self.written.lock().unwrap().insert(path.to_path_buf());
        let stamp = FileStamp::of(path)
            .map_err(|e| ToolError::Failed(format!("cannot stat {shown}: {e}")))?;
        self.record_read(path, stamp);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn stale_read_detection() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        fs::write(&p, "one").unwrap();
        let env = ToolEnv::detached();
        let err = env.check_fresh(&p, "f").unwrap_err().to_string();
        assert!(err.contains("not been read"), "{err}");
        env.record_read(&p, FileStamp::of(&p).unwrap());
        env.check_fresh(&p, "f").unwrap();
        fs::write(&p, "two!").unwrap();
        let err = env.check_fresh(&p, "f").unwrap_err().to_string();
        assert!(
            err.contains("changed on disk") && err.contains("read_file"),
            "{err}"
        );
        // our own write refreshes the stamp
        env.commit(&p, b"three", "f").unwrap();
        env.check_fresh(&p, "f").unwrap();
        assert_eq!(env.written_files(), [p]);
    }

    #[tokio::test]
    async fn the_lock_table_does_not_grow_with_every_path_touched() {
        let env = ToolEnv::detached();
        for i in 0..500 {
            drop(env.lock(&[PathBuf::from(format!("/p/{i}"))]).await);
        }
        // entries of released locks are dropped on the next call
        drop(env.lock(&[PathBuf::from("/last")]).await);
        assert!(
            env.locks.lock().unwrap().len() <= 2,
            "{}",
            env.locks.lock().unwrap().len()
        );
        assert_eq!(env.live_locks(), 0);
        // a held lock stays in the table and is shared by the next caller of that path
        let g = env.lock(&[PathBuf::from("/held")]).await;
        assert_eq!(env.live_locks(), 1);
        let env2 = env.clone();
        let waiter = tokio::spawn(async move { drop(env2.lock(&[PathBuf::from("/held")]).await) });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!waiter.is_finished(), "same path must still be serialized");
        drop(g);
        waiter.await.unwrap();
        assert_eq!(env.live_locks(), 0);
    }

    #[tokio::test]
    async fn locks_serialize_same_path_and_not_others() {
        let env = ToolEnv::detached();
        let a = PathBuf::from("/a");
        let b = PathBuf::from("/b");
        let g = env.lock(std::slice::from_ref(&a)).await;
        // a different path is free while `a` is held
        drop(env.lock(std::slice::from_ref(&b)).await);
        let env2 = env.clone();
        let a2 = a.clone();
        let waiter = tokio::spawn(async move { drop(env2.lock(&[a2]).await) });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        drop(g);
        waiter.await.unwrap();
        // overlapping multi-path requests in opposite order do not deadlock
        let (e1, e2) = (env.clone(), env.clone());
        let (p1, p2) = (vec![a.clone(), b.clone()], vec![b, a]);
        let t1 = tokio::spawn(async move {
            for _ in 0..50 {
                drop(e1.lock(&p1).await);
            }
        });
        let t2 = tokio::spawn(async move {
            for _ in 0..50 {
                drop(e2.lock(&p2).await);
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            t1.await.unwrap();
            t2.await.unwrap();
        })
        .await
        .unwrap();
    }
}
