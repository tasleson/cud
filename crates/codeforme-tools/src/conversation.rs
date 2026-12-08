//! The conversation of a session, saved so it can be continued later.
//!
//! `conversation.jsonl` holds one [`Message`] per line, exactly as the providers receive
//! it: signed thinking blocks, tool calls and tool results are stored unchanged. Messages
//! are only ever appended. Reloading therefore reproduces the same request prefix byte
//! for byte, which keeps provider-side prompt caching working across a resume. Nothing
//! here edits an earlier line: even an undo only adds a note to the *next* user message
//! (see [`UndoNote`]).

use crate::session::{LOG_FILE, SessionError, SessionMeta, SessionStore, now_secs};
use codeforme_core::{ContentBlock, INTERRUPTED_RESULT, Message, Role, plural};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const CONVERSATION_FILE: &str = "conversation.jsonl";
/// How every user message that starts with a text block begins on disk (serde writes
/// `role` first, and the block's `type` first). A user message made only of tool results
/// does not match, so the two can be told apart without parsing the file.
const USER_PROMPT_PREFIX: &str = r#"{"role":"user","content":[{"type":"text""#;
/// Files named in an undo note before it says "and N more".
const NOTE_MAX_FILES: usize = 10;
#[cfg(unix)]
const PRIVATE_FILE_MODE: u32 = 0o600;

/// Size of a saved conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConversationStats {
    /// Messages of both roles, tool results included.
    pub messages: usize,
    /// Prompts typed by the user.
    pub turns: usize,
}

/// Appends messages to a session's conversation file.
pub struct ConversationWriter {
    file: Mutex<File>,
    error: Mutex<Option<String>>,
}

impl ConversationWriter {
    /// Open (creating it if needed) the conversation file in `session_dir`.
    pub fn open(session_dir: &Path) -> Result<ConversationWriter, SessionError> {
        let path = session_dir.join(CONVERSATION_FILE);
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(PRIVATE_FILE_MODE);
        }
        let file = opts.open(&path).map_err(|source| SessionError::Io {
            context: format!("cannot open {}", path.display()),
            source,
        })?;
        Ok(ConversationWriter {
            file: Mutex::new(file),
            error: Mutex::new(None),
        })
    }

    /// Append one message. A failure is remembered (see [`Self::take_error`]) rather than
    /// returned, because it is called from inside the agent loop.
    pub fn append(&self, message: &Message) {
        let result = serde_json::to_string(message)
            .map_err(io::Error::other)
            .and_then(|mut line| {
                line.push('\n');
                self.file.lock().unwrap().write_all(line.as_bytes())
            });
        if let Err(e) = result {
            self.error
                .lock()
                .unwrap()
                .get_or_insert_with(|| format!("cannot save the conversation: {e}"));
        }
    }

    /// The first write error since the last call, if any.
    pub fn take_error(&self) -> Option<String> {
        self.error.lock().unwrap().take()
    }
}

/// A user message made of the user's prompt, preceded by `note` if there is one. The note
/// is a block of its own in the *new* message, so earlier messages stay untouched.
pub fn user_turn(prompt: &str, note: Option<&str>) -> Message {
    let mut content = Vec::new();
    if let Some(n) = note {
        content.push(ContentBlock::Text { text: n.into() });
    }
    content.push(ContentBlock::Text {
        text: prompt.into(),
    });
    Message::user(content)
}

/// File changes the user undid since the model was last told about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoNote {
    /// Turns reverted, summed over the undos.
    pub turns: usize,
    pub files: Vec<PathBuf>,
    /// How many `undo` events of the log this note covers.
    events: usize,
}

impl UndoNote {
    /// The text added to the next request. Paths are shown relative to `workspace`.
    pub fn text(&self, workspace: &Path) -> String {
        let mut names: Vec<String> = self
            .files
            .iter()
            .map(|f| f.strip_prefix(workspace).unwrap_or(f).display().to_string())
            .collect();
        names.sort();
        let extra = names.len().saturating_sub(NOTE_MAX_FILES);
        names.truncate(NOTE_MAX_FILES);
        let mut files = names.join(", ");
        if extra > 0 {
            files.push_str(&format!(" and {extra} more"));
        }
        let files = if files.is_empty() {
            String::new()
        } else {
            format!(": {files}")
        };
        format!(
            "Note: the user undid the file changes from your last {} turn{}{files}. \
             Those files are back to an earlier state than your previous tool results show; \
             re-read them before relying on or editing them.",
            self.turns,
            plural(self.turns)
        )
    }
}

fn append_log(session_dir: &Path, line: &serde_json::Value) {
    // Best effort, like the rest of the log.
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(session_dir.join(LOG_FILE))
    {
        let _ = writeln!(f, "{line}");
    }
}

impl SessionStore {
    fn conversation_path(&self, id: &str) -> PathBuf {
        self.dir.join(id).join(CONVERSATION_FILE)
    }

    /// Cheap size of the saved conversation (no JSON parsing); `None` when there is none.
    pub(crate) fn conversation_stats(&self, id: &str) -> Option<ConversationStats> {
        let text = fs::read_to_string(self.conversation_path(id)).ok()?;
        let lines = text.lines().filter(|l| !l.trim().is_empty());
        let (mut messages, mut turns) = (0, 0);
        for l in lines {
            messages += 1;
            turns += usize::from(l.starts_with(USER_PROMPT_PREFIX));
        }
        Some(ConversationStats { messages, turns })
    }

    /// The saved conversation of `id`.
    ///
    /// A conversation that ends in tool calls without results (the process died while they
    /// ran) is completed with error results, and those are saved too, so that it is valid
    /// to continue and the file stays append-only.
    pub fn load_conversation(&self, id: &str) -> Result<Vec<Message>, SessionError> {
        self.load_meta(id)?;
        let path = self.conversation_path(id);
        let text = fs::read_to_string(&path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => SessionError::Msg(format!(
                "session `{id}` has no saved conversation (it was recorded before conversations \
                 were saved), so it cannot be resumed; its file changes can still be undone"
            )),
            _ => SessionError::Io {
                context: format!("cannot read {}", path.display()),
                source: e,
            },
        })?;
        let mut messages = Vec::new();
        for (n, line) in text
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim().is_empty())
        {
            let m = serde_json::from_str::<Message>(line).map_err(|e| {
                SessionError::Msg(format!(
                    "corrupt conversation {} line {}: {e}",
                    path.display(),
                    n + 1
                ))
            })?;
            messages.push(m);
        }
        if let Some(fix) = dangling_tool_results(&messages) {
            if let Ok(w) = ConversationWriter::open(&self.dir.join(id)) {
                w.append(&fix);
            }
            messages.push(fix);
        }
        Ok(messages)
    }

    /// The most recently used session of `workspace` that has a saved conversation.
    pub fn latest_in_workspace(&self, workspace: &Path) -> Option<SessionMeta> {
        let want = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        let mut found: Vec<(std::time::SystemTime, SessionMeta)> = fs::read_dir(&self.dir)
            .ok()?
            .flatten()
            .filter_map(|e| {
                let id = e.file_name().into_string().ok()?;
                let meta = self.load_meta(&id).ok()?;
                let root = meta
                    .workspace_root
                    .canonicalize()
                    .unwrap_or_else(|_| meta.workspace_root.clone());
                if root != want {
                    return None;
                }
                let used = fs::metadata(self.conversation_path(&id))
                    .ok()?
                    .modified()
                    .ok()?;
                Some((used, meta))
            })
            .collect();
        found.sort_by(|a, b| (b.0, b.1.started_at, &b.1.id).cmp(&(a.0, a.1.started_at, &a.1.id)));
        found.into_iter().next().map(|(_, m)| m)
    }

    /// Undos the model has not been told about yet.
    pub fn undo_note(&self, id: &str) -> Option<UndoNote> {
        let log = fs::read_to_string(self.dir.join(id).join(LOG_FILE)).ok()?;
        let (mut undos, mut noted) = (Vec::new(), 0usize);
        for v in log
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        {
            match v["event"].as_str() {
                Some("undo") => undos.push(v),
                Some("undo_noted") => noted = v["upto"].as_u64().map_or(0, |n| n as usize),
                _ => {}
            }
        }
        let pending = undos.get(noted..).filter(|p| !p.is_empty())?;
        let mut files: Vec<PathBuf> = Vec::new();
        let mut turns = 0;
        for u in pending {
            turns += u["turns"].as_array().map_or(0, Vec::len);
            for f in u["files"].as_array().into_iter().flatten() {
                if let Some(f) = f.as_str().map(PathBuf::from).filter(|f| !files.contains(f)) {
                    files.push(f);
                }
            }
        }
        Some(UndoNote {
            turns,
            files,
            events: undos.len(),
        })
    }

    /// Record that `note` went into a request, so it is not repeated.
    pub fn mark_undo_noted(&self, id: &str, note: &UndoNote) {
        append_log(
            &self.dir.join(id),
            &serde_json::json!({"ts": now_secs(), "event": "undo_noted", "upto": note.events}),
        );
    }
}

/// The results missing after a final assistant message that has tool calls.
fn dangling_tool_results(messages: &[Message]) -> Option<Message> {
    let last = messages.last().filter(|m| m.role == Role::Assistant)?;
    let results: Vec<ContentBlock> = last
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolUse { id, .. } => Some(ContentBlock::ToolResult {
                tool_use_id: id.clone(),
                content: INTERRUPTED_RESULT.into(),
                is_error: true,
            }),
            _ => None,
        })
        .collect();
    (!results.is_empty()).then(|| Message::user(results))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Recorder;
    use crate::session::Checkpoints;
    use codeforme_core::ContentBlock;
    use serde_json::json;

    struct Rig {
        _dir: tempfile::TempDir,
        sessions: PathBuf,
        ws: PathBuf,
        cp: Checkpoints,
        store: SessionStore,
    }

    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir(&ws).unwrap();
        let ws = ws.canonicalize().unwrap();
        let sessions = dir.path().join("sessions");
        let meta = SessionMeta {
            id: "s1".into(),
            workspace_root: ws.clone(),
            started_at: 10,
            prompt: "first".into(),
            ..SessionMeta::default()
        };
        let cp = Checkpoints::create(&sessions, &meta).unwrap();
        Rig {
            store: SessionStore::new(&sessions),
            _dir: dir,
            sessions,
            ws,
            cp,
        }
    }

    fn assistant_tool_call(id: &str) -> Message {
        Message::assistant(vec![
            ContentBlock::Thinking {
                thinking: "hm".into(),
                signature: "sig==".into(),
            },
            ContentBlock::ToolUse {
                id: id.into(),
                name: "read_file".into(),
                input: json!({"path": "a.txt"}),
            },
        ])
    }

    #[test]
    fn stats_count_prompts_apart_from_tool_results() {
        let r = rig();
        assert_eq!(r.store.list()[0].conversation, None);
        let w = ConversationWriter::open(r.cp.session_dir()).unwrap();
        for m in [
            Message::user_text("do it"),
            assistant_tool_call("t1"),
            Message::user(vec![ContentBlock::ToolResult {
                tool_use_id: "t1".into(),
                content: "ok".into(),
                is_error: false,
            }]),
            Message::assistant(vec![ContentBlock::Text {
                text: "done".into(),
            }]),
            user_turn("again", Some("Note: x")),
        ] {
            w.append(&m);
        }
        assert!(w.take_error().is_none());
        let c = r.store.list()[0].conversation.unwrap();
        assert_eq!((c.messages, c.turns), (5, 2));
    }

    #[test]
    fn legacy_session_lists_fine_and_refuses_to_load_with_a_clear_error() {
        let r = rig();
        assert_eq!(r.store.list().len(), 1);
        let err = r.store.load_conversation("s1").unwrap_err().to_string();
        assert!(
            err.contains("no saved conversation") && err.contains("cannot be resumed"),
            "{err}"
        );
        assert!(r.store.load_conversation("nope").is_err());
        assert!(r.store.load_conversation("../s1").is_err());
        assert!(r.store.latest_in_workspace(&r.ws).is_none());
    }

    #[test]
    fn conversation_loads_back_and_a_dangling_tool_call_is_completed_once() {
        let r = rig();
        let w = ConversationWriter::open(r.cp.session_dir()).unwrap();
        let msgs = [Message::user_text("go"), assistant_tool_call("t1")];
        msgs.iter().for_each(|m| w.append(m));
        let loaded = r.store.load_conversation("s1").unwrap();
        assert_eq!(loaded[..2], msgs);
        assert_eq!(loaded.len(), 3);
        assert!(matches!(
            &loaded[2].content[0],
            ContentBlock::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == "t1"
        ));
        // the repair was saved, so a second load sees the same thing and adds nothing
        assert_eq!(r.store.load_conversation("s1").unwrap(), loaded);
        assert_eq!(r.store.list()[0].conversation.unwrap().messages, 3);
    }

    #[test]
    fn corrupt_line_is_reported_with_its_number() {
        let r = rig();
        fs::write(
            r.cp.session_dir().join(CONVERSATION_FILE),
            "{\"role\":\"user\",\"content\":[]}\nnot json\n",
        )
        .unwrap();
        let err = r.store.load_conversation("s1").unwrap_err().to_string();
        assert!(err.contains("line 2"), "{err}");
    }

    #[test]
    fn latest_in_workspace_prefers_the_most_recently_used_session_of_that_workspace() {
        let r = rig();
        let make = |id: &str, ws: &Path, started: u64| {
            let meta = SessionMeta {
                id: id.into(),
                workspace_root: ws.to_path_buf(),
                started_at: started,
                prompt: id.into(),
                ..SessionMeta::default()
            };
            let cp = Checkpoints::create(&r.sessions, &meta).unwrap();
            ConversationWriter::open(cp.session_dir())
                .unwrap()
                .append(&Message::user_text(id));
            // distinct modification times
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let other = r.ws.parent().unwrap().join("other");
        fs::create_dir(&other).unwrap();
        make("a", &r.ws, 1);
        make("b", &r.ws, 2);
        make("elsewhere", &other, 3);
        assert_eq!(r.store.latest_in_workspace(&r.ws).unwrap().id, "b");
        assert_eq!(r.store.latest_in_workspace(&other).unwrap().id, "elsewhere");
        // using `a` again makes it the latest, although `b` started later
        ConversationWriter::open(&r.sessions.join("a"))
            .unwrap()
            .append(&Message::user_text("more"));
        assert_eq!(r.store.latest_in_workspace(&r.ws).unwrap().id, "a");
        assert!(r.store.latest_in_workspace(&r.ws.join("none")).is_none());
    }

    /// An undo adds a note to the next user message and rewrites nothing that was saved.
    #[test]
    fn undo_note_is_appended_to_the_next_turn_and_earlier_lines_never_change() {
        let r = rig();
        let w = ConversationWriter::open(r.cp.session_dir()).unwrap();
        w.append(&Message::user_text("edit a.txt"));
        w.append(&Message::assistant(vec![ContentBlock::Text {
            text: "edited".into(),
        }]));
        let file = r.ws.join("a.txt");
        fs::write(&file, "old").unwrap();
        r.cp.begin_turn();
        r.cp.before_write(&file).unwrap();
        fs::write(&file, "new").unwrap();
        let path = r.cp.session_dir().join(CONVERSATION_FILE);
        let before = fs::read(&path).unwrap();

        assert!(r.store.undo_note("s1").is_none());
        let plan = r.store.plan_undo("s1", 1, &r.ws).unwrap();
        r.store.apply_undo(&plan, true).unwrap();
        // the undo itself leaves the conversation file alone
        assert_eq!(fs::read(&path).unwrap(), before);

        let note = r.store.undo_note("s1").unwrap();
        assert_eq!(note.turns, 1);
        let text = note.text(&r.ws);
        assert!(
            text.starts_with("Note: the user undid the file changes from your last 1 turn: a.txt."),
            "{text}"
        );
        let turn = user_turn("go on", Some(&text));
        assert_eq!(turn.content.len(), 2);
        assert_eq!(turn.text(), format!("{text}go on"));
        w.append(&turn);
        r.store.mark_undo_noted("s1", &note);
        let after = fs::read(&path).unwrap();
        assert!(
            after.starts_with(&before),
            "earlier lines must be unchanged"
        );
        assert!(
            r.store.undo_note("s1").is_none(),
            "a note is only given once"
        );

        // a later undo produces a fresh note
        r.cp.begin_turn();
        r.cp.before_write(&file).unwrap();
        fs::write(&file, "newer").unwrap();
        let plan = r.store.plan_undo("s1", 1, &r.ws).unwrap();
        r.store.apply_undo(&plan, true).unwrap();
        assert_eq!(r.store.undo_note("s1").unwrap().turns, 1);
        assert!(user_turn("x", None).content.len() == 1);
    }

    #[test]
    fn resumed_checkpoints_do_not_reuse_turn_numbers_even_after_an_undo() {
        let r = rig();
        let file = r.ws.join("a.txt");
        fs::write(&file, "0").unwrap();
        for v in ["1", "2"] {
            r.cp.begin_turn();
            r.cp.before_write(&file).unwrap();
            fs::write(&file, v).unwrap();
        }
        let plan = r.store.plan_undo("s1", 1, &r.ws).unwrap();
        assert_eq!(plan.turns, vec![2]);
        r.store.apply_undo(&plan, true).unwrap();
        let meta = r.store.meta("s1").unwrap();
        let again = Checkpoints::resume(&r.sessions, &meta).unwrap();
        again.begin_turn();
        again.before_write(&file).unwrap();
        fs::write(&file, "3").unwrap();
        let plan = r.store.plan_undo("s1", 5, &r.ws).unwrap();
        assert_eq!(plan.turns, vec![3, 1], "turn 3 is new; turn 1 was kept");
        assert!(
            Checkpoints::resume(
                &r.sessions,
                &SessionMeta {
                    id: "missing".into(),
                    ..meta
                }
            )
            .is_err()
        );
    }
}
