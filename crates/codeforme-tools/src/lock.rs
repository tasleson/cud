//! One process at a time per session.
//!
//! Two processes appending to the same `conversation.jsonl` would interleave their
//! messages and break the history for good. A process that opens a session holds an
//! exclusive `flock` on `<session>/lock` for as long as it runs. The lock belongs to the
//! open file, so the kernel drops it when the process exits or crashes; there is nothing
//! to clean up and no stale lock to steal.

use crate::session::SessionError;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const LOCK_FILE: &str = "lock";
#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;

/// Exclusive claim on a session; released when dropped.
#[derive(Debug)]
pub struct SessionLock {
    _file: File,
}

impl SessionLock {
    /// Claim the session in `session_dir`. Fails, naming the process that holds it, when
    /// another one has it open.
    pub fn acquire(session_dir: &Path, id: &str) -> Result<SessionLock, SessionError> {
        let path = session_dir.join(LOCK_FILE);
        let io = |context: &str, source| SessionError::Io {
            context: format!("{context} {}", path.display()),
            source,
        };
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(PRIVATE_FILE_MODE);
        }
        let mut file = opts.open(&path).map_err(|e| io("cannot open", e))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let mut text = String::new();
                let _ = file.read_to_string(&mut text);
                let holder = match text.trim().parse::<u32>() {
                    Ok(pid) => format!("pid {pid}"),
                    Err(_) => "another process".to_string(),
                };
                return Err(SessionError::Msg(format!(
                    "session {id} is in use by {holder}; close it first or start a new session"
                )));
            }
            Err(TryLockError::Error(e)) => return Err(io("cannot lock", e)),
        }
        file.set_len(0).map_err(|e| io("cannot write", e))?;
        file.seek(SeekFrom::Start(0))
            .map_err(|e| io("cannot write", e))?;
        write!(file, "{}", std::process::id()).map_err(|e| io("cannot write", e))?;
        file.flush().map_err(|e| io("cannot write", e))?;
        Ok(SessionLock { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_claim_is_refused_with_the_pid_until_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let first = SessionLock::acquire(dir.path(), "s1").unwrap();
        // a separate open file, as another process would have
        let err = SessionLock::acquire(dir.path(), "s1")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("session s1 is in use by pid ")
                && err.contains(&std::process::id().to_string()),
            "{err}"
        );
        // the refused claim did not disturb the holder's pid
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LOCK_FILE)).unwrap(),
            std::process::id().to_string()
        );
        drop(first);
        // The other test forks a child: for the instant between fork and exec the child
        // still holds a copy of our open file, and with it the lock. Give it a moment.
        let mut result = SessionLock::acquire(dir.path(), "s1");
        for _ in 0..100 {
            if result.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            result = SessionLock::acquire(dir.path(), "s1");
        }
        result.unwrap();
    }

    #[test]
    fn a_child_process_holding_the_lock_blocks_us_and_its_exit_releases_it() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join(LOCK_FILE);
        let ready = dir.path().join("ready");
        // `flock` from util-linux waits for the lock, runs the command while holding it,
        // and the command says when it has it
        let script = format!("echo $$ > {}; exec sleep 30", ready.display());
        let Ok(mut child) = std::process::Command::new("flock")
            .arg("-x")
            .arg(&lock)
            .args(["sh", "-c", &script])
            .spawn()
        else {
            eprintln!("skipping: flock(1) is not installed");
            return;
        };
        let mut holder = String::new();
        for _ in 0..400 {
            holder = std::fs::read_to_string(&ready).unwrap_or_default();
            if holder.ends_with('\n') {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(holder.ends_with('\n'), "the child never took the lock");
        let err = SessionLock::acquire(dir.path(), "s2").unwrap_err();
        assert!(err.to_string().contains("in use by"), "{err}");
        // flock may run the command as its child: stop the process that holds the lock
        let killed = std::process::Command::new("kill")
            .arg(holder.trim())
            .status()
            .unwrap();
        assert!(killed.success());
        child.wait().unwrap();
        SessionLock::acquire(dir.path(), "s2").expect("a dead process holds no lock");
    }
}
