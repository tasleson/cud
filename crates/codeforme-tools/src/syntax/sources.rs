//! The source files a tree-sitter tool looks at: what a walk finds, in a supported language
//! and small enough to parse. The limits are the ones every such tool stops at.

use super::{LangSpec, lang_for_path};
use crate::walk::{Visibility, WalkOpts, check_budget, collect_files, is_scannable};
use codeforme_core::ToolError;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Most files one call parses.
pub(crate) const MAX_FILES: usize = 5000;
/// Most bytes of source one call parses.
pub(crate) const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// A call stops reading further files after this long and says so.
pub(crate) const TIME_BUDGET: Duration = Duration::from_secs(60);

/// The files under a path, sorted, with the ones that were left out counted.
#[derive(Default)]
pub(crate) struct Sources {
    pub files: Vec<(PathBuf, &'static LangSpec)>,
    /// Files in a language that is not supported.
    pub unsupported: usize,
    /// Supported files that are binary, too large or unreadable.
    pub unreadable: usize,
}

impl Sources {
    /// Refuse a set too big to parse in one call, with advice to narrow it.
    pub(crate) fn check_budget(&self) -> Result<(), ToolError> {
        let paths: Vec<PathBuf> = self.files.iter().map(|(p, _)| p.clone()).collect();
        check_budget(&paths, MAX_FILES, MAX_TOTAL_BYTES)
    }
}

/// The files under `base` (or `base` itself) that can be parsed, with their languages.
pub(crate) fn collect_sources(
    base: &Path,
    include: &[String],
    exclude: &[String],
    vis: &Visibility,
) -> Result<Sources, ToolError> {
    let mut sources = Sources::default();
    let files = collect_files(base, WalkOpts::default(), include, exclude, vis)
        .map_err(ToolError::InvalidInput)?;
    for file in files {
        match lang_for_path(&file) {
            None => sources.unsupported += 1,
            Some(_) if !is_scannable(&file) => sources.unreadable += 1,
            Some(spec) => sources.files.push((file, spec)),
        }
    }
    Ok(sources)
}
