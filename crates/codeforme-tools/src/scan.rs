//! The scaffold the tools that read a whole tree of files share: the result limits, the
//! file and size budget, one pass that reads each file under a time budget and the
//! caller's cancellation, and the footer notes.

use crate::walk::{MAX_SCAN_FILE_BYTES, check_budget as check_size, shown};
use codeforme_core::{CancellationToken, ToolError};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Default and largest `max_results` of the scanning tools (`find_todos`, `spell_check`,
/// `find_risky_code`).
pub(crate) const DEFAULT_MAX_RESULTS: usize = 100;
pub(crate) const MAX_MAX_RESULTS: usize = 1000;
/// Most files one call reads.
pub(crate) const MAX_FILES: usize = 5000;
/// Most bytes of text one call reads.
pub(crate) const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// A call stops reading further files after this long and says so.
pub(crate) const TIME_BUDGET: Duration = Duration::from_secs(60);
/// A file whose first bytes contain NUL is binary.
const BINARY_SNIFF_BYTES: usize = 8000;

/// What a pass over the files could not do.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Pass {
    /// Files that vanished, were binary or too large, or could not be read.
    pub unreadable: usize,
    /// The pass stopped early because it ran out of [`TIME_BUDGET`].
    pub timed_out: bool,
}

/// Refuse a set too big to read in one call, with advice to narrow it.
pub(crate) fn check_budget(files: &[PathBuf]) -> Result<(), ToolError> {
    check_size(files, MAX_FILES, MAX_TOTAL_BYTES)
}

/// The error a cancelled scan ends with.
pub(crate) fn cancelled() -> ToolError {
    ToolError::Failed("cancelled".into())
}

/// Read each file in turn and hand it to `visit` with what goes with it in `files`, its
/// workspace-relative path and the moment the whole pass must be over. Stops once the time
/// budget is spent, and fails once `cancel` is.
pub(crate) fn read_each<T: Copy>(
    files: &[(PathBuf, T)],
    root: &Path,
    cancel: &CancellationToken,
    mut visit: impl FnMut(&str, T, &[u8], Instant),
) -> Result<Pass, ToolError> {
    let started = Instant::now();
    let deadline = started + TIME_BUDGET;
    let mut pass = Pass::default();
    for (file, extra) in files {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        if started.elapsed() > TIME_BUDGET {
            pass.timed_out = true;
            break;
        }
        match read_text(file) {
            Some(text) => visit(&shown(root, file), *extra, &text, deadline),
            None => pass.unreadable += 1,
        }
    }
    Ok(pass)
}

/// The bytes of a text file of reasonable size, or `None` for a binary, huge or unreadable one.
fn read_text(file: &Path) -> Option<Vec<u8>> {
    if std::fs::metadata(file).ok()?.len() > MAX_SCAN_FILE_BYTES {
        return None;
    }
    let bytes = std::fs::read(file).ok()?;
    let head = &bytes[..bytes.len().min(BINARY_SNIFF_BYTES)];
    (!head.contains(&0)).then_some(bytes)
}

/// Run a blocking scan on its own thread.
pub(crate) async fn blocking<T: Send + 'static>(
    what: &str,
    scan: impl FnOnce() -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    tokio::task::spawn_blocking(scan)
        .await
        .map_err(|e| ToolError::Failed(format!("{what} task failed: {e}")))?
}

/// `files: 3 too large, binary or unreadable, 2 ...` for the counts that are not zero.
pub(crate) fn push_file_notes(out: &mut String, notes: &[(usize, &str)]) {
    let notes: Vec<String> = notes
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
    if !notes.is_empty() {
        let _ = writeln!(out, "files: {}", notes.join(", "));
    }
}

/// The line that says a pass ran out of time.
pub(crate) fn push_timeout_note(out: &mut String, timed_out: bool) {
    if timed_out {
        let _ = writeln!(
            out,
            "[stopped after {}s; narrow path or use include/exclude]",
            TIME_BUDGET.as_secs()
        );
    }
}

#[cfg(test)]
mod tests {
    use crate::testutil::Fixture;
    use crate::{CodeMetrics, FindRiskyCode, FindSymbol, FindTodos, Outline, SpellCheck};
    use codeforme_core::Tool;
    use serde_json::{Value, json};

    #[tokio::test]
    async fn every_scan_stops_when_the_call_is_cancelled() {
        let f = Fixture::new(&[("a.rs", "// TODO: x\nfn a() { b.unwrap(); }\n")]);
        let tools: Vec<(Box<dyn Tool>, Value)> = vec![
            (Box::new(FindTodos), json!({"blame": true})),
            (Box::new(SpellCheck), json!({})),
            (Box::new(FindRiskyCode), json!({})),
            (Box::new(FindSymbol), json!({"name": "a"})),
            (Box::new(CodeMetrics), json!({})),
            (Box::new(Outline), json!({"path": "a.rs"})),
        ];
        for (tool, input) in tools {
            let ctx = f.ctx();
            // not cancelled: it works
            tool.call(input.clone(), &ctx).await.unwrap();
            ctx.cancel.cancel();
            let err = tool.call(input, &ctx).await.unwrap_err();
            assert_eq!(err.to_string(), "cancelled", "{}", tool.name());
        }
    }
}
