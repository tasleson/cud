//! The log file of the TUI, which cannot log to stderr: the screen belongs to the UI.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub const TUI_LOG_FILE: &str = "tui.log";
const ROTATED_LOG_FILE: &str = "tui.log.1";
/// A log over this size is moved aside when the next run starts.
pub const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;
/// At -vvv the log can hold request details: keep it to the owner.
const PRIVATE_DIR_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;

/// Open `tui.log` in `dir` for appending, creating the directory (0700) and the file
/// (0600) as needed. A log over `max_bytes` becomes `tui.log.1`, replacing an older one.
pub fn open(dir: &Path, max_bytes: u64) -> io::Result<File> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR_MODE)
        .create(dir)?;
    // a directory that already existed may be more open than we want
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(PRIVATE_DIR_MODE))?;
    let path = dir.join(TUI_LOG_FILE);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > max_bytes) {
        std::fs::rename(&path, dir.join(ROTATED_LOG_FILE))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(PRIVATE_FILE_MODE)
        .open(path)?;
    // a log that already existed keeps its old mode otherwise
    file.set_permissions(std::fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn log_and_its_new_directory_are_private() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a").join("state");
        open(&dir, MAX_LOG_BYTES).unwrap();
        assert_eq!(mode(&dir), PRIVATE_DIR_MODE);
        // an existing, more open directory is tightened
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        open(&dir, MAX_LOG_BYTES).unwrap();
        assert_eq!(mode(&dir), PRIVATE_DIR_MODE);
        assert_eq!(mode(&dir.join(TUI_LOG_FILE)), PRIVATE_FILE_MODE);
        // so is an existing, more open log
        let log = dir.join(TUI_LOG_FILE);
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        open(&dir, MAX_LOG_BYTES).unwrap();
        assert_eq!(mode(&log), PRIVATE_FILE_MODE);
    }

    /// (size of the log before, cap, log kept, older log kept as .1)
    #[test]
    fn rotation_table() {
        for (size, cap, rotates) in [(5, 10, false), (10, 10, false), (11, 10, true)] {
            let root = tempfile::tempdir().unwrap();
            let (log, old) = (
                root.path().join(TUI_LOG_FILE),
                root.path().join("tui.log.1"),
            );
            std::fs::write(&log, vec![b'x'; size]).unwrap();
            std::fs::write(&old, "older").unwrap();
            let mut f = open(root.path(), cap).unwrap();
            f.write_all(b"new").unwrap();
            let kept = std::fs::read(&log).unwrap();
            if rotates {
                assert_eq!(kept, b"new");
                assert_eq!(std::fs::read(&old).unwrap(), vec![b'x'; size]);
            } else {
                assert_eq!(kept.len(), size + 3);
                assert_eq!(std::fs::read_to_string(&old).unwrap(), "older");
            }
        }
    }
}
