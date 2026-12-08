//! `codeforme sessions` and `codeforme undo`.

use crate::{SessionsArgs, UndoArgs};
use anyhow::{Context, Result, bail};
use codeforme_tools::{SessionStore, SessionSummary, UndoAction, UndoPlan};
use directories::ProjectDirs;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

const SESSIONS_SUBDIR: &str = "sessions";
const PROMPT_PREVIEW_CHARS: usize = 60;
pub const DEFAULT_SESSION_LIMIT: usize = 20;

pub fn sessions_dir() -> Option<PathBuf> {
    ProjectDirs::from("", "", "codeforme").map(|d| d.data_dir().join(SESSIONS_SUBDIR))
}

pub fn open_store() -> Result<SessionStore> {
    let dir = sessions_dir().context("cannot determine the data directory for sessions")?;
    Ok(SessionStore::new(dir))
}

fn preview(prompt: &str) -> String {
    let one_line: String = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    match one_line.char_indices().nth(PROMPT_PREVIEW_CHARS) {
        Some((i, _)) => format!("{}...", &one_line[..i]),
        None => one_line,
    }
}

fn local_time(secs: u64) -> String {
    i64::try_from(secs)
        .ok()
        .and_then(|s| jiff::Timestamp::from_second(s).ok())
        .map_or_else(
            || secs.to_string(),
            |t| {
                t.to_zoned_datetime(jiff::tz::TimeZone::system())
                    .strftime("%Y-%m-%d %H:%M")
                    .to_string()
            },
        )
}

pub fn format_sessions(list: &[SessionSummary]) -> String {
    if list.is_empty() {
        return "no sessions recorded yet\n".into();
    }
    let mut out = String::new();
    for s in list {
        out.push_str(&format!(
            "{}  {}  {}  {} file{} changed  {}\n",
            s.meta.id,
            local_time(s.meta.started_at),
            s.meta.workspace_root.display(),
            s.files_changed,
            if s.files_changed == 1 { "" } else { "s" },
            preview(&s.meta.prompt),
        ));
    }
    out
}

pub fn sessions(args: &SessionsArgs) -> Result<()> {
    let store = open_store()?;
    let mut list = store.list();
    list.truncate(args.limit.unwrap_or(DEFAULT_SESSION_LIMIT));
    print!("{}", format_sessions(&list));
    Ok(())
}

pub fn format_plan(plan: &UndoPlan) -> String {
    let mut out = format!(
        "Undo {} turn{} of session {} ({}):\n",
        plan.turns.len(),
        if plan.turns.len() == 1 { "" } else { "s" },
        plan.meta.id,
        preview(&plan.meta.prompt)
    );
    for f in &plan.files {
        let rel = f
            .path
            .strip_prefix(&plan.meta.workspace_root)
            .unwrap_or(&f.path);
        let verb = match f.action {
            UndoAction::Restore => "restore",
            UndoAction::Delete => "delete (created by the agent)",
        };
        out.push_str(&format!("  {verb}  {}\n", rel.display()));
    }
    out
}

/// The testable core of `undo`. `confirm` is only called when approval is needed.
pub fn undo_with(
    store: &SessionStore,
    args: &UndoArgs,
    cwd: &Path,
    confirm: impl FnOnce() -> Result<bool>,
    out: &mut impl Write,
) -> Result<()> {
    let id = match &args.session {
        Some(id) => id.clone(),
        None => store
            .latest_undoable()
            .map(|m| m.id)
            .context("no session has changes to undo (see `codeforme sessions`)")?,
    };
    let plan = store.plan_undo(&id, args.steps.unwrap_or(1))?;
    let cwd_canon = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    write!(out, "{}", format_plan(&plan))?;
    if plan.meta.workspace_root != cwd_canon {
        writeln!(
            out,
            "warning: this session ran in {} but you are in {}; files are restored by absolute path",
            plan.meta.workspace_root.display(),
            cwd_canon.display()
        )?;
    }
    if !args.yes && !confirm()? {
        writeln!(out, "aborted; nothing was changed")?;
        return Ok(());
    }
    let report = store.apply_undo(&plan)?;
    writeln!(
        out,
        "done: {} file{} restored, {} deleted",
        report.restored,
        if report.restored == 1 { "" } else { "s" },
        report.deleted
    )?;
    Ok(())
}

fn ask_on_terminal() -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!(
            "refusing to undo without confirmation: stdin is not a terminal (pass --yes to skip the prompt)"
        );
    }
    eprint!("Proceed? [y/N] ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

pub fn undo(args: &UndoArgs) -> Result<()> {
    let store = open_store()?;
    let cwd = std::env::current_dir()?;
    undo_with(&store, args, &cwd, ask_on_terminal, &mut std::io::stdout())
}

#[cfg(test)]
mod tests {
    use super::*;
    use codeforme_tools::{Checkpoints, Recorder, SessionMeta};

    fn setup() -> (tempfile::TempDir, SessionStore, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws").canonicalize().unwrap_or_else(|_| {
            std::fs::create_dir(dir.path().join("ws")).unwrap();
            dir.path().join("ws").canonicalize().unwrap()
        });
        std::fs::write(ws.join("a.txt"), "old").unwrap();
        let sessions = dir.path().join("sessions");
        let meta = SessionMeta {
            id: "s1".into(),
            workspace_root: ws.clone(),
            started_at: 1_700_000_000,
            prompt: "fix   the\nbug".into(),
            model: None,
        };
        let cp = Checkpoints::create(&sessions, &meta).unwrap();
        cp.begin_turn();
        cp.before_write(&ws.join("a.txt")).unwrap();
        std::fs::write(ws.join("a.txt"), "new").unwrap();
        cp.before_write(&ws.join("made.txt")).unwrap();
        std::fs::write(ws.join("made.txt"), "x").unwrap();
        (dir, SessionStore::new(sessions), ws)
    }

    fn args(yes: bool) -> UndoArgs {
        UndoArgs {
            session: None,
            steps: None,
            yes,
        }
    }

    #[test]
    fn undo_confirms_lists_and_restores() {
        let (_d, store, ws) = setup();
        // declined: nothing changes
        let mut out = Vec::new();
        undo_with(&store, &args(false), &ws, || Ok(false), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("restore  a.txt")
                && text.contains("delete (created by the agent)  made.txt"),
            "{text}"
        );
        assert!(text.contains("aborted"), "{text}");
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "new");
        // --yes does not even ask
        let mut out = Vec::new();
        undo_with(
            &store,
            &args(true),
            &ws,
            || panic!("must not prompt"),
            &mut out,
        )
        .unwrap();
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("1 file restored, 1 deleted")
        );
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "old");
        assert!(!ws.join("made.txt").exists());
        // nothing left to undo
        let e = undo_with(&store, &args(true), &ws, || Ok(true), &mut Vec::new()).unwrap_err();
        assert!(e.to_string().contains("no session has changes"), "{e}");
    }

    #[test]
    fn warns_when_run_from_another_directory() {
        let (d, store, _ws) = setup();
        let mut out = Vec::new();
        undo_with(&store, &args(true), d.path(), || Ok(true), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("warning: this session ran in"), "{text}");
    }

    #[test]
    fn sessions_listing() {
        let (_d, store, _ws) = setup();
        let text = format_sessions(&store.list());
        assert!(text.starts_with("s1  "), "{text}");
        assert!(
            text.contains("2 files changed") && text.contains("fix the bug"),
            "{text}"
        );
        assert_eq!(format_sessions(&[]), "no sessions recorded yet\n");
        assert_eq!(preview(&"x".repeat(100)).len(), PROMPT_PREVIEW_CHARS + 3);
    }
}
