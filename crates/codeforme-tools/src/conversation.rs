//! The conversation of a session, saved so it can be continued later.
//!
//! `conversation.jsonl` holds one [`Message`] per line, exactly as the providers receive
//! it: signed thinking blocks, tool calls and tool results are stored unchanged. Messages
//! are only ever appended. Reloading therefore reproduces the same request prefix byte
//! for byte, which keeps provider-side prompt caching working across a resume. Nothing
//! here edits an earlier line: even an undo only adds a note to the *next* user message
//! (see [`UndoNote`]).
//!
//! A compaction (older turns replaced by a summary, see `codeforme_core::Compaction`) is
//! appended too, as a line shaped like the summary's user message with a `compaction`
//! object after `content` (how many of the latest messages stayed as they were, and
//! token counts). Loading replays the file: every line is part of the full history, and
//! each compaction line turns what the model sees so far into the summary plus that
//! tail. The lines before it stay as they are, so nothing is lost. A build from before
//! compaction ignores the extra field and reads the whole history with the summary at
//! its end, which still works, only without the saving.

use crate::session::{
    LOG_FILE, META_FILE, SessionError, SessionMeta, SessionStore, now_secs, update_meta_in,
};
use codeforme_core::{
    Compaction, CompactionMeta, ContentBlock, INTERRUPTED_RESULT, Message, Role, UNDO_NOTE_PREFIX,
    apply_compaction, plural,
};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

pub const CONVERSATION_FILE: &str = "conversation.jsonl";
/// How every user message that starts with a text block begins on disk (serde writes
/// `role` first, and the block's `type` first). A user message made only of tool results
/// does not match, so the two can be told apart without parsing the file.
const USER_PROMPT_PREFIX: &str = r#"{"role":"user","content":[{"type":"text""#;
/// What precedes the small `compaction` object that serde writes last on a compaction
/// line. A quote inside a message is escaped, so these bytes can only be the key.
const COMPACTION_KEY: &[u8] = br#","compaction":{"#;
/// How far from the end of a line [`COMPACTION_KEY`] is looked for.
const COMPACTION_TAIL_BYTES: usize = 256;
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
///
/// The file only ever grows by whole lines. After the first failed write nothing more is
/// appended (a later line would sit behind a broken one) and the error is kept for
/// [`Self::take_error`].
pub struct ConversationWriter {
    dir: PathBuf,
    state: Mutex<WriterState>,
    error: Mutex<Option<String>>,
    failed: AtomicBool,
}

struct WriterState {
    file: File,
    messages: usize,
    turns: usize,
}

/// A compaction as written to the file.
#[derive(Serialize)]
struct CompactionLine<'a> {
    #[serde(flatten)]
    summary: &'a Message,
    compaction: &'a CompactionMeta,
}

/// A line of the file: a message, or a compaction (a message with its `compaction`).
#[derive(Deserialize)]
struct StoredLine {
    #[serde(flatten)]
    message: Message,
    #[serde(default)]
    compaction: Option<CompactionMeta>,
}

fn is_compaction_line(line: &[u8]) -> bool {
    let tail = &line[line.len().saturating_sub(COMPACTION_TAIL_BYTES)..];
    tail.windows(COMPACTION_KEY.len())
        .any(|w| w == COMPACTION_KEY)
}

/// True for a message the user typed (as opposed to tool results).
fn is_prompt(m: &Message) -> bool {
    m.role == Role::User && matches!(m.content.first(), Some(ContentBlock::Text { .. }))
}

impl ConversationWriter {
    /// Open (creating it if needed) the conversation file in `session_dir`.
    ///
    /// If the file does not end in a newline (a write was cut short), that last line is
    /// cut off first, as loading does (a copy is saved next to the file). Otherwise the
    /// next message would join the broken line, or the broken line would end up in the
    /// middle of the file, where loading refuses it.
    pub fn open(session_dir: &Path) -> Result<ConversationWriter, SessionError> {
        let path = session_dir.join(CONVERSATION_FILE);
        let io_err = |what: &str, source| SessionError::Io {
            context: format!("cannot {what} {}", path.display()),
            source,
        };
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(PRIVATE_FILE_MODE);
        }
        let file = opts.open(&path).map_err(|e| io_err("open", e))?;
        let (keep, tail) = unterminated_tail(&path).map_err(|e| io_err("read", e))?;
        if !tail.is_empty() {
            save_torn_tail(&path, &tail, keep)?;
        }
        let counts = read_meta_counts(session_dir)
            .or_else(|| count_lines(&path).map(|c| (c.messages, c.turns)))
            .unwrap_or((0, 0));
        Ok(ConversationWriter {
            dir: session_dir.to_path_buf(),
            state: Mutex::new(WriterState {
                file,
                messages: counts.0,
                turns: counts.1,
            }),
            error: Mutex::new(None),
            failed: AtomicBool::new(false),
        })
    }

    /// Append one message. A failure is remembered (see [`Self::take_error`]) rather than
    /// returned, because it is called from inside the agent loop.
    pub fn append(&self, message: &Message) {
        if self.failed.load(Ordering::Relaxed) {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let result = serde_json::to_string(message)
            .map_err(io::Error::other)
            .and_then(|mut line| {
                line.push('\n');
                state.file.write_all(line.as_bytes())
            });
        match result {
            Ok(()) => {
                state.messages += 1;
                state.turns += usize::from(is_prompt(message));
                let (m, t) = (state.messages, state.turns);
                // The counts only speed up `sessions`; a failure here is not fatal.
                let _ = update_meta_in(&self.dir, |meta| {
                    meta.conversation_messages = Some(m);
                    meta.conversation_turns = Some(t);
                });
            }
            Err(e) => {
                self.failed.store(true, Ordering::Relaxed);
                self.error.lock().unwrap().get_or_insert_with(|| {
                    format!("cannot save the conversation, so it will not be resumable: {e}")
                });
            }
        }
    }

    /// Append a compaction after the messages it replaces in the model's view. Like
    /// [`Self::append`], a failure is remembered.
    pub fn append_compaction(&self, compaction: &Compaction) {
        if self.failed.load(Ordering::Relaxed) {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let result = serde_json::to_string(&CompactionLine {
            summary: &compaction.summary,
            compaction: &compaction.meta,
        })
        .map_err(io::Error::other)
        .and_then(|mut line| {
            line.push('\n');
            state.file.write_all(line.as_bytes())
        });
        match result {
            Ok(()) => append_log(
                &self.dir,
                &serde_json::json!({
                    "ts": now_secs(),
                    "event": "compaction",
                    "automatic": compaction.meta.automatic,
                    "tokens_before": compaction.meta.tokens_before,
                    "tokens_after": compaction.meta.tokens_after,
                    "kept": compaction.meta.kept,
                }),
            ),
            Err(e) => {
                self.failed.store(true, Ordering::Relaxed);
                self.error.lock().unwrap().get_or_insert_with(|| {
                    format!("cannot save the conversation, so it will not be resumable: {e}")
                });
            }
        }
    }

    /// The first write error since the last call, if any. After one, nothing is appended.
    pub fn take_error(&self) -> Option<String> {
        self.error.lock().unwrap().take()
    }
}

fn read_meta_counts(session_dir: &Path) -> Option<(usize, usize)> {
    let text = fs::read_to_string(session_dir.join(META_FILE)).ok()?;
    let meta: SessionMeta = serde_json::from_str(&text).ok()?;
    Some((meta.conversation_messages?, meta.conversation_turns?))
}

/// The bytes after the last newline of the file, and the offset they start at.
fn unterminated_tail(path: &Path) -> io::Result<(usize, Vec<u8>)> {
    const CHUNK: u64 = 8192;
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut end = len;
    while end > 0 {
        let start = end.saturating_sub(CHUNK);
        let mut buf = vec![0u8; (end - start) as usize];
        f.seek(SeekFrom::Start(start))?;
        f.read_exact(&mut buf)?;
        if let Some(i) = buf.iter().rposition(|b| *b == b'\n') {
            let keep = start + i as u64 + 1;
            return Ok((keep as usize, read_range(&mut f, keep, len)?));
        }
        end = start;
    }
    Ok((0, read_range(&mut f, 0, len)?))
}

/// The bytes of `f` from `from` up to `len` (the length measured earlier, so a special
/// file that never ends cannot make this grow without bound).
fn read_range(f: &mut File, from: u64, len: u64) -> io::Result<Vec<u8>> {
    f.seek(SeekFrom::Start(from))?;
    let mut tail = Vec::new();
    f.take(len - from).read_to_end(&mut tail)?;
    Ok(tail)
}

/// The whole of a regular file, as long as it was when opened. Anything else (a symlink to
/// `/dev/zero`, a FIFO) is refused rather than read: it could be endless or block forever.
fn read_regular_file(path: &Path) -> io::Result<Vec<u8>> {
    let not_regular = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file (refusing to read it)",
        )
    };
    // checked before opening, because opening a FIFO would wait for a writer
    if !fs::metadata(path)?.is_file() {
        return Err(not_regular());
    }
    let mut f = File::open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(not_regular());
    }
    read_range(&mut f, 0, meta.len())
}

/// Count messages and prompts by scanning the file line by line (no JSON parsing, and the
/// file is never held in memory as a whole). `None` when there is no file.
fn count_lines(path: &Path) -> Option<ConversationStats> {
    let file = File::open(path).ok()?;
    // Only as much as the file held when it was opened: a special file (`/dev/zero`)
    // would otherwise never end.
    let len = file.metadata().ok()?.len();
    let mut reader = BufReader::new(file.take(len));
    let (mut messages, mut turns) = (0, 0);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                if is_compaction_line(&line) {
                    continue; // the summary is not a message of the history
                }
                messages += 1;
                turns += usize::from(line.starts_with(USER_PROMPT_PREFIX.as_bytes()));
            }
        }
    }
    Some(ConversationStats { messages, turns })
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
            "{UNDO_NOTE_PREFIX}{} turn{}{files}. \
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

    /// Size of the saved conversation: from the counts kept in the metadata, or, for a
    /// session that predates them, by scanning the file. `None` when there is none.
    pub(crate) fn conversation_stats(
        &self,
        id: &str,
        meta: &SessionMeta,
    ) -> Option<ConversationStats> {
        match (meta.conversation_messages, meta.conversation_turns) {
            (Some(messages), Some(turns)) => Some(ConversationStats { messages, turns }),
            _ => count_lines(&self.conversation_path(id)),
        }
    }

    /// The saved conversation of `id`.
    ///
    /// This can repair the file (see [`Self::load_conversation_checked`]), so the caller
    /// must hold the session's lock.
    ///
    /// A conversation that ends in tool calls without results (the process died while they
    /// ran) is completed with error results, and those are saved too, so that it is valid
    /// to continue and the file stays append-only.
    pub fn load_conversation(&self, id: &str) -> Result<Vec<Message>, SessionError> {
        self.load_conversation_checked(id).map(|l| l.messages)
    }

    /// Like [`Self::load_conversation`], and also reports what was repaired.
    ///
    /// A last line that is cut short or does not parse (the process died while writing
    /// it) is removed from the file after a copy of it was saved next to it, and a warning
    /// says so. A damaged line anywhere else is an error: the history after it cannot be
    /// trusted, and guessing would change what the model is sent.
    ///
    /// Because of those repairs (truncating the file, appending the missing results) the
    /// session lock must be held by the caller, or a live writer's data could be cut off.
    /// A conversation file that is not a regular file is refused.
    pub fn load_conversation_checked(&self, id: &str) -> Result<LoadedConversation, SessionError> {
        self.load_meta(id)?;
        let path = self.conversation_path(id);
        let bytes = read_regular_file(&path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => SessionError::Msg(format!(
                "session `{id}` has no saved conversation (it was recorded before conversations \
                 were saved), so it cannot be resumed; its file changes can still be undone"
            )),
            _ => SessionError::Io {
                context: format!("cannot read {}", path.display()),
                source: e,
            },
        })?;
        let mut warnings = Vec::new();
        let replayed = parse_lines(&bytes, &path)?;
        let good_len = replayed.good_len;
        let (mut messages, history_messages, history_turns) =
            (replayed.view, replayed.messages, replayed.turns);
        if good_len < bytes.len() {
            let backup = save_torn_tail(&path, &bytes[good_len..], good_len)?;
            warnings.push(format!(
                "the last line of {} was incomplete (the process probably stopped while \
                 writing it) and was dropped; a copy is in {}",
                path.display(),
                backup.display()
            ));
        }
        let dangling = if let Some(fix) = dangling_tool_results(&messages) {
            if let Ok(w) = ConversationWriter::open(&self.dir.join(id)) {
                w.append(&fix);
            }
            messages.push(fix);
            true
        } else {
            false
        };
        // Bring the counts kept for `sessions` in line with what was actually loaded: the
        // whole history, not the (shorter) view of a compacted conversation.
        let total = history_messages + usize::from(dangling);
        let turns = history_turns;
        let _ = update_meta_in(&self.dir.join(id), |m| {
            m.conversation_messages = Some(total);
            m.conversation_turns = Some(turns);
        });
        Ok(LoadedConversation { messages, warnings })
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

/// A conversation read back, and what had to be repaired to read it.
#[derive(Debug)]
pub struct LoadedConversation {
    /// What the model is sent: after a compaction, the summary and the messages kept.
    pub messages: Vec<Message>,
    pub warnings: Vec<String>,
}

/// A conversation file replayed.
struct Replay {
    /// The messages as the model sees them now.
    view: Vec<Message>,
    /// Messages and prompts in the whole history, compacted away or not.
    messages: usize,
    turns: usize,
    /// Length of the part of the file the above came from.
    good_len: usize,
}

/// Replay the lines of a conversation file. `good_len` is shorter than `bytes` when the
/// last line is torn.
fn parse_lines(bytes: &[u8], path: &Path) -> Result<Replay, SessionError> {
    let mut replay = Replay {
        view: Vec::new(),
        messages: 0,
        turns: 0,
        good_len: 0,
    };
    let mut offset = 0;
    let mut number = 0;
    while offset < bytes.len() {
        number += 1;
        let (line, next, complete) = match bytes[offset..].iter().position(|b| *b == b'\n') {
            Some(i) => (&bytes[offset..offset + i], offset + i + 1, true),
            None => (&bytes[offset..], bytes.len(), false),
        };
        let is_last = next >= bytes.len();
        if !complete {
            // no newline: the write was cut short, whatever the text looks like
            replay.good_len = offset;
            return Ok(replay);
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            offset = next;
            continue;
        }
        let parsed = if is_compaction_line(line) {
            serde_json::from_slice::<StoredLine>(line)
        } else {
            serde_json::from_slice::<Message>(line).map(|message| StoredLine {
                message,
                compaction: None,
            })
        };
        match parsed {
            Ok(StoredLine {
                message,
                compaction: Some(c),
            }) => replay.view = apply_compaction(&replay.view, c.kept, message),
            Ok(StoredLine { message, .. }) => {
                replay.messages += 1;
                replay.turns += usize::from(is_prompt(&message));
                replay.view.push(message);
            }
            Err(_) if is_last => {
                replay.good_len = offset;
                return Ok(replay);
            }
            Err(e) => {
                return Err(SessionError::Msg(format!(
                    "corrupt conversation {} line {number}: {e}; only a damaged last line is \
                     repaired automatically, so remove or fix this one to resume",
                    path.display()
                )));
            }
        }
        offset = next;
    }
    replay.good_len = offset;
    Ok(replay)
}

/// Keep a copy of the torn tail in a file of its own, then cut it off the conversation.
fn save_torn_tail(path: &Path, tail: &[u8], keep: usize) -> Result<PathBuf, SessionError> {
    let fail = |what: &str, source| SessionError::Io {
        context: format!("cannot {what} {}", path.display()),
        source,
    };
    let mut backup = path.with_file_name(format!("{CONVERSATION_FILE}.torn-{}", now_secs()));
    let mut n = 1;
    while backup.exists() {
        backup = path.with_file_name(format!("{CONVERSATION_FILE}.torn-{}-{n}", now_secs()));
        n += 1;
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(PRIVATE_FILE_MODE);
    }
    opts.open(&backup)
        .and_then(|mut f| f.write_all(tail))
        .map_err(|e| fail("save the damaged end of", e))?;
    OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| f.set_len(keep as u64))
        .map_err(|e| fail("repair", e))?;
    Ok(backup)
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

    fn reply(t: &str) -> Message {
        Message::assistant(vec![ContentBlock::Text { text: t.into() }])
    }

    fn compaction(summary: &str, kept: usize) -> Compaction {
        Compaction {
            summary: codeforme_core::summary_message(summary),
            meta: CompactionMeta {
                kept,
                tokens_before: 900,
                tokens_after: 100,
                automatic: true,
            },
        }
    }

    /// Three exchanges, a compaction that keeps the last two (4 messages), then one more.
    fn write_compacted(r: &Rig) -> Vec<Message> {
        let w = ConversationWriter::open(r.cp.session_dir()).unwrap();
        let first = [
            Message::user_text("one"),
            reply("a1"),
            Message::user_text("two"),
            reply("a2"),
            Message::user_text("three"),
            reply("a3"),
        ];
        first.iter().for_each(|m| w.append(m));
        w.append_compaction(&compaction("SUM", 4));
        w.append(&Message::user_text("four"));
        assert!(w.take_error().is_none());
        first.to_vec()
    }

    #[test]
    fn a_compacted_conversation_resumes_as_the_summary_and_the_kept_tail() {
        let r = rig();
        let first = write_compacted(&r);
        let loaded = r.store.load_conversation("s1").unwrap();
        // summary, the reply that keeps roles alternating, the kept four, the new prompt
        assert_eq!(loaded.len(), 2 + 4 + 1);
        assert!(loaded[0].text().ends_with("SUM") && loaded[0].role == Role::User);
        assert!(codeforme_core::is_summary_ack(&loaded[1]));
        assert_eq!(loaded[2..6], first[2..]);
        assert_eq!(loaded[6], Message::user_text("four"));
        // the whole history is still in the file, and the listing counts it (not the
        // summary): 7 messages, 4 prompts
        let text = fs::read_to_string(r.cp.session_dir().join(CONVERSATION_FILE)).unwrap();
        assert_eq!(text.lines().count(), 8);
        for (line, m) in text.lines().zip(first.iter()) {
            assert_eq!(line, serde_json::to_string(m).unwrap());
        }
        let c = r.store.list()[0].conversation.unwrap();
        assert_eq!((c.messages, c.turns), (7, 4));
        // loading is repeatable and changes nothing
        assert_eq!(r.store.load_conversation("s1").unwrap(), loaded);
        assert_eq!(
            fs::read_to_string(r.cp.session_dir().join(CONVERSATION_FILE)).unwrap(),
            text
        );
    }

    #[test]
    fn appending_after_a_resume_and_compacting_again_replays_in_order() {
        let r = rig();
        write_compacted(&r);
        // a new process opens the file, adds a turn and compacts the view it had
        let w = ConversationWriter::open(r.cp.session_dir()).unwrap();
        w.append(&reply("a4"));
        w.append(&Message::user_text("five"));
        w.append(&reply("a5"));
        // view is [sum, ack, two, a2, three, a3, four, a4, five, a5]: keep the last 2
        w.append_compaction(&compaction("SUM2", 2));
        let loaded = r.store.load_conversation("s1").unwrap();
        assert_eq!(loaded.len(), 1 + 1 + 2);
        assert!(loaded[0].text().ends_with("SUM2"));
        assert_eq!(loaded[2], Message::user_text("five"));
        assert_eq!(loaded[3], reply("a5"));
        let c = r.store.list()[0].conversation.unwrap();
        assert_eq!((c.messages, c.turns), (10, 5));
    }

    #[test]
    fn files_from_before_compaction_load_as_they_always_did() {
        let r = rig();
        let path = r.cp.session_dir().join(CONVERSATION_FILE);
        let result = "{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t\",\"content\":\"x\",\"is_error\":false}]}\n";
        fs::write(&path, format!("{GOOD}{result}{GOOD}")).unwrap();
        let loaded = r.store.load_conversation("s1").unwrap();
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].text(), "hi");
    }

    #[test]
    fn a_build_that_predates_compaction_can_still_read_the_file() {
        let r = rig();
        write_compacted(&r);
        let text = fs::read_to_string(r.cp.session_dir().join(CONVERSATION_FILE)).unwrap();
        // what an older `parse_lines` does with each line: read it as a plain message
        let old: Vec<Message> = text
            .lines()
            .map(|l| serde_json::from_str(l).expect("older readers accept every line"))
            .collect();
        assert_eq!(old.len(), 8);
        assert!(old[6].text().ends_with("SUM"));
    }

    #[test]
    fn text_that_looks_like_the_compaction_key_is_still_just_text() {
        let r = rig();
        let w = ConversationWriter::open(r.cp.session_dir()).unwrap();
        let tricky = Message::user_text(r#"x","compaction":{"kept":0}}"#);
        w.append(&tricky);
        w.append(&reply("ok"));
        let loaded = r.store.load_conversation("s1").unwrap();
        assert_eq!(loaded, vec![tricky, reply("ok")]);
        let c = r.store.list()[0].conversation.unwrap();
        assert_eq!((c.messages, c.turns), (2, 1));
    }

    #[test]
    fn a_torn_compaction_line_is_dropped_like_any_torn_line() {
        let r = rig();
        write_compacted(&r);
        let path = r.cp.session_dir().join(CONVERSATION_FILE);
        let mut text = fs::read_to_string(&path).unwrap();
        // cut the last (message) line, then also tear the compaction line before it
        let compaction_at = text.find(r#","compaction":{"#).unwrap();
        text.truncate(compaction_at + 20);
        fs::write(&path, &text).unwrap();
        let loaded = r.store.load_conversation_checked("s1").unwrap();
        assert_eq!(loaded.messages.len(), 6, "back to the full history");
        assert_eq!(loaded.warnings.len(), 1);
        // and what follows appends cleanly
        let w = ConversationWriter::open(r.cp.session_dir()).unwrap();
        w.append(&Message::user_text("again"));
        assert_eq!(r.store.load_conversation("s1").unwrap().len(), 7);
    }

    #[test]
    fn a_damaged_compaction_line_in_the_middle_is_an_error_with_its_number() {
        let r = rig();
        let path = r.cp.session_dir().join(CONVERSATION_FILE);
        let bad = "{\"role\":\"user\",\"content\":[],\"compaction\":{\"kept\":\"x\"}}\n";
        fs::write(&path, format!("{GOOD}{bad}{GOOD}")).unwrap();
        let err = r.store.load_conversation("s1").unwrap_err().to_string();
        assert!(err.contains("line 2"), "{err}");
    }

    #[test]
    fn a_compaction_is_noted_in_the_session_log() {
        let r = rig();
        write_compacted(&r);
        let log = fs::read_to_string(r.cp.session_dir().join(LOG_FILE)).unwrap();
        let line = log.lines().find(|l| l.contains("compaction")).unwrap();
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(
            (
                v["event"].as_str(),
                v["tokens_before"].as_u64(),
                v["tokens_after"].as_u64()
            ),
            (Some("compaction"), Some(900), Some(100))
        );
    }

    #[test]
    fn scanned_counts_leave_the_summary_out() {
        let r = rig();
        write_compacted(&r);
        // a session whose metadata has no counts is scanned
        update_meta_in(r.cp.session_dir(), |m| {
            m.conversation_messages = None;
            m.conversation_turns = None;
        })
        .unwrap();
        let c = r.store.list()[0].conversation.unwrap();
        assert_eq!((c.messages, c.turns), (7, 4));
    }

    const GOOD: &str = "{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}]}\n";

    #[test]
    fn corrupt_line_in_the_middle_is_an_error_with_its_number() {
        let r = rig();
        fs::write(
            r.cp.session_dir().join(CONVERSATION_FILE),
            format!("{GOOD}not json\n{GOOD}"),
        )
        .unwrap();
        let err = r.store.load_conversation("s1").unwrap_err().to_string();
        assert!(
            err.contains("line 2") && err.contains("only a damaged last line"),
            "{err}"
        );
    }

    /// A process that died while writing leaves a last line without its newline, or a
    /// complete-looking line that is not JSON. Either is dropped, saved aside and reported,
    /// and the session can be resumed and continued.
    #[test]
    fn a_torn_last_line_is_backed_up_dropped_and_reported() {
        for (name, tail) in [
            (
                "cut short",
                "{\"role\":\"assistant\",\"content\":[{\"type\":\"te",
            ),
            (
                "valid but unterminated",
                "{\"role\":\"assistant\",\"content\":[]}",
            ),
            ("garbage with newline", "{\"role\":\"assi}\n"),
        ] {
            let r = rig();
            let path = r.cp.session_dir().join(CONVERSATION_FILE);
            fs::write(&path, format!("{GOOD}{GOOD}{tail}")).unwrap();
            let loaded = r.store.load_conversation_checked("s1").unwrap();
            assert_eq!(loaded.messages.len(), 2, "{name}");
            assert_eq!(loaded.warnings.len(), 1, "{name}");
            assert!(loaded.warnings[0].contains("incomplete"), "{name}");
            // the file now ends after the last good line, and the tail was kept
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                format!("{GOOD}{GOOD}"),
                "{name}"
            );
            let backups: Vec<_> = fs::read_dir(r.cp.session_dir())
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().contains(".torn-"))
                .collect();
            assert_eq!(backups.len(), 1, "{name}");
            assert_eq!(
                fs::read_to_string(backups[0].path()).unwrap(),
                tail,
                "{name}"
            );
            // loading again finds nothing more to repair, and appending works
            assert!(
                r.store
                    .load_conversation_checked("s1")
                    .unwrap()
                    .warnings
                    .is_empty()
            );
            let w = ConversationWriter::open(r.cp.session_dir()).unwrap();
            w.append(&Message::user_text("next"));
            assert_eq!(r.store.load_conversation("s1").unwrap().len(), 3, "{name}");
            assert_eq!(
                r.store.list()[0].conversation.unwrap().messages,
                3,
                "{name}"
            );
        }
    }

    /// Opening to append must repair a torn tail the way loading does, so that the broken
    /// line never ends up in the middle of the file.
    #[test]
    fn writing_after_a_torn_tail_leaves_a_file_that_loads() {
        for (name, tail) in [
            ("cut short", "{\"role\":\"us"),
            (
                "valid but unterminated",
                "{\"role\":\"user\",\"content\":[]}",
            ),
            ("no good line before it", ""),
        ] {
            let r = rig();
            let path = r.cp.session_dir().join(CONVERSATION_FILE);
            let head = if name == "no good line before it" {
                ""
            } else {
                GOOD
            };
            let tail = if tail.is_empty() { "{\"ro" } else { tail };
            fs::write(&path, format!("{head}{tail}")).unwrap();
            let w = ConversationWriter::open(r.cp.session_dir()).unwrap();
            w.append(&Message::user_text("next"));
            let loaded = r.store.load_conversation_checked("s1").unwrap();
            assert!(loaded.warnings.is_empty(), "{name}: {:?}", loaded.warnings);
            let expect = usize::from(!head.is_empty()) + 1;
            assert_eq!(loaded.messages.len(), expect, "{name}");
            assert!(
                loaded.messages[expect - 1].text().contains("next"),
                "{name}"
            );
            let saved: Vec<_> = fs::read_dir(r.cp.session_dir())
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().contains(".torn-"))
                .map(|e| fs::read_to_string(e.path()).unwrap())
                .collect();
            assert_eq!(saved, [tail], "{name}");
        }
    }

    #[test]
    fn the_writer_stops_after_its_first_error_and_reports_it_once() {
        if !Path::new("/dev/full").exists() {
            return;
        }
        let r = rig();
        let path = r.cp.session_dir().join(CONVERSATION_FILE);
        std::os::unix::fs::symlink("/dev/full", &path).unwrap();
        let w = ConversationWriter::open(r.cp.session_dir()).unwrap();
        w.append(&Message::user_text("one"));
        let err = w.take_error().expect("the failure is reported");
        assert!(err.contains("cannot save the conversation"), "{err}");
        // nothing else is attempted, and nothing more is reported
        w.append(&Message::user_text("two"));
        assert!(w.take_error().is_none());
        assert!(w.failed.load(Ordering::Relaxed));
        assert_eq!(r.store.meta("s1").unwrap().conversation_messages, None);
    }

    /// Sessions recorded before the counts were kept in the metadata are counted by
    /// scanning the file, and the counts then follow appends.
    #[test]
    fn sessions_without_counts_in_meta_are_scanned_and_then_tracked() {
        let r = rig();
        let path = r.cp.session_dir().join(CONVERSATION_FILE);
        let result = "{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t\",\"content\":\"x\",\"is_error\":false}]}\n";
        fs::write(&path, format!("{GOOD}{result}{GOOD}")).unwrap();
        assert_eq!(r.store.meta("s1").unwrap().conversation_messages, None);
        let c = r.store.list()[0].conversation.unwrap();
        assert_eq!((c.messages, c.turns), (3, 2));
        let w = ConversationWriter::open(r.cp.session_dir()).unwrap();
        w.append(&Message::user_text("more"));
        let meta = r.store.meta("s1").unwrap();
        assert_eq!(
            (meta.conversation_messages, meta.conversation_turns),
            (Some(4), Some(3))
        );
        let c = r.store.list()[0].conversation.unwrap();
        assert_eq!((c.messages, c.turns), (4, 3));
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

    type Maker = fn(&Path) -> bool;

    /// A conversation file that is a symlink to an endless device or a FIFO is an error,
    /// not a hang or an out-of-memory.
    #[cfg(unix)]
    #[test]
    fn special_files_are_refused_not_read() {
        let r = rig();
        let path = r.cp.session_dir().join(CONVERSATION_FILE);
        // (how to put the special file at the path, the thing it needs to exist)
        let makers: [(&str, Maker); 2] = [
            ("dev_zero", |p| {
                Path::new("/dev/zero").exists()
                    && std::os::unix::fs::symlink("/dev/zero", p).is_ok()
            }),
            ("fifo", |p| {
                std::process::Command::new("mkfifo")
                    .arg(p)
                    .status()
                    .is_ok_and(|s| s.success())
            }),
        ];
        for (name, make) in makers {
            let _ = fs::remove_file(&path);
            if !make(&path) {
                eprintln!("skipping {name}: cannot create it here");
                continue;
            }
            let err = r.store.load_conversation("s1").unwrap_err().to_string();
            assert!(err.contains("not a regular file"), "{name}: {err}");
        }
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

    /// Checkpoints belong to tool batches, not to conversation messages, so a compaction
    /// that drops the messages of an edit does not take its undo with it.
    #[test]
    fn undo_still_works_for_edits_made_before_a_compaction() {
        let r = rig();
        let w = ConversationWriter::open(r.cp.session_dir()).unwrap();
        let file = r.ws.join("a.txt");
        fs::write(&file, "old").unwrap();
        w.append(&Message::user_text("edit a.txt"));
        r.cp.begin_turn();
        r.cp.before_write(&file).unwrap();
        fs::write(&file, "new").unwrap();
        for m in [reply("edited"), Message::user_text("two"), reply("b")] {
            w.append(&m);
        }
        // everything above is summarized away, only the last exchange is kept
        w.append_compaction(&compaction("edited a.txt", 2));
        let view = r.store.load_conversation("s1").unwrap();
        assert!(view.iter().all(|m| m.text() != "edit a.txt"));

        let plan = r.store.plan_undo("s1", 1, &r.ws).unwrap();
        r.store.apply_undo(&plan, true).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "old");
        // and the model is told, in the next prompt, as usual
        let note = r.store.undo_note("s1").unwrap();
        assert_eq!(note.turns, 1);
        w.append(&user_turn("go on", Some(&note.text(&r.ws))));
        r.store.mark_undo_noted("s1", &note);
        assert!(r.store.undo_note("s1").is_none());
        // new checkpoints continue after the old ones
        r.cp.begin_turn();
        r.cp.before_write(&file).unwrap();
        fs::write(&file, "again").unwrap();
        assert_eq!(r.store.plan_undo("s1", 1, &r.ws).unwrap().turns.len(), 1);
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
