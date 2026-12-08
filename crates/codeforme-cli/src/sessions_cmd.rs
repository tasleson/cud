//! `codeforme sessions` and `codeforme undo`.

use crate::{SessionsArgs, UndoArgs};
use anyhow::{Context, Result, bail};
use codeforme_core::{clip, plural};
use codeforme_tools::SessionLock;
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
    clip(&one_line, PROMPT_PREVIEW_CHARS)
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

/// `3 files changed`, with how much of it was undone: `(undone)` or `(1 turn of 2 undone)`.
fn files_label(s: &SessionSummary) -> String {
    let files = format!(
        "{} file{} changed",
        s.files_changed,
        plural(s.files_changed)
    );
    match (s.turns, s.turns_undone) {
        (_, 0) => files,
        (0, _) => format!("{files} (undone)"),
        (live, undone) => format!(
            "{files} ({undone} turn{} of {} undone)",
            plural(undone),
            live + undone
        ),
    }
}

/// `3 turns, 7 msgs`, or a note that nothing was saved (sessions from before
/// conversations were recorded cannot be resumed).
fn conversation_label(s: &SessionSummary) -> String {
    match s.conversation {
        Some(c) => format!(
            "{} turn{}, {} msg{}",
            c.turns,
            plural(c.turns),
            c.messages,
            plural(c.messages)
        ),
        None => "no conversation".into(),
    }
}

pub fn format_sessions(list: &[SessionSummary]) -> String {
    if list.is_empty() {
        return "no sessions recorded yet\n".into();
    }
    let mut out = String::new();
    for s in list {
        out.push_str(&format!(
            "{}  {}  {}  {}  {}  {}\n",
            s.meta.id,
            local_time(s.meta.started_at),
            s.meta.workspace_root.display(),
            conversation_label(s),
            files_label(s),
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
        plural(plan.turns.len()),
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
        let note = if f.changed_since {
            "  (changed since the agent wrote it)"
        } else {
            ""
        };
        out.push_str(&format!("  {verb}  {}{note}\n", rel.display()));
    }
    if plan.other_workspace {
        out.push_str(&format!(
            "  note: the session recorded the workspace {}, which is not the current directory; --force is required\n",
            plan.meta.workspace_root.display()
        ));
    }
    if !plan.dirs.is_empty() {
        out.push_str(&format!(
            "  and remove {} director{} the agent created, if empty\n",
            plan.dirs.len(),
            if plan.dirs.len() == 1 { "y" } else { "ies" }
        ));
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
    // Undo rewrites the session's checkpoints and metadata: not while a chat is using it.
    store.meta(&id)?;
    let _lock = SessionLock::acquire(&store.dir().join(&id), &id)?;
    let plan = store.plan_undo(&id, args.steps.unwrap_or(1), cwd)?;
    write!(out, "{}", format_plan(&plan))?;
    if plan.other_workspace && !args.force {
        bail!(
            "this session ran in {} but you are in {}; files are restored by absolute path there. \
             Nothing was changed. Run `codeforme undo` from that directory, or re-run with --force",
            plan.meta.workspace_root.display(),
            cwd.display()
        );
    }
    let conflicts: Vec<String> = plan
        .conflicts()
        .map(|f| f.path.display().to_string())
        .collect();
    if !args.force && !conflicts.is_empty() {
        bail!(
            "{} changed since the agent last wrote {}; undoing would discard those changes. \
             Nothing was changed. Re-run with --force to undo anyway",
            conflicts.join(", "),
            if conflicts.len() == 1 { "it" } else { "them" }
        );
    }
    if !args.yes && !confirm()? {
        writeln!(out, "aborted; nothing was changed")?;
        return Ok(());
    }
    let report = store.apply_undo(&plan, args.force)?;
    writeln!(
        out,
        "done: {} file{} restored, {} deleted, {} director{} removed",
        report.restored,
        plural(report.restored),
        report.deleted,
        report.dirs_removed,
        if report.dirs_removed == 1 { "y" } else { "ies" }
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
            provider: None,
            effort: None,
            ..SessionMeta::default()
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
            force: false,
        }
    }

    #[test]
    fn undo_is_refused_while_the_session_is_in_use() {
        let (_d, store, ws) = setup();
        let busy = SessionLock::acquire(&store.dir().join("s1"), "s1").unwrap();
        for session in [None, Some("s1".to_string())] {
            let a = UndoArgs {
                session,
                ..args(true)
            };
            let err = undo_with(&store, &a, &ws, || Ok(true), &mut Vec::new())
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("session s1 is in use by pid ")
                    && err.contains(&std::process::id().to_string()),
                "{err}"
            );
            assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "new");
        }
        drop(busy);
        undo_with(&store, &args(true), &ws, || Ok(true), &mut Vec::new()).unwrap();
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "old");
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
                .contains("1 file restored, 1 deleted, 0 directories removed")
        );
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "old");
        assert!(!ws.join("made.txt").exists());
        // nothing left to undo
        let e = undo_with(&store, &args(true), &ws, || Ok(true), &mut Vec::new()).unwrap_err();
        assert!(e.to_string().contains("no session has changes"), "{e}");
    }

    #[test]
    fn undo_refuses_files_changed_since_the_agent_wrote_them_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let ws = ws.canonicalize().unwrap();
        let meta = SessionMeta {
            id: "s1".into(),
            workspace_root: ws.clone(),
            started_at: 1_700_000_000,
            prompt: "p".into(),
            model: None,
            provider: None,
            effort: None,
            ..SessionMeta::default()
        };
        let cp = Checkpoints::create(&dir.path().join("sessions"), &meta).unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        std::fs::write(ws.join("a.txt"), "old").unwrap();
        cp.begin_turn();
        cp.before_write(&ws.join("a.txt")).unwrap();
        std::fs::write(ws.join("a.txt"), "agent").unwrap();
        cp.after_write(&ws.join("a.txt"), b"agent");
        // the user keeps working on the file
        std::fs::write(ws.join("a.txt"), "agent plus my edit").unwrap();

        let mut out = Vec::new();
        let mut args = args(true);
        let e = undo_with(&store, &args, &ws, || Ok(true), &mut out).unwrap_err();
        let (e, listed) = (e.to_string(), String::from_utf8(out).unwrap());
        assert!(e.contains("a.txt") && e.contains("--force"), "{e}");
        assert!(
            listed.contains("changed since the agent wrote it"),
            "{listed}"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("a.txt")).unwrap(),
            "agent plus my edit"
        );

        args.force = true;
        undo_with(&store, &args, &ws, || Ok(true), &mut Vec::new()).unwrap();
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "old");
    }

    #[test]
    fn another_directory_needs_force_and_names_the_recorded_workspace() {
        let (d, store, ws) = setup();
        let mut out = Vec::new();
        let e = undo_with(&store, &args(true), d.path(), || Ok(true), &mut out).unwrap_err();
        let (e, text) = (e.to_string(), String::from_utf8(out).unwrap());
        let recorded = ws.display().to_string();
        assert!(e.contains(&recorded) && e.contains("--force"), "{e}");
        assert!(
            text.contains(&format!("recorded the workspace {recorded}")),
            "{text}"
        );
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "new");
        // with --force it goes ahead
        let mut forced = args(true);
        forced.force = true;
        undo_with(&store, &forced, d.path(), || Ok(true), &mut Vec::new()).unwrap();
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "old");
    }

    #[test]
    fn files_label_table() {
        // (files changed, live turns, undone turns) -> label
        for ((files, turns, turns_undone), want) in [
            ((0, 0, 0), "0 files changed"),
            ((1, 1, 0), "1 file changed"),
            ((3, 2, 0), "3 files changed"),
            ((1, 0, 1), "1 file changed (undone)"),
            ((4, 0, 2), "4 files changed (undone)"),
            ((3, 1, 1), "3 files changed (1 turn of 2 undone)"),
            ((3, 1, 2), "3 files changed (2 turns of 3 undone)"),
        ] {
            let s = SessionSummary {
                meta: SessionMeta {
                    id: "s".into(),
                    workspace_root: PathBuf::from("/w"),
                    started_at: 0,
                    prompt: String::new(),
                    model: None,
                    provider: None,
                    effort: None,
                    ..SessionMeta::default()
                },
                files_changed: files,
                turns,
                turns_undone,
                conversation: None,
            };
            assert_eq!(files_label(&s), want);
        }
    }

    #[test]
    fn sessions_listing_distinguishes_undone_from_unchanged() {
        let (_d, store, ws) = setup();
        let listing = |store: &SessionStore| format_sessions(&store.list());
        assert!(
            listing(&store).contains("2 files changed  fix"),
            "never undone"
        );
        undo_with(&store, &args(true), &ws, || Ok(true), &mut Vec::new()).unwrap();
        assert!(
            listing(&store).contains("2 files changed (undone)  fix"),
            "{}",
            listing(&store)
        );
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
