//! Shared directory walking for the search tools.

use crate::fsutil::TEMP_PREFIX;
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use std::path::Path;

pub(crate) const GIT_DIR: &str = ".git";

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct WalkOpts {
    /// Include hidden files and directories.
    pub hidden: bool,
    /// Ignore .gitignore, .ignore and friends.
    pub no_ignore: bool,
}

/// A walker over `base` that honours ignore files (also outside a git repository), never
/// follows symlinks and never enters `.git`. `overrides` are rg-style globs: plain
/// patterns include, `!pattern` excludes.
pub(crate) fn builder(
    base: &Path,
    opts: WalkOpts,
    overrides: &[String],
) -> Result<WalkBuilder, String> {
    let mut b = WalkBuilder::new(base);
    // Order matters: `standard_filters` also sets `hidden`.
    b.standard_filters(!opts.no_ignore)
        .hidden(!opts.hidden)
        .require_git(false)
        .git_global(false)
        .follow_links(false)
        .filter_entry(|e| {
            e.file_name() != GIT_DIR
                && !e
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(TEMP_PREFIX))
        });
    if !overrides.is_empty() {
        let mut ob = OverrideBuilder::new(base);
        for g in overrides {
            ob.add(g).map_err(|e| format!("invalid glob `{g}`: {e}"))?;
        }
        b.overrides(ob.build().map_err(|e| format!("invalid globs: {e}"))?);
    }
    Ok(b)
}
