//! State shared by the tools of one session: what the agent has read, per-path locks
//! that serialize mutations, and the hook that checkpoints files before they change.

use crate::fsutil::atomic_write_with_mode;
use codeforme_core::ToolError;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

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

pub struct ToolEnv {
    reads: Mutex<HashMap<PathBuf, FileStamp>>,
    locks: Mutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>,
    recorder: Arc<dyn Recorder>,
}

impl ToolEnv {
    pub fn new(recorder: Arc<dyn Recorder>) -> Arc<ToolEnv> {
        Arc::new(ToolEnv {
            reads: Mutex::default(),
            locks: Mutex::default(),
            recorder,
        })
    }

    /// An environment with no checkpointing.
    pub fn detached() -> Arc<ToolEnv> {
        Self::new(Arc::new(NoRecorder))
    }

    pub fn recorder(&self) -> &dyn Recorder {
        self.recorder.as_ref()
    }

    /// Remember that the agent has seen `path` in the given state.
    pub fn record_read(&self, path: &Path, stamp: FileStamp) {
        self.reads.lock().unwrap().insert(path.to_path_buf(), stamp);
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
            sorted
                .into_iter()
                .map(|p| locks.entry(p.clone()).or_default().clone())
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
