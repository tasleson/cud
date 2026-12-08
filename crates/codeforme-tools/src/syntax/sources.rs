//! The source files a tree-sitter tool looks at: what a walk finds, in a supported language
//! and small enough to parse. The limits are the ones every such tool stops at.

use super::{LangSpec, lang_for_path};
use crate::walk::{Visibility, WalkOpts, check_budget, collect_files, is_scannable, shown};
use codeforme_core::ToolError;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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

/// What a pass over the files could not do.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Pass {
    /// Files that vanished or could not be read after the walk.
    pub unreadable: usize,
    /// The pass stopped early because it ran out of [`TIME_BUDGET`].
    pub timed_out: bool,
}

impl Sources {
    /// Read each file in turn and hand it to `visit` with its workspace-relative path and the
    /// moment the whole pass must be over; stops once the time budget is spent.
    pub(crate) fn for_each(
        &self,
        root: &Path,
        mut visit: impl FnMut(&str, &'static LangSpec, &[u8], Instant),
    ) -> Pass {
        let started = Instant::now();
        let deadline = started + TIME_BUDGET;
        let mut pass = Pass::default();
        for (file, spec) in &self.files {
            if started.elapsed() > TIME_BUDGET {
                pass.timed_out = true;
                break;
            }
            match std::fs::read(file) {
                Ok(source) => visit(&shown(root, file), spec, &source, deadline),
                Err(_) => pass.unreadable += 1,
            }
        }
        pass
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
