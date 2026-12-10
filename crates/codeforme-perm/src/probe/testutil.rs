//! Test helpers: the files this repository tracks, as git (not the file system) lists them.
use gix::bstr::ByteSlice as _;

use std::path::{Path, PathBuf};

/// The root of the repository this crate is part of.
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Every file in the index of the repository at `root`, as paths under it. Files that are
/// not tracked (build output, an editor's backups) are not what an agent working on the
/// repository is shown, so they are left out.
pub fn tracked_files(root: &Path) -> Vec<PathBuf> {
    let repo = gix::open(root).expect("open the repository");
    let index = repo.index_or_empty().expect("read the index");
    index
        .entries()
        .iter()
        .filter(|e| e.stage_raw() == 0)
        .map(|e| root.join(e.path(&index).to_str_lossy().as_ref()))
        .filter(|p| p.is_file())
        .collect()
}
