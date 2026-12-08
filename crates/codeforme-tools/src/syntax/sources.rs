//! The source files a tree-sitter tool looks at: what a walk finds, in a supported language
//! and small enough to parse. The limits are the ones every such tool stops at.

use super::{LangSpec, lang_for_path};
use crate::scan::{self, Pass, read_each};
use crate::walk::{Visibility, WalkOpts, collect_files, is_scannable};
use codeforme_core::{CancellationToken, ToolError};
use std::path::{Path, PathBuf};
use std::time::Instant;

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
        scan::check_budget(&paths)
    }
}

impl Sources {
    /// Read each file in turn and hand it to `visit` with its workspace-relative path and the
    /// moment the whole pass must be over; stops once the time budget is spent and fails once
    /// `cancel` is.
    pub(crate) fn for_each(
        &self,
        root: &Path,
        cancel: &CancellationToken,
        visit: impl FnMut(&str, &'static LangSpec, &[u8], Instant),
    ) -> Result<Pass, ToolError> {
        read_each(&self.files, root, cancel, visit)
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
