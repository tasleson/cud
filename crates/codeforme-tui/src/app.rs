//! The state of the interactive session and how events change it.
//!
//! [`App::update`] takes one [`Event`] and returns the [`Effect`]s the I/O loop must carry
//! out (start a turn, cancel it, answer a permission question, quit). It does no I/O of its
//! own and never looks at the terminal, so the whole behavior can be tested by feeding it
//! events. Drawing happens elsewhere, from a shared reference to this state.

use crate::context_view::{ContextLine, ContextView, context_lines};
use crate::render::{RenderCache, transcript_text};
use crate::selection::{Pos, Selection};
use crate::status::Status;
use codeforme_core::{
    AgentEvent, ContentBlock, FinishReason, INTERRUPTED_RESULT, Message, Role, UNDO_NOTE_PREFIX,
    VerdictOutcome, VerdictReport, is_summary_ack, is_summary_text, plural,
};
use codeforme_perm::{Answer, describe};
use codeforme_usage::count;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui_textarea::{TextArea, WrapMode};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Lines moved by one turn of the mouse wheel.
pub const WHEEL_LINES: usize = 3;
/// Most characters of a tool call's one-line summary.
const SUMMARY_MAX_CHARS: usize = 100;
/// How long a permission prompt ignores keys after it opens. The input box takes typing
/// while a turn runs, so without this a word half typed when the prompt appears would answer it.
pub const MODAL_KEY_GUARD: Duration = Duration::from_millis(300);
/// A key typed this recently before a prompt opened means the user is mid-typing.
const RECENT_TYPING: Duration = Duration::from_millis(150);
/// The longer guard for a prompt that opened while the user was typing.
const MODAL_KEY_GUARD_TYPING: Duration = Duration::from_millis(600);
/// A key dropped by the guard restarts it, but never beyond this long after the prompt opened,
/// so a held-down key cannot lock the prompt for good.
const MODAL_KEY_GUARD_MAX: Duration = Duration::from_millis(1000);
/// Prompts remembered for Up/Down recall.
const HISTORY_MAX: usize = 200;
/// Keys of the arguments worth showing in a tool call's summary, in order of preference.
const KEY_ARGUMENTS: [&str; 6] = ["path", "pattern", "command", "query", "url", "glob"];
pub const SPINNER_FRAMES: [&str; 10] = [
    "\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}", "\u{2827}",
    "\u{2807}", "\u{280f}",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

/// A line of the transcript that is not part of the conversation: a warning from a tool,
/// a stop reason, a command's output.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Notice {
    pub level: NoticeLevel,
    pub text: String,
}

impl Notice {
    pub fn new(level: NoticeLevel, text: impl Into<String>) -> Notice {
        Notice {
            level,
            text: text.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Hash)]
pub struct ToolEntry {
    pub id: String,
    pub name: String,
    /// One line: the tool and its key argument.
    pub summary: String,
    /// What an edit would do, as `+`/`-` lines, for expanded entries.
    pub preview: Option<String>,
    /// `(is_error, content)` once the tool finished.
    pub result: Option<(bool, String)>,
}

/// One block of the transcript.
#[derive(Debug, Clone, PartialEq, Hash)]
pub enum Entry {
    User(String),
    /// Assistant text, as Markdown; grows while streaming.
    Assistant(String),
    Thinking(String),
    Tool(ToolEntry),
    Notice(Notice),
}

/// What a resumed, compacted conversation shows where its summary is.
const SUMMARY_RESUMED_NOTICE: &str =
    "the earlier part of this conversation was compacted into a summary";

/// Reasoning effort levels `/effort` accepts.
pub const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// A slash command typed into the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Undo(usize),
    Sessions,
    Model(String),
    Effort(String),
    Provider(String),
    Usage,
    /// Show the conversation as the model sees it.
    Context,
    Review(Option<String>),
    /// Summarize the older turns now; the text, if any, says what to keep in detail.
    Compact(Option<String>),
    Clear,
    Quit,
}

pub struct CommandInfo {
    pub name: &'static str,
    pub usage: &'static str,
    pub help: &'static str,
    /// Allowed while a turn is running.
    pub while_busy: bool,
}

pub const COMMANDS: [CommandInfo; 12] = [
    CommandInfo {
        name: "help",
        usage: "/help",
        help: "show the commands and keys",
        while_busy: true,
    },
    CommandInfo {
        name: "undo",
        usage: "/undo [N]",
        help: "undo the file changes of the last N turns (asks first)",
        while_busy: false,
    },
    CommandInfo {
        name: "sessions",
        usage: "/sessions",
        help: "list recent sessions",
        while_busy: true,
    },
    CommandInfo {
        name: "model",
        usage: "/model <name>",
        help: "switch model for the next request",
        while_busy: false,
    },
    CommandInfo {
        name: "effort",
        usage: "/effort <level>",
        help: "reasoning effort: low, medium, high, xhigh, max",
        while_busy: false,
    },
    CommandInfo {
        name: "provider",
        usage: "/provider <name>",
        help: "switch provider (anthropic, openai, or from the config)",
        while_busy: false,
    },
    CommandInfo {
        name: "usage",
        usage: "/usage",
        help: "today's token and cost table",
        while_busy: true,
    },
    CommandInfo {
        name: "context",
        usage: "/context",
        help: "show the system prompt, tools and messages the model sees, as text",
        // the running turn owns the conversation, so it cannot be read until the turn ends
        while_busy: false,
    },
    CommandInfo {
        name: "review",
        usage: "/review [range]",
        help: "read-only review of the uncommitted changes, or of a range such as main..HEAD",
        while_busy: false,
    },
    CommandInfo {
        name: "compact",
        usage: "/compact [focus]",
        help: "replace older turns with a summary to free context; the focus says what to keep",
        while_busy: false,
    },
    CommandInfo {
        name: "clear",
        usage: "/clear",
        help: "start a new session",
        while_busy: false,
    },
    CommandInfo {
        name: "quit",
        usage: "/quit",
        help: "leave (also Ctrl-D)",
        while_busy: true,
    },
];

const KEYS_HELP: &str = "\
Enter sends; Alt+Enter / Shift+Enter: newline; Esc clears the input
Up/Down at the first/last line recall earlier prompts; Tab completes
PageUp/PageDown, mouse wheel: scroll
Mouse drag: select text and copy it (Shift+drag: the terminal's own selection)
Ctrl-T: show/hide thinking; Ctrl-O: expand/collapse tool results
Ctrl-C: cancel the turn (twice: quit); on an empty prompt: quit
Ctrl-D: quit
Permission questions: y yes, n no, a always (if offered), Esc deny";

/// Parse a line typed into the input. `Ok(None)` means it is not a command but a prompt
/// (it does not start with `/`, or starts with a path such as `/etc/hosts`).
pub fn parse_command(input: &str) -> Result<Option<Command>, String> {
    let line = input.trim();
    let Some(rest) = line.strip_prefix('/') else {
        return Ok(None);
    };
    let (name, arg) = match rest.split_once(char::is_whitespace) {
        Some((n, a)) => (n, a.trim()),
        None => (rest, ""),
    };
    if name.is_empty() || name.contains('/') {
        return Ok(None);
    }
    let usage = |name: &str| {
        COMMANDS
            .iter()
            .find(|c| c.name == name)
            .map_or(String::new(), |c| format!("usage: {}", c.usage))
    };
    let no_args = |cmd: Command, name: &str| {
        if arg.is_empty() {
            Ok(Some(cmd))
        } else {
            Err(usage(name))
        }
    };
    let one_arg = |build: fn(String) -> Command, name: &str| {
        if arg.is_empty() || arg.contains(char::is_whitespace) {
            Err(usage(name))
        } else {
            Ok(Some(build(arg.to_string())))
        }
    };
    match name {
        "help" | "?" => no_args(Command::Help, "help"),
        "sessions" => no_args(Command::Sessions, "sessions"),
        "usage" => no_args(Command::Usage, "usage"),
        "context" => no_args(Command::Context, "context"),
        "clear" => no_args(Command::Clear, "clear"),
        "quit" | "exit" => no_args(Command::Quit, "quit"),
        "undo" => match arg {
            "" => Ok(Some(Command::Undo(1))),
            n => n
                .parse::<usize>()
                .ok()
                .filter(|n| *n > 0)
                .map(|n| Some(Command::Undo(n)))
                .ok_or_else(|| usage("undo")),
        },
        "review" if arg.contains(char::is_whitespace) => Err(usage("review")),
        "review" => Ok(Some(Command::Review(
            (!arg.is_empty()).then(|| arg.to_string()),
        ))),
        "compact" => Ok(Some(Command::Compact(
            (!arg.is_empty()).then(|| arg.to_string()),
        ))),
        "model" => one_arg(Command::Model, "model"),
        "provider" => one_arg(Command::Provider, "provider"),
        "effort" => {
            if EFFORT_LEVELS.contains(&arg) {
                Ok(Some(Command::Effort(arg.to_string())))
            } else {
                Err(format!("usage: /effort <{}>", EFFORT_LEVELS.join("|")))
            }
        }
        other => Err(format!("unknown command /{other} (try /help)")),
    }
}

/// What Tab does to the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Completion {
    /// Nothing to complete.
    None,
    /// Replace the input with this.
    Replace(String),
    /// Several commands match; the input may be extended to their common prefix.
    Choices { prefix: String, names: Vec<String> },
}

/// Complete a command name, or the level after `/effort `.
pub fn complete(input: &str) -> Completion {
    let Some(rest) = input.strip_prefix('/') else {
        return Completion::None;
    };
    if let Some(arg) = rest.strip_prefix("effort ") {
        let hits: Vec<&str> = EFFORT_LEVELS
            .iter()
            .copied()
            .filter(|l| l.starts_with(arg.trim_start()))
            .collect();
        return match hits.as_slice() {
            [one] => Completion::Replace(format!("/effort {one}")),
            _ => Completion::None,
        };
    }
    if rest.contains(char::is_whitespace) {
        return Completion::None;
    }
    let names: Vec<&str> = COMMANDS
        .iter()
        .map(|c| c.name)
        .filter(|n| n.starts_with(rest))
        .collect();
    match names.as_slice() {
        [] => Completion::None,
        [one] => Completion::Replace(format!("/{one} ")),
        many => {
            let mut common = many[0].to_string();
            for n in &many[1..] {
                while !n.starts_with(&common) {
                    common.pop();
                }
            }
            Completion::Choices {
                prefix: format!("/{common}"),
                names: many.iter().map(|n| format!("/{n}")).collect(),
            }
        }
    }
}

/// A permission question from the agent, shown as a modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionPrompt {
    /// Identifies the question when answering.
    pub id: u64,
    pub tool: String,
    pub summary: String,
    pub preview: Option<String>,
    /// What answering "always" would allow; `None` when not offered.
    pub always: Option<String>,
    /// The sandbox the call would run under.
    pub sandbox: Option<String>,
}

/// What undoing would do, for the confirmation modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoPreview {
    /// The plan: files to restore or delete.
    pub text: String,
    /// Some files changed since the agent wrote them; confirming discards those changes.
    pub needs_force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Modal {
    Permission {
        prompt: PermissionPrompt,
        /// Lines scrolled down in the body.
        scroll: usize,
    },
    Undo {
        steps: usize,
        preview: UndoPreview,
        scroll: usize,
    },
    /// The conversation as text, for reading only (`/context`).
    Context {
        lines: Vec<ContextLine>,
        scroll: usize,
    },
}

/// Something the loop must do because of an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    SendPrompt(String),
    /// Start a turn that reviews the uncommitted changes (`None`) or a revision range. It
    /// may only inspect; the loop builds the prompt.
    Review {
        range: Option<String>,
    },
    /// Summarize the older turns. The loop answers with [`Event::TurnFinished`], and the
    /// result shows as agent events.
    Compact {
        focus: Option<String>,
    },
    /// Cancel the running turn (and whatever question it has open).
    CancelTurn,
    AnswerPermission {
        id: u64,
        answer: Answer,
    },
    /// Work out what undoing the last `steps` turns would do; answered with
    /// [`Event::UndoPlan`].
    PlanUndo {
        steps: usize,
    },
    ApplyUndo {
        steps: usize,
        force: bool,
    },
    ListSessions,
    ShowUsage,
    /// Answered with [`Event::Context`], or a notice when there is no conversation to read.
    ShowContext,
    /// Put the text on the system clipboard.
    CopyToClipboard(String),
    SetModel(String),
    SetEffort(String),
    SetProvider(String),
    /// Start a new session (the screen is already cleared).
    NewSession,
    Quit,
}

pub enum Event {
    Key(KeyEvent),
    Mouse(MouseEvent),
    Paste(String),
    Resize(u16, u16),
    /// A fixed beat for the spinner.
    Tick,
    Agent(AgentEvent),
    Notice(Notice),
    Permission(PermissionPrompt),
    /// The question `id` was withdrawn (the turn was cancelled).
    PermissionClosed(u64),
    /// The turn ended: how, or the error that stopped it.
    TurnFinished(Result<FinishReason, String>),
    /// The answer to [`Effect::PlanUndo`].
    UndoPlan {
        steps: usize,
        result: Result<UndoPreview, String>,
    },
    /// The answer to [`Effect::ShowContext`]: the request the next turn would send.
    Context(Box<ContextView>),
    /// Provider, model or effort changed.
    Settings {
        provider: String,
        model: String,
        effort: String,
    },
}

/// What is happening while a turn runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Busy {
    /// Ctrl-C was pressed; waiting for the turn to wind down.
    pub cancelling: bool,
}

/// How the transcript was last laid out, reported back by the renderer so scrolling can
/// stay in range.
#[derive(Debug, Clone, Copy, Default)]
pub struct ViewMetrics {
    pub total_lines: usize,
    pub height: usize,
    /// Where the transcript was drawn, and its first line shown, so that a mouse position
    /// can be mapped to the text under it.
    pub area: Rect,
    pub top: usize,
}

pub struct App {
    pub entries: Vec<Entry>,
    pub input: TextArea<'static>,
    pub status: Status,
    pub modal: Option<Modal>,
    pub busy: Option<Busy>,
    /// When the running turn was submitted (the time of the event that did it).
    turn_started: Option<Instant>,
    /// A summary request is running (compaction), which the status bar says.
    pub compacting: bool,
    pub show_thinking: bool,
    pub expand_tools: bool,
    pub spinner: usize,
    pub should_quit: bool,
    /// First visible transcript line while the user has scrolled back; `None` follows the
    /// newest output.
    pub scroll_top: Option<usize>,
    pub view: Cell<ViewMetrics>,
    /// The text selected with the mouse, kept until the next click or key.
    pub selection: Option<Selection>,
    /// Rendered transcript lines, kept between frames.
    pub render_cache: RefCell<RenderCache>,
    /// How the open modal's body was last laid out, so its scrolling stays in range.
    pub modal_view: Cell<ViewMetrics>,
    /// The `/context` body wrapped for a width, so that scrolling does not redo it.
    pub context_cache: RefCell<Option<(usize, Vec<ratatui::text::Line<'static>>)>>,
    workspace: PathBuf,
    /// The time of the event being handled, and when the open modal appeared.
    now: Instant,
    modal_opened: Instant,
    /// Keys to a permission prompt are dropped until this time.
    modal_guard_until: Instant,
    /// When the last key reached the input box (no modal open).
    last_typed: Option<Instant>,
    queued: VecDeque<PermissionPrompt>,
    history: Vec<String>,
    /// Position in `history` while recalling, and the text typed before recalling started.
    recall: Option<(usize, String)>,
}

fn new_input() -> TextArea<'static> {
    let mut t = TextArea::default();
    t.set_wrap_mode(WrapMode::WordOrGlyph);
    t.set_cursor_line_style(ratatui::style::Style::default());
    t
}

fn ctrl(key: &KeyEvent, c: char) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char(c)
}

/// What the transcript says about a classifier verdict: blocks and trouble, not the many
/// calls it let through.
fn verdict_notice(v: &VerdictReport) -> Option<(NoticeLevel, String)> {
    let what = one_line(&v.summary);
    let reason = one_line(&v.reason);
    match v.outcome {
        VerdictOutcome::Allow => None,
        VerdictOutcome::Block => Some((
            NoticeLevel::Warning,
            format!("auto mode blocked {what}: {reason}"),
        )),
        VerdictOutcome::Error => Some((
            NoticeLevel::Warning,
            format!("auto mode could not judge {what}: {reason}"),
        )),
        VerdictOutcome::Escalated => Some((
            NoticeLevel::Info,
            format!("auto mode asks you about {what}: {reason}"),
        )),
    }
}

/// First line of `s`, with newlines flattened and clipped.
fn one_line(s: &str) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    codeforme_core::clip(&flat, SUMMARY_MAX_CHARS)
}

/// The key argument of a tool call, for tools `describe` has no special case for.
fn key_argument(input: &Value) -> Option<String> {
    let obj = input.as_object()?;
    KEY_ARGUMENTS
        .iter()
        .find_map(|k| obj.get(*k)?.as_str())
        .or_else(|| obj.values().find_map(Value::as_str))
        .map(one_line)
}

impl App {
    pub fn new(status: Status, workspace: PathBuf) -> App {
        App {
            entries: Vec::new(),
            input: new_input(),
            status,
            modal: None,
            busy: None,
            turn_started: None,
            compacting: false,
            show_thinking: false,
            expand_tools: false,
            spinner: 0,
            should_quit: false,
            scroll_top: None,
            view: Cell::new(ViewMetrics::default()),
            selection: None,
            render_cache: RefCell::default(),
            modal_view: Cell::new(ViewMetrics::default()),
            context_cache: RefCell::new(None),
            workspace,
            now: Instant::now(),
            modal_opened: Instant::now(),
            modal_guard_until: Instant::now(),
            last_typed: None,
            queued: VecDeque::new(),
            history: Vec::new(),
            recall: None,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy.is_some()
    }

    /// A turn (or a compaction or review, which run like one) begins.
    fn begin_turn(&mut self) {
        self.busy = Some(Busy::default());
        self.turn_started = Some(self.now);
        self.status.turn_started();
    }

    /// How long the running turn has been going, as of the latest event (the spinner's
    /// tick keeps it moving).
    pub fn turn_elapsed(&self) -> Option<Duration> {
        self.busy?;
        Some(self.now.saturating_duration_since(self.turn_started?))
    }

    pub fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.entries.push(Entry::Notice(Notice::new(level, text)));
    }

    /// The current input text.
    pub fn input_text(&self) -> String {
        self.input.lines().join("\n")
    }

    pub fn set_input(&mut self, text: &str) {
        let mut t = new_input();
        t.insert_str(text);
        self.input = t;
    }

    /// Show an earlier conversation, e.g. when resuming a session.
    ///
    /// The note about undone changes, which is stored as text of the user's message, is a
    /// notice here and not something the user typed. A turn cancelled during a tool call
    /// is followed by the same "interrupted" notice the live screen showed. One cancelled
    /// while only text was streaming leaves no marker on disk (the partial text is an
    /// ordinary assistant message), so there the notice is only shown live.
    pub fn load_history(&mut self, messages: &[Message]) {
        for m in messages {
            let mut interrupted = false;
            for block in &m.content {
                match (m.role, block) {
                    (Role::User, ContentBlock::Text { text })
                        if text.starts_with(UNDO_NOTE_PREFIX) =>
                    {
                        self.push_notice(NoticeLevel::Info, text.clone());
                    }
                    (Role::User, ContentBlock::Text { text }) if is_summary_text(text) => {
                        self.push_notice(NoticeLevel::Info, SUMMARY_RESUMED_NOTICE);
                    }
                    (Role::Assistant, _) if is_summary_ack(m) => {}
                    (Role::User, ContentBlock::Text { text }) => {
                        self.entries.push(Entry::User(text.clone()));
                    }
                    (Role::Assistant, ContentBlock::Text { text }) => {
                        self.append_assistant(text);
                    }
                    (_, ContentBlock::Thinking { thinking, .. }) => {
                        self.entries.push(Entry::Thinking(thinking.clone()));
                    }
                    (_, ContentBlock::ToolUse { id, name, input }) => {
                        self.entries
                            .push(Entry::Tool(self.tool_entry(id, name, input)));
                    }
                    (
                        _,
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                        },
                    ) => {
                        interrupted |= content == INTERRUPTED_RESULT;
                        self.finish_tool(tool_use_id, *is_error, content);
                    }
                    _ => {}
                }
            }
            if interrupted && let Some(text) = FinishReason::Cancelled.notice() {
                self.push_notice(NoticeLevel::Info, text);
            }
        }
    }

    fn tool_entry(&self, id: &str, name: &str, input: &Value) -> ToolEntry {
        let req = describe(name, input, &self.workspace);
        let summary = if req.summary != name {
            one_line(&req.summary)
        } else {
            match key_argument(input) {
                Some(arg) => format!("{name} {arg}"),
                None => name.to_string(),
            }
        };
        ToolEntry {
            id: id.into(),
            name: name.into(),
            summary,
            preview: req.preview,
            result: None,
        }
    }

    fn finish_tool(&mut self, id: &str, is_error: bool, content: &str) {
        let found = self.entries.iter_mut().rev().find_map(|e| match e {
            Entry::Tool(t) if t.id == id => Some(t),
            _ => None,
        });
        if let Some(t) = found {
            t.result = Some((is_error, content.to_string()));
        }
    }

    fn append_assistant(&mut self, text: &str) {
        match self.entries.last_mut() {
            Some(Entry::Assistant(s)) => s.push_str(text),
            _ => self.entries.push(Entry::Assistant(text.into())),
        }
    }

    fn append_thinking(&mut self, text: &str) {
        match self.entries.last_mut() {
            Some(Entry::Thinking(s)) => s.push_str(text),
            _ => self.entries.push(Entry::Thinking(text.into())),
        }
    }

    /// What the status bar says while a turn runs.
    pub fn busy_label(&self) -> Option<String> {
        let busy = self.busy?;
        if busy.cancelling {
            return Some("cancelling\u{2026}".into());
        }
        if matches!(self.modal, Some(Modal::Permission { .. })) {
            return Some("waiting for your answer".into());
        }
        if self.compacting {
            return Some("compacting\u{2026}".into());
        }
        let running: Vec<&str> = self
            .entries
            .iter()
            .rev()
            .take_while(|e| !matches!(e, Entry::User(_)))
            .filter_map(|e| match e {
                Entry::Tool(t) if t.result.is_none() => Some(t.name.as_str()),
                _ => None,
            })
            .collect();
        Some(match running.as_slice() {
            [] if matches!(self.entries.last(), Some(Entry::Assistant(_))) => {
                "responding\u{2026}".into()
            }
            [] => "thinking\u{2026}".into(),
            [one] => format!("running {one}\u{2026}"),
            many => format!("running {} tools\u{2026}", many.len()),
        })
    }

    /// Apply one event; the returned effects are for the caller to carry out, in order.
    pub fn update(&mut self, event: Event) -> Vec<Effect> {
        self.update_at(event, Instant::now())
    }

    /// [`App::update`] with the time of the event given, so the key guard can be tested
    /// without sleeping.
    pub fn update_at(&mut self, event: Event, now: Instant) -> Vec<Effect> {
        self.now = now;
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                self.selection = None;
                self.on_key(key)
            }
            Event::Key(_) => Vec::new(),
            Event::Mouse(m) => self.on_mouse(m),
            Event::Paste(text) => {
                if self.modal.is_none() {
                    self.input
                        .insert_str(text.replace("\r\n", "\n").replace('\r', "\n"));
                }
                Vec::new()
            }
            Event::Resize(..) => {
                // the lines are wrapped again, so the positions mean something else
                self.selection = None;
                Vec::new()
            }
            Event::Tick => {
                if self.busy.is_some() {
                    self.spinner = (self.spinner + 1) % SPINNER_FRAMES.len();
                }
                Vec::new()
            }
            Event::Agent(ev) => {
                self.on_agent(ev);
                Vec::new()
            }
            Event::Notice(n) => {
                self.entries.push(Entry::Notice(n));
                Vec::new()
            }
            Event::Permission(prompt) => {
                match self.modal {
                    None => {
                        self.modal = Some(Modal::Permission { prompt, scroll: 0 });
                        self.start_key_guard();
                        self.modal_view.set(ViewMetrics::default());
                    }
                    Some(_) => self.queued.push_back(prompt),
                }
                Vec::new()
            }
            Event::PermissionClosed(id) => {
                self.queued.retain(|p| p.id != id);
                if matches!(&self.modal, Some(Modal::Permission { prompt, .. }) if prompt.id == id)
                {
                    self.next_modal();
                }
                Vec::new()
            }
            Event::UndoPlan { steps, result } => {
                match result {
                    Ok(preview) if self.modal.is_none() => {
                        self.modal = Some(Modal::Undo {
                            steps,
                            preview,
                            scroll: 0,
                        });
                        self.modal_opened = self.now;
                        self.modal_view.set(ViewMetrics::default());
                    }
                    Ok(_) => {}
                    Err(e) => self.push_notice(NoticeLevel::Error, e),
                }
                Vec::new()
            }
            Event::Context(request) => {
                if self.modal.is_none() {
                    self.modal = Some(Modal::Context {
                        lines: context_lines(&request),
                        scroll: 0,
                    });
                    *self.context_cache.borrow_mut() = None;
                    self.modal_opened = self.now;
                    self.modal_view.set(ViewMetrics::default());
                }
                Vec::new()
            }
            Event::Settings {
                provider,
                model,
                effort,
            } => {
                self.status.provider = provider;
                self.status.model = model;
                self.status.effort = effort;
                self.push_notice(
                    NoticeLevel::Info,
                    format!("now using {}", self.status.model_text()),
                );
                Vec::new()
            }
            Event::TurnFinished(result) => {
                if let Some(start) = self.turn_started.take() {
                    self.status
                        .turn_finished(self.now.saturating_duration_since(start));
                }
                self.busy = None;
                self.compacting = false;
                self.modal = None;
                self.queued.clear();
                match result {
                    Ok(finish) => {
                        if let Some(text) = finish.notice() {
                            let level = if finish == FinishReason::Cancelled {
                                NoticeLevel::Info
                            } else {
                                NoticeLevel::Warning
                            };
                            self.push_notice(level, text);
                        }
                    }
                    Err(e) => self.push_notice(NoticeLevel::Error, e),
                }
                Vec::new()
            }
        }
    }

    fn next_modal(&mut self) {
        self.modal = self
            .queued
            .pop_front()
            .map(|prompt| Modal::Permission { prompt, scroll: 0 });
        self.start_key_guard();
        self.modal_view.set(ViewMetrics::default());
    }

    /// A modal just opened: ignore keys for a while, longer when the user was typing.
    fn start_key_guard(&mut self) {
        let typing = self
            .last_typed
            .is_some_and(|t| self.now.saturating_duration_since(t) < RECENT_TYPING);
        self.modal_opened = self.now;
        self.modal_guard_until = self.now
            + if typing {
                MODAL_KEY_GUARD_TYPING
            } else {
                MODAL_KEY_GUARD
            };
    }

    /// Whether keys to the open permission prompt are being dropped at `now`.
    pub fn key_guard_active_at(&self, now: Instant) -> bool {
        matches!(self.modal, Some(Modal::Permission { .. })) && now < self.modal_guard_until
    }

    /// [`App::key_guard_active_at`] for the current time, for drawing.
    pub fn key_guard_active(&self) -> bool {
        self.key_guard_active_at(Instant::now())
    }

    fn on_agent(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::Text { text } => self.append_assistant(&text),
            AgentEvent::Thinking { text } => self.append_thinking(&text),
            AgentEvent::ToolCall { id, name, input } => {
                self.status.tool_called();
                let entry = self.tool_entry(&id, &name, &input);
                self.entries.push(Entry::Tool(entry));
            }
            AgentEvent::ToolResult {
                id,
                is_error,
                content,
                ..
            } => self.finish_tool(&id, is_error, &content),
            AgentEvent::Request { record } => self.status.record(&record),
            AgentEvent::Timing(t) => self.status.record_timing(t),
            AgentEvent::Verdict(v) => {
                if let Some((level, text)) = verdict_notice(&v) {
                    self.push_notice(level, text);
                }
            }
            AgentEvent::Injection { name, signals, .. } => self.push_notice(
                NoticeLevel::Warning,
                format!(
                    "output of {name} looks like a prompt injection ({}); the agent was told to treat it as data",
                    signals.join(", ")
                ),
            ),
            AgentEvent::CompactionStarted { .. } => self.compacting = true,
            AgentEvent::Compacted {
                automatic,
                tokens_before,
                tokens_after,
                replaced,
            } => {
                self.compacting = false;
                self.status.compacted(tokens_after);
                self.push_notice(
                    NoticeLevel::Info,
                    format!(
                        "conversation compacted{}: ~{} -> ~{} tokens ({replaced} message{} summarized)",
                        if automatic { " automatically" } else { "" },
                        count(tokens_before),
                        count(tokens_after),
                        plural(replaced)
                    ),
                );
            }
            AgentEvent::CompactionFailed { error } => {
                self.compacting = false;
                self.push_notice(
                    NoticeLevel::Warning,
                    format!("could not compact the conversation: {error}; going on with the full history"),
                );
            }
        }
    }

    // ---- scrolling -------------------------------------------------------------------

    fn max_top(&self) -> usize {
        let v = self.view.get();
        v.total_lines.saturating_sub(v.height)
    }

    fn page(&self) -> usize {
        self.view.get().height.saturating_sub(1).max(1)
    }

    pub fn scroll_up(&mut self, lines: usize) {
        let top = self.scroll_top.unwrap_or_else(|| self.max_top());
        self.scroll_top = Some(top.min(self.max_top()).saturating_sub(lines));
    }

    pub fn scroll_down(&mut self, lines: usize) {
        let Some(top) = self.scroll_top else { return };
        let new = top.saturating_add(lines);
        self.scroll_top = (new < self.max_top()).then_some(new);
    }

    // ---- mouse -----------------------------------------------------------------------

    fn on_mouse(&mut self, m: MouseEvent) -> Vec<Effect> {
        match m.kind {
            MouseEventKind::ScrollUp => self.scroll_up(WHEEL_LINES),
            MouseEventKind::ScrollDown => self.scroll_down(WHEEL_LINES),
            _ if self.modal.is_some() => {}
            MouseEventKind::Down(MouseButton::Left) => {
                let area = self.view.get().area;
                let inside = m.column >= area.x
                    && m.column < area.right()
                    && m.row >= area.y
                    && m.row < area.bottom();
                self.selection = inside.then(|| Selection::new(self.content_pos(m.column, m.row)));
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selection.is_some() => {
                let area = self.view.get().area;
                // past the edge the view follows, so the selection can grow beyond the screen
                if m.row < area.y {
                    self.scroll_up(1);
                } else if m.row >= area.bottom() {
                    self.scroll_down(1);
                }
                let cursor = self.content_pos(m.column, m.row);
                if let Some(sel) = &mut self.selection {
                    sel.cursor = cursor;
                    sel.dragged = true;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(sel) = self.selection.filter(|s| !s.is_empty()) {
                    let text = self.selected_text(&sel);
                    if !text.trim().is_empty() {
                        return vec![Effect::CopyToClipboard(text)];
                    }
                }
                self.selection = None;
            }
            _ => {}
        }
        Vec::new()
    }

    /// The first transcript line on screen, given the current scrolling.
    fn effective_top(&self) -> usize {
        let max_top = self.max_top();
        self.scroll_top.map_or(max_top, |t| t.min(max_top))
    }

    /// The transcript cell under a screen position, which is clamped into the transcript.
    pub fn content_pos(&self, column: u16, row: u16) -> Pos {
        let v = self.view.get();
        let a = v.area;
        let x = column.clamp(a.x, a.right().saturating_sub(1).max(a.x));
        let y = row.clamp(a.y, a.bottom().saturating_sub(1).max(a.y));
        let line = self.effective_top() + usize::from(y - a.y);
        Pos {
            line: line.min(v.total_lines.saturating_sub(1)),
            col: usize::from(x - a.x),
        }
    }

    fn selected_text(&self, sel: &Selection) -> String {
        let (start, end) = sel.ordered();
        let lines = transcript_text(
            self,
            self.view.get().area.width,
            start.line,
            end.line - start.line + 1,
        );
        sel.text(start.line, &lines)
    }

    // ---- keys ------------------------------------------------------------------------

    fn on_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if ctrl(&key, 'd') {
            return vec![Effect::Quit];
        }
        if ctrl(&key, 'c') {
            return self.on_ctrl_c();
        }
        if self.modal.is_some() {
            return self.on_modal_key(key);
        }
        // Sending the prompt is not typing ahead: the question it provokes may come at once.
        let sends = key.code == KeyCode::Enter
            && !key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT);
        self.last_typed = if sends { None } else { Some(self.now) };
        match key.code {
            KeyCode::PageUp => self.scroll_up(self.page()),
            KeyCode::PageDown => self.scroll_down(self.page()),
            KeyCode::Esc => {
                self.set_input("");
                self.recall = None;
            }
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
            {
                self.input.insert_newline();
            }
            KeyCode::Enter => return self.submit(),
            KeyCode::Up if self.input.cursor().0 == 0 => self.recall_older(),
            KeyCode::Down if self.input.cursor().0 + 1 >= self.input.lines().len() => {
                self.recall_newer();
            }
            KeyCode::Tab if key.modifiers.is_empty() => self.complete_command(),
            _ if ctrl(&key, 't') => self.show_thinking = !self.show_thinking,
            _ if ctrl(&key, 'o') => self.expand_tools = !self.expand_tools,
            _ => {
                self.input.input(key);
            }
        }
        Vec::new()
    }

    fn on_ctrl_c(&mut self) -> Vec<Effect> {
        if matches!(self.modal, Some(Modal::Undo { .. } | Modal::Context { .. })) {
            self.modal = None;
            return Vec::new();
        }
        if matches!(self.modal, Some(Modal::Permission { .. })) {
            // the cancelled turn withdraws the question; do not wait for it
            self.modal = None;
            self.queued.clear();
        }
        match &mut self.busy {
            Some(b) if b.cancelling => return vec![Effect::Quit],
            Some(b) => {
                b.cancelling = true;
                return vec![Effect::CancelTurn];
            }
            None => {}
        }
        if self.input_text().is_empty() {
            vec![Effect::Quit]
        } else {
            self.set_input("");
            Vec::new()
        }
    }

    fn on_modal_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        // Ctrl-C and Ctrl-D were handled before; other Ctrl/Alt chords are never an answer.
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Vec::new();
        }
        if self.key_guard_active_at(self.now) {
            // still typing: wait for the keys to stop, within limits
            self.modal_guard_until = self
                .modal_guard_until
                .max((self.now + MODAL_KEY_GUARD).min(self.modal_opened + MODAL_KEY_GUARD_MAX));
            return Vec::new();
        }
        let scroll = match &mut self.modal {
            Some(
                Modal::Permission { scroll, .. }
                | Modal::Undo { scroll, .. }
                | Modal::Context { scroll, .. },
            ) => scroll,
            None => return Vec::new(),
        };
        match key.code {
            KeyCode::Up => *scroll = scroll.saturating_sub(1),
            KeyCode::Down => *scroll += 1,
            KeyCode::PageUp => *scroll = scroll.saturating_sub(PAGE_STEP),
            KeyCode::PageDown => *scroll += PAGE_STEP,
            _ => {}
        }
        // stay within the body once it has been laid out
        let view = self.modal_view.get();
        if view.height > 0 {
            *scroll = (*scroll).min(view.total_lines.saturating_sub(view.height));
        }
        match &self.modal {
            Some(Modal::Permission { prompt, .. }) => {
                let answer = match key.code {
                    KeyCode::Char('y' | 'Y') => Answer::Yes,
                    KeyCode::Char('n' | 'N') | KeyCode::Esc => Answer::No,
                    KeyCode::Char('a' | 'A') if prompt.always.is_some() => Answer::Always,
                    _ => return Vec::new(),
                };
                let id = prompt.id;
                self.next_modal();
                vec![Effect::AnswerPermission { id, answer }]
            }
            Some(Modal::Context { .. }) => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                    self.modal = None;
                }
                Vec::new()
            }
            Some(Modal::Undo { steps, preview, .. }) => {
                let (steps, force) = (*steps, preview.needs_force);
                match key.code {
                    KeyCode::Char('y' | 'Y') => {
                        self.modal = None;
                        vec![Effect::ApplyUndo { steps, force }]
                    }
                    KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                        self.modal = None;
                        self.push_notice(NoticeLevel::Info, "undo cancelled; nothing was changed");
                        Vec::new()
                    }
                    _ => Vec::new(),
                }
            }
            None => Vec::new(),
        }
    }

    // ---- input -----------------------------------------------------------------------

    fn complete_command(&mut self) {
        let text = self.input_text();
        if text.contains('\n') {
            self.input.insert_tab();
            return;
        }
        match complete(&text) {
            Completion::None => {}
            Completion::Replace(t) => self.set_input(&t),
            Completion::Choices { prefix, names } => {
                self.set_input(&prefix);
                self.push_notice(NoticeLevel::Info, names.join("  "));
            }
        }
    }

    /// Run a slash command. `None`: the text is a prompt.
    fn run_command(&mut self, text: &str) -> Option<Vec<Effect>> {
        let command = match parse_command(text) {
            Ok(Some(c)) => c,
            Ok(None) => return None,
            Err(e) => {
                self.remember(text);
                self.set_input("");
                self.push_notice(NoticeLevel::Warning, e);
                return Some(Vec::new());
            }
        };
        self.remember(text);
        let name = match &command {
            Command::Help => "help",
            Command::Undo(_) => "undo",
            Command::Sessions => "sessions",
            Command::Model(_) => "model",
            Command::Effort(_) => "effort",
            Command::Provider(_) => "provider",
            Command::Usage => "usage",
            Command::Context => "context",
            Command::Review(_) => "review",
            Command::Compact(_) => "compact",
            Command::Clear => "clear",
            Command::Quit => "quit",
        };
        self.set_input("");
        self.recall = None;
        let busy_ok = COMMANDS.iter().any(|c| c.name == name && c.while_busy);
        if self.is_busy() && !busy_ok {
            self.push_notice(
                NoticeLevel::Warning,
                format!("/{name} needs the running turn to finish first (Ctrl-C cancels it)"),
            );
            return Some(Vec::new());
        }
        Some(match command {
            Command::Help => {
                self.push_notice(NoticeLevel::Info, help_text());
                Vec::new()
            }
            Command::Undo(steps) => vec![Effect::PlanUndo { steps }],
            Command::Sessions => vec![Effect::ListSessions],
            Command::Usage => vec![Effect::ShowUsage],
            Command::Context => vec![Effect::ShowContext],
            Command::Review(range) => {
                // The turn starts like a typed prompt; the loop ends it at once when there
                // is nothing to review.
                self.entries.push(Entry::User(text.trim().to_string()));
                self.begin_turn();
                self.scroll_top = None;
                vec![Effect::Review { range }]
            }
            Command::Compact(focus) => {
                // Busy like a turn, so that Ctrl-C cancels the summary request.
                self.entries.push(Entry::User(text.trim().to_string()));
                self.begin_turn();
                self.scroll_top = None;
                vec![Effect::Compact { focus }]
            }
            Command::Model(m) => vec![Effect::SetModel(m)],
            Command::Effort(e) => vec![Effect::SetEffort(e)],
            Command::Provider(p) => vec![Effect::SetProvider(p)],
            Command::Clear => {
                self.clear_session();
                vec![Effect::NewSession]
            }
            Command::Quit => vec![Effect::Quit],
        })
    }

    /// Forget the transcript and the session's figures (today's total keeps running).
    fn clear_session(&mut self) {
        self.entries.clear();
        self.queued.clear();
        self.modal = None;
        self.scroll_top = None;
        self.status.reset_session();
    }

    fn submit(&mut self) -> Vec<Effect> {
        let text = self.input_text().trim_end().to_string();
        if text.trim().is_empty() {
            return Vec::new();
        }
        if let Some(effects) = self.run_command(&text) {
            return effects;
        }
        if self.is_busy() {
            self.push_notice(
                NoticeLevel::Info,
                "a turn is still running; wait for it, or press Ctrl-C to cancel it",
            );
            return Vec::new();
        }
        self.remember(&text);
        self.set_input("");
        self.recall = None;
        self.scroll_top = None;
        self.entries.push(Entry::User(text.clone()));
        self.begin_turn();
        vec![Effect::SendPrompt(text)]
    }

    fn remember(&mut self, text: &str) {
        if self.history.last().is_none_or(|l| l != text) {
            self.history.push(text.to_string());
            if self.history.len() > HISTORY_MAX {
                self.history.remove(0);
            }
        }
    }

    fn recall_older(&mut self) {
        let next = match &self.recall {
            None if self.history.is_empty() => return,
            None => {
                self.recall = Some((self.history.len() - 1, self.input_text()));
                self.history.len() - 1
            }
            Some((0, _)) => return,
            Some((i, draft)) => {
                let i = i - 1;
                self.recall = Some((i, draft.clone()));
                i
            }
        };
        let text = self.history[next].clone();
        self.set_input(&text);
        self.input.move_cursor(ratatui_textarea::CursorMove::Top);
    }

    fn recall_newer(&mut self) {
        let Some((i, draft)) = self.recall.clone() else {
            return;
        };
        if i + 1 < self.history.len() {
            self.recall = Some((i + 1, draft));
            let text = self.history[i + 1].clone();
            self.set_input(&text);
        } else {
            self.recall = None;
            self.set_input(&draft);
        }
    }
}

const PAGE_STEP: usize = 8;

/// The text of `/help`.
pub fn help_text() -> String {
    let mut out = String::from("Commands:\n");
    for c in &COMMANDS {
        out.push_str(&format!("  {:<18} {}\n", c.usage, c.help));
    }
    out.push_str("\nKeys:\n");
    for l in KEYS_HELP.lines() {
        out.push_str(&format!("  {l}\n"));
    }
    out.push_str(
        "\n~ before a number: an estimate (about 4 characters per token), used when a\n  \
         request was interrupted or the server reported no usage.",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use codeforme_core::{
        Agent, AgentConfig, AllowAllGate, CancellationToken, ToolContext, ToolRegistry,
    };
    use codeforme_providers::MockProvider;
    use codeforme_usage::{Cost, PricingTable, TokenUsage, UsageTracker};
    use serde_json::json;
    use std::sync::Arc;
    use std::time::Duration;

    fn app() -> App {
        let status = Status::new(
            "mock",
            "claude-opus-5-5",
            "high",
            PricingTable::builtin(),
            Some(Cost::from_usd(1.0)),
            None,
        );
        App::new(status, PathBuf::from("/ws"))
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn ctrl_key(c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    /// Pretend the open modal appeared long ago, past the key guard.
    fn settle(app: &mut App) {
        app.modal_guard_until = Instant::now().checked_sub(MODAL_KEY_GUARD).unwrap();
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.update(key(KeyCode::Char(c)));
        }
    }

    fn usage() -> TokenUsage {
        TokenUsage {
            input: 10,
            output: 5,
            ..Default::default()
        }
    }

    /// Run a real agent on the mock provider and feed its events to a fresh app.
    async fn drive(app: &mut App, turns: Vec<Vec<codeforme_core::StreamEvent>>) {
        let mut agent = Agent::new(
            Arc::new(MockProvider::new(turns)),
            ToolRegistry::new(),
            ToolContext::new("/ws"),
            AgentConfig::new("claude-opus-5-5", "sys"),
            UsageTracker::new("t", PricingTable::builtin()),
            Arc::new(AllowAllGate),
        );
        let mut events = Vec::new();
        let mut messages = vec![Message::user_text("hi")];
        let outcome = agent
            .run(&mut messages, &mut |e| events.push(e))
            .await
            .unwrap();
        for e in events {
            app.update(Event::Agent(e));
        }
        app.update(Event::TurnFinished(Ok(outcome.finish)));
    }

    #[tokio::test]
    async fn streaming_text_accumulates_into_one_assistant_entry() {
        let mut app = app();
        app.update(key(KeyCode::Char('x')));
        app.update(key(KeyCode::Enter));
        let turns = vec![vec![
            codeforme_core::StreamEvent::TextDelta("Hel".into()),
            codeforme_core::StreamEvent::TextDelta("lo **there**".into()),
            codeforme_core::StreamEvent::Usage(usage()),
            codeforme_core::StreamEvent::Stop {
                reason: codeforme_core::StopReason::EndTurn,
            },
        ]];
        drive(&mut app, turns).await;
        assert_eq!(
            app.entries,
            vec![
                Entry::User("x".into()),
                Entry::Assistant("Hello **there**".into())
            ]
        );
        assert!(!app.is_busy());
        assert_eq!(app.status.run.requests, 1);
        assert_eq!(app.status.run.usage.output, 5);
    }

    #[tokio::test]
    async fn tool_calls_are_one_line_entries_that_fill_in_their_result() {
        let mut app = app();
        let turns = vec![
            MockProvider::tool_turn(
                &[
                    (
                        "e1",
                        "edit",
                        r#"{"path":"src/a.rs","old_string":"x","new_string":"y"}"#,
                    ),
                    ("g1", "grep", r#"{"pattern":"TODO","path_glob":"x"}"#),
                ],
                usage(),
            ),
            MockProvider::text_turn("done", usage()),
        ];
        // an agent with echo-less registry answers "unknown tool" for both calls
        drive(&mut app, turns).await;
        let tools: Vec<&ToolEntry> = app
            .entries
            .iter()
            .filter_map(|e| match e {
                Entry::Tool(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].summary, "edit src/a.rs");
        assert_eq!(tools[0].preview.as_deref(), Some("- x\n+ y"));
        assert_eq!(tools[1].summary, "grep TODO");
        assert!(matches!(&tools[0].result, Some((true, c)) if c.contains("unknown tool")));
        assert!(!app.expand_tools);
        app.update(ctrl_key('o'));
        assert!(app.expand_tools);
        app.update(ctrl_key('o'));
        assert!(!app.expand_tools);
        // thinking is collapsed until toggled
        assert!(!app.show_thinking);
        app.update(ctrl_key('t'));
        assert!(app.show_thinking);
    }

    #[test]
    fn busy_label_follows_what_the_turn_is_doing() {
        let mut app = app();
        assert_eq!(app.busy_label(), None);
        type_text(&mut app, "go");
        app.update(key(KeyCode::Enter));
        assert_eq!(app.busy_label().as_deref(), Some("thinking\u{2026}"));
        app.update(Event::Agent(AgentEvent::Text { text: "a".into() }));
        assert_eq!(app.busy_label().as_deref(), Some("responding\u{2026}"));
        let call = |id: &str| {
            Event::Agent(AgentEvent::ToolCall {
                id: id.into(),
                name: "bash".into(),
                input: json!({"command": "ls"}),
            })
        };
        app.update(call("1"));
        assert_eq!(app.busy_label().as_deref(), Some("running bash\u{2026}"));
        app.update(call("2"));
        assert_eq!(app.busy_label().as_deref(), Some("running 2 tools\u{2026}"));
        app.update(ctrl_key('c'));
        assert_eq!(app.busy_label().as_deref(), Some("cancelling\u{2026}"));
    }

    #[test]
    fn enter_sends_alt_enter_adds_a_line_and_esc_clears() {
        let mut app = app();
        assert!(app.update(key(KeyCode::Enter)).is_empty(), "empty input");
        type_text(&mut app, "line one");
        app.update(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)));
        type_text(&mut app, "line two");
        app.update(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::SHIFT,
        )));
        assert_eq!(app.input_text(), "line one\nline two\n");
        app.update(key(KeyCode::Esc));
        assert_eq!(app.input_text(), "");
        type_text(&mut app, "hello");
        app.update(Event::Paste("a\r\nb".into()));
        assert_eq!(app.input_text(), "helloa\nb");
        let fx = app.update(key(KeyCode::Enter));
        assert_eq!(fx, vec![Effect::SendPrompt("helloa\nb".into())]);
        assert_eq!(app.input_text(), "");
        assert!(app.is_busy());
        // typing is allowed while busy, sending is not
        type_text(&mut app, "next");
        assert!(app.update(key(KeyCode::Enter)).is_empty());
        assert_eq!(app.input_text(), "next");
        assert!(matches!(app.entries.last(), Some(Entry::Notice(_))));
    }

    /// Ctrl-C during a turn asks for cancellation and the turn's cancelled request is still
    /// accounted for, as an estimate.
    #[tokio::test]
    async fn ctrl_c_while_busy_cancels_and_the_interrupted_request_is_recorded() {
        let mut app = app();
        type_text(&mut app, "think hard");
        app.update(key(KeyCode::Enter));
        assert_eq!(app.update(ctrl_key('c')), vec![Effect::CancelTurn]);
        assert!(!app.should_quit);

        // the agent reacts to the cancellation with a partial, estimated request
        let token = CancellationToken::new();
        let mut agent = Agent::new(
            Arc::new(
                MockProvider::new(vec![vec![codeforme_core::StreamEvent::TextDelta(
                    "partial answer".into(),
                )]])
                .hanging(),
            ),
            ToolRegistry::new(),
            ToolContext::new("/ws"),
            AgentConfig::new("claude-opus-5-5", "sys"),
            UsageTracker::new("t", PricingTable::builtin()),
            Arc::new(AllowAllGate),
        )
        .with_cancel(token.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token.cancel();
        });
        let mut events = Vec::new();
        let mut messages = vec![Message::user_text("think hard")];
        let outcome = agent
            .run(&mut messages, &mut |e| events.push(e))
            .await
            .unwrap();
        for e in events {
            app.update(Event::Agent(e));
        }
        app.update(Event::TurnFinished(Ok(outcome.finish)));
        assert!(!app.is_busy());
        assert_eq!(app.status.run.requests, 1);
        assert!(app.status.run.usage.estimated);
        assert!(app.status.tokens_text().contains("~"));
        assert!(matches!(
            app.entries.last(),
            Some(Entry::Notice(Notice { level: NoticeLevel::Info, text })) if text == "interrupted"
        ));
    }

    #[test]
    fn ctrl_c_and_ctrl_d_when_idle() {
        let mut app = app();
        // text in the box: the first Ctrl-C only clears it
        type_text(&mut app, "draft");
        assert!(app.update(ctrl_key('c')).is_empty());
        assert_eq!(app.input_text(), "");
        assert_eq!(app.update(ctrl_key('c')), vec![Effect::Quit]);
        assert_eq!(app.update(ctrl_key('d')), vec![Effect::Quit]);
        // a second Ctrl-C while cancelling gives up waiting
        type_text(&mut app, "x");
        app.update(key(KeyCode::Enter));
        assert_eq!(app.update(ctrl_key('c')), vec![Effect::CancelTurn]);
        assert_eq!(app.update(ctrl_key('c')), vec![Effect::Quit]);
    }

    fn prompt(id: u64, always: Option<&str>) -> PermissionPrompt {
        PermissionPrompt {
            id,
            tool: "edit".into(),
            summary: "edit a.rs".into(),
            preview: Some("- old\n+ new".into()),
            always: always.map(Into::into),
            sandbox: None,
        }
    }

    #[test]
    fn permission_modal_answers_table() {
        // (key, always offered, expected answer)
        let cases = [
            (KeyCode::Char('y'), true, Some(Answer::Yes)),
            (KeyCode::Char('Y'), false, Some(Answer::Yes)),
            (KeyCode::Char('n'), true, Some(Answer::No)),
            (KeyCode::Esc, true, Some(Answer::No)),
            (KeyCode::Char('a'), true, Some(Answer::Always)),
            // "always" is not offered, so the key does nothing
            (KeyCode::Char('a'), false, None),
            (KeyCode::Char('x'), true, None),
            (KeyCode::Enter, true, None),
        ];
        for (code, always, want) in cases {
            let mut app = app();
            app.update(Event::Permission(prompt(
                7,
                always.then_some("`edit` on files under `src/`"),
            )));
            assert!(app.modal.is_some());
            settle(&mut app);
            let fx = app.update(key(code));
            match want {
                Some(answer) => {
                    assert_eq!(
                        fx,
                        vec![Effect::AnswerPermission { id: 7, answer }],
                        "{code:?}"
                    );
                    assert!(app.modal.is_none());
                }
                None => {
                    assert!(fx.is_empty(), "{code:?}");
                    assert!(app.modal.is_some());
                }
            }
        }
    }

    #[test]
    fn permission_modal_takes_the_keys_and_scrolls() {
        let mut app = app();
        app.update(Event::Permission(prompt(1, None)));
        settle(&mut app);
        // typing goes nowhere while the modal is open
        type_text(&mut app, "zzz");
        assert_eq!(app.input_text(), "");
        app.update(key(KeyCode::Down));
        app.update(key(KeyCode::PageDown));
        assert!(matches!(
            &app.modal,
            Some(Modal::Permission { scroll: 9, .. })
        ));
        app.update(key(KeyCode::Up));
        assert!(matches!(
            &app.modal,
            Some(Modal::Permission { scroll: 8, .. })
        ));
        // a second question waits its turn
        app.update(Event::Permission(prompt(2, None)));
        let fx = app.update(key(KeyCode::Char('n')));
        assert_eq!(
            fx,
            vec![Effect::AnswerPermission {
                id: 1,
                answer: Answer::No
            }]
        );
        assert!(
            matches!(&app.modal, Some(Modal::Permission { prompt, scroll: 0 }) if prompt.id == 2)
        );
    }

    /// Keys typed as the prompt pops up must not answer it; Ctrl/Alt chords never do.
    #[test]
    fn permission_modal_ignores_type_ahead_and_modified_keys() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let guard = MODAL_KEY_GUARD.as_millis() as u64;
        // (key time after opening in ms, modifiers, answered)
        let cases = [
            (0, KeyModifiers::NONE, false),
            (guard - 1, KeyModifiers::NONE, false),
            (guard, KeyModifiers::NONE, true),
            (guard + 500, KeyModifiers::NONE, true),
            (guard + 500, KeyModifiers::CONTROL, false),
            (guard + 500, KeyModifiers::ALT, false),
            (
                guard + 500,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                false,
            ),
        ];
        for (ms, modifiers, answered) in cases {
            let mut app = app();
            app.update_at(Event::Permission(prompt(7, None)), t0);
            let ev = Event::Key(KeyEvent::new(KeyCode::Char('y'), modifiers));
            let fx = app.update_at(ev, at(ms));
            assert_eq!(!fx.is_empty(), answered, "{ms}ms {modifiers:?}");
            assert_eq!(app.modal.is_none(), answered, "{ms}ms {modifiers:?}");
        }
        // the next queued question gets its own guard (and the dropped key restarts it)
        let mut app = app();
        app.update_at(Event::Permission(prompt(1, None)), t0);
        app.update_at(Event::Permission(prompt(2, None)), t0);
        app.update_at(key(KeyCode::Char('n')), at(guard));
        assert!(
            app.update_at(key(KeyCode::Char('y')), at(guard + 10))
                .is_empty()
        );
        assert!(
            !app.update_at(key(KeyCode::Char('y')), at(2 * guard + 50))
                .is_empty()
        );
        // Ctrl-C still cancels inside the guard
        let mut app = self::app();
        app.update_at(Event::Permission(prompt(1, None)), t0);
        app.update_at(
            Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            at(1),
        );
        assert!(app.modal.is_none());
    }

    /// (ms the user last typed before the prompt opened, if at all; keys sent to the prompt
    /// as (ms after it opened, char); whether the last one answered it and whether the hint
    /// was showing just before it)
    type GuardCase = (Option<u64>, Vec<(u64, char)>, bool, bool);

    #[test]
    fn key_guard_extends_while_the_user_is_typing() {
        let guard = MODAL_KEY_GUARD.as_millis() as u64;
        let typing = MODAL_KEY_GUARD_TYPING.as_millis() as u64;
        let max = MODAL_KEY_GUARD_MAX.as_millis() as u64;
        let cases: [GuardCase; 8] = [
            // no typing: the plain guard
            (None, vec![(guard - 1, 'y')], false, true),
            (None, vec![(guard, 'y')], true, false),
            // typed long before: plain guard
            (Some(400), vec![(guard, 'y')], true, false),
            // typed just before the prompt: the longer guard
            (Some(100), vec![(guard + 10, 'y')], false, true),
            (Some(100), vec![(typing, 'y')], true, false),
            // a dropped key restarts the guard from itself
            (
                None,
                vec![(guard - 50, 'x'), (guard + 40, 'y')],
                false,
                true,
            ),
            (
                None,
                vec![(guard - 50, 'x'), (2 * guard - 50, 'y')],
                true,
                false,
            ),
            // but not past the cap: keys every 200ms cannot hold it forever
            (
                None,
                (0..=max / 200).map(|i| (i * 200, 'y')).collect(),
                true,
                false,
            ),
        ];
        for (typed_before, keys, answered, hint) in cases {
            let t0 = Instant::now() + Duration::from_secs(10);
            let at = |ms: u64| t0 + Duration::from_millis(ms);
            let mut app = app();
            if let Some(ms) = typed_before {
                app.update_at(key(KeyCode::Char('a')), t0 - Duration::from_millis(ms));
            }
            app.update_at(Event::Permission(prompt(7, None)), t0);
            let (last, rest) = keys.split_last().unwrap();
            for &(ms, c) in rest {
                app.update_at(key(KeyCode::Char(c)), at(ms));
            }
            assert_eq!(app.key_guard_active_at(at(last.0)), hint, "{keys:?}");
            let fx = app.update_at(key(KeyCode::Char(last.1)), at(last.0));
            assert_eq!(!fx.is_empty(), answered, "{typed_before:?} {keys:?}");
        }
    }

    /// Sending the prompt right before the question opens is not typing ahead.
    #[test]
    fn sending_the_prompt_does_not_lengthen_the_key_guard() {
        let t0 = Instant::now() + Duration::from_secs(10);
        let mut app = app();
        app.update_at(key(KeyCode::Char('g')), t0 - Duration::from_millis(60));
        app.update_at(key(KeyCode::Enter), t0 - Duration::from_millis(50));
        app.update_at(Event::Permission(prompt(1, None)), t0);
        let later = t0 + MODAL_KEY_GUARD;
        assert!(!app.key_guard_active_at(later));
    }

    #[test]
    fn cancelling_closes_the_modal() {
        // Ctrl-C: closes it at once and cancels the turn
        let mut app = app();
        type_text(&mut app, "go");
        app.update(key(KeyCode::Enter));
        app.update(Event::Permission(prompt(3, None)));
        assert_eq!(app.busy_label().as_deref(), Some("waiting for your answer"));
        assert_eq!(app.update(ctrl_key('c')), vec![Effect::CancelTurn]);
        assert!(app.modal.is_none());
        // the prompter withdrawing the question closes it too
        let mut app = self::app();
        app.update(Event::Permission(prompt(4, None)));
        app.update(Event::PermissionClosed(99));
        assert!(app.modal.is_some(), "another question's id changes nothing");
        app.update(Event::PermissionClosed(4));
        assert!(app.modal.is_none());
        // and the end of the turn leaves nothing behind
        app.update(Event::Permission(prompt(5, None)));
        app.update(Event::TurnFinished(Ok(FinishReason::Cancelled)));
        assert!(app.modal.is_none());
    }

    #[test]
    fn turn_end_notices_and_errors() {
        let mut app = app();
        for (result, level, text) in [
            (Ok(FinishReason::EndTurn), None, ""),
            (
                Ok(FinishReason::BudgetExceeded),
                Some(NoticeLevel::Warning),
                "budget",
            ),
            (Err("boom".into()), Some(NoticeLevel::Error), "boom"),
        ] {
            let before = app.entries.len();
            app.update(Event::TurnFinished(result));
            match level {
                None => assert_eq!(app.entries.len(), before),
                Some(l) => assert!(
                    matches!(app.entries.last(), Some(Entry::Notice(n)) if n.level == l && n.text.contains(text))
                ),
            }
        }
    }

    #[test]
    fn up_and_down_recall_earlier_prompts_at_the_edges() {
        let mut app = app();
        for p in ["first", "second"] {
            type_text(&mut app, p);
            app.update(key(KeyCode::Enter));
            app.update(Event::TurnFinished(Ok(FinishReason::EndTurn)));
        }
        type_text(&mut app, "draft");
        app.update(key(KeyCode::Up));
        assert_eq!(app.input_text(), "second");
        app.update(key(KeyCode::Up));
        assert_eq!(app.input_text(), "first");
        app.update(key(KeyCode::Up));
        assert_eq!(app.input_text(), "first", "stops at the oldest");
        app.update(key(KeyCode::Down));
        assert_eq!(app.input_text(), "second");
        app.update(key(KeyCode::Down));
        assert_eq!(app.input_text(), "draft", "back to what was being typed");
        // inside a multi-line draft the arrows move the cursor instead
        app.set_input("a\nb");
        app.update(key(KeyCode::Down));
        assert_eq!(app.input_text(), "a\nb");
    }

    #[test]
    fn scrolling_pages_wheel_and_follow_mode() {
        let mut app = app();
        app.view.set(ViewMetrics {
            total_lines: 100,
            height: 20,
            ..Default::default()
        });
        assert_eq!(app.scroll_top, None, "follows the bottom by default");
        app.update(key(KeyCode::PageUp));
        assert_eq!(app.scroll_top, Some(80 - 19));
        app.update(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(app.scroll_top, Some(80 - 19 - WHEEL_LINES));
        for _ in 0..10 {
            app.update(key(KeyCode::PageUp));
        }
        assert_eq!(app.scroll_top, Some(0));
        app.update(key(KeyCode::PageDown));
        assert_eq!(app.scroll_top, Some(19));
        for _ in 0..10 {
            app.update(key(KeyCode::PageDown));
        }
        assert_eq!(app.scroll_top, None, "reaching the end follows again");
        // sending a prompt jumps back to the bottom
        app.scroll_top = Some(3);
        type_text(&mut app, "x");
        app.update(key(KeyCode::Enter));
        assert_eq!(app.scroll_top, None);
    }

    #[test]
    fn resumed_history_shows_as_entries() {
        let mut app = app();
        app.load_history(&[
            Message::user_text("read it"),
            Message::assistant(vec![
                ContentBlock::Thinking {
                    thinking: "hm".into(),
                    signature: "s".into(),
                },
                ContentBlock::ToolUse {
                    id: "t".into(),
                    name: "read_file".into(),
                    input: json!({"path": "a.rs"}),
                },
            ]),
            Message::user(vec![ContentBlock::ToolResult {
                tool_use_id: "t".into(),
                content: "1\tfn x".into(),
                is_error: false,
            }]),
            Message::assistant(vec![ContentBlock::Text {
                text: "it is short".into(),
            }]),
        ]);
        assert_eq!(app.entries.len(), 4);
        assert!(matches!(&app.entries[2], Entry::Tool(t)
            if t.summary == "read_file a.rs" && t.result == Some((false, "1\tfn x".into()))));
        assert_eq!(app.entries[3], Entry::Assistant("it is short".into()));
    }

    /// The undo note rides in the user's message but is not something they typed, and a
    /// turn cancelled during a tool call shows the notice the live screen showed.
    #[test]
    fn resumed_history_shows_the_undo_note_and_interruptions_as_notices() {
        let note = format!("{UNDO_NOTE_PREFIX}1 turn: a.rs. Those files are back.");
        let mut app = app();
        app.load_history(&[
            Message::user(vec![
                ContentBlock::Text { text: note.clone() },
                ContentBlock::Text {
                    text: "carry on".into(),
                },
            ]),
            Message::assistant(vec![ContentBlock::ToolUse {
                id: "t".into(),
                name: "bash".into(),
                input: json!({"command": "sleep 100"}),
            }]),
            Message::user(vec![ContentBlock::ToolResult {
                tool_use_id: "t".into(),
                content: INTERRUPTED_RESULT.into(),
                is_error: true,
            }]),
            Message::user_text("and then?"),
        ]);
        assert!(matches!(&app.entries[0], Entry::Notice(n)
            if n.level == NoticeLevel::Info && n.text == note));
        assert_eq!(app.entries[1], Entry::User("carry on".into()));
        assert!(matches!(&app.entries[2], Entry::Tool(t) if t.result.is_some()));
        assert!(matches!(&app.entries[3], Entry::Notice(n) if n.text == "interrupted"));
        assert_eq!(app.entries[4], Entry::User("and then?".into()));
        assert_eq!(app.entries.len(), 5);
        assert!(
            !app.entries
                .iter()
                .any(|e| matches!(e, Entry::User(t) if t.starts_with(UNDO_NOTE_PREFIX)))
        );
    }

    #[test]
    fn parse_command_table() {
        let cases: [(&str, Result<Option<Command>, &str>); 33] = [
            ("hello", Ok(None)),
            ("", Ok(None)),
            ("/etc/hosts is a file", Ok(None)),
            ("/", Ok(None)),
            ("/help", Ok(Some(Command::Help))),
            ("  /help  ", Ok(Some(Command::Help))),
            ("/?", Ok(Some(Command::Help))),
            ("/undo", Ok(Some(Command::Undo(1)))),
            ("/undo 3", Ok(Some(Command::Undo(3)))),
            ("/undo 0", Err("usage: /undo [N]")),
            ("/undo x", Err("usage: /undo [N]")),
            ("/sessions", Ok(Some(Command::Sessions))),
            ("/usage", Ok(Some(Command::Usage))),
            ("/context", Ok(Some(Command::Context))),
            ("/context all", Err("usage: /context")),
            ("/review", Ok(Some(Command::Review(None)))),
            (
                "/review main..HEAD",
                Ok(Some(Command::Review(Some("main..HEAD".into())))),
            ),
            (
                "  /review   abc123  ",
                Ok(Some(Command::Review(Some("abc123".into())))),
            ),
            ("/review a b", Err("usage: /review [range]")),
            ("/clear", Ok(Some(Command::Clear))),
            ("/compact", Ok(Some(Command::Compact(None)))),
            (
                "/compact  keep the parser design ",
                Ok(Some(Command::Compact(Some(
                    "keep the parser design".into(),
                )))),
            ),
            ("/compactx", Err("unknown command /compactx (try /help)")),
            ("/quit", Ok(Some(Command::Quit))),
            ("/exit", Ok(Some(Command::Quit))),
            ("/quit now", Err("usage: /quit")),
            ("/model gpt-5", Ok(Some(Command::Model("gpt-5".into())))),
            ("/model", Err("usage: /model <name>")),
            ("/model a b", Err("usage: /model <name>")),
            (
                "/provider local",
                Ok(Some(Command::Provider("local".into()))),
            ),
            ("/effort max", Ok(Some(Command::Effort("max".into())))),
            (
                "/effort extreme",
                Err("usage: /effort <low|medium|high|xhigh|max>"),
            ),
            (
                "/frobnicate",
                Err("unknown command /frobnicate (try /help)"),
            ),
        ];
        for (input, want) in cases {
            assert_eq!(
                parse_command(input),
                want.map_err(str::to_string),
                "{input:?}"
            );
        }
    }

    #[test]
    fn compact_command_starts_a_cancellable_busy_state_and_is_refused_while_busy() {
        let mut app = app();
        app.set_input("/compact the parser");
        assert_eq!(
            app.update(key(KeyCode::Enter)),
            vec![Effect::Compact {
                focus: Some("the parser".into())
            }]
        );
        assert!(app.is_busy());
        assert_eq!(app.entries, vec![Entry::User("/compact the parser".into())]);
        // Ctrl-C cancels it like a turn
        assert_eq!(app.update(ctrl_key('c')), vec![Effect::CancelTurn]);
        app.update(Event::TurnFinished(Ok(FinishReason::Cancelled)));
        assert!(!app.is_busy());
        // not while a turn runs
        app.busy = Some(Busy::default());
        app.set_input("/compact");
        assert!(app.update(key(KeyCode::Enter)).is_empty());
        assert!(matches!(
            app.entries.last(),
            Some(Entry::Notice(n)) if n.text.contains("/compact needs the running turn")
        ));
    }

    #[test]
    fn classifier_blocks_show_in_the_transcript_and_allows_do_not() {
        let mut app = App::new(
            crate::status::Status::new("a", "m", "high", Default::default(), None, None),
            PathBuf::from("/ws"),
        );
        let verdict = |outcome, reason: &str| {
            Event::Agent(AgentEvent::Verdict(VerdictReport {
                tool: "bash".into(),
                summary: "run `git push --force`".into(),
                outcome,
                stage: Some(2),
                reason: reason.into(),
            }))
        };
        app.update(verdict(VerdictOutcome::Allow, "fine"));
        assert!(app.entries.is_empty());
        app.update(verdict(VerdictOutcome::Block, "rewrites\nhistory"));
        app.update(verdict(VerdictOutcome::Error, "timed out"));
        app.update(verdict(VerdictOutcome::Escalated, "3 blocks in a row"));
        let texts: Vec<String> = app
            .entries
            .iter()
            .map(|e| match e {
                Entry::Notice(n) => n.text.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            texts,
            [
                "auto mode blocked run `git push --force`: rewrites history",
                "auto mode could not judge run `git push --force`: timed out",
                "auto mode asks you about run `git push --force`: 3 blocks in a row"
            ]
        );
    }

    #[test]
    fn a_flagged_tool_output_shows_a_short_notice() {
        let mut app = app();
        app.update(Event::Agent(AgentEvent::Injection {
            id: "t1".into(),
            name: "web_fetch".into(),
            signals: vec!["override_phrase".into(), "chat_template_token".into()],
            score: 9,
            llm: codeforme_core::LlmCheck::NotRun,
        }));
        match &app.entries[..] {
            [Entry::Notice(n)] => {
                assert_eq!(n.level, NoticeLevel::Warning);
                assert_eq!(
                    n.text,
                    "output of web_fetch looks like a prompt injection (override_phrase, chat_template_token); the agent was told to treat it as data"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn compaction_shows_a_marker_updates_the_context_figure_and_the_busy_label() {
        let mut app = app();
        // a request that filled 90% of the 1M window
        app.update(Event::Agent(AgentEvent::Request {
            record: codeforme_usage::RequestRecord {
                provider: "mock".into(),
                model: "claude-opus-5-5".into(),
                usage: TokenUsage {
                    input: 900_000,
                    ..Default::default()
                },
                cost: None,
                kind: Default::default(),
            },
        }));
        assert!(app.status.context().unwrap().is_warning());
        app.busy = Some(Busy::default());
        app.update(Event::Agent(AgentEvent::CompactionStarted {
            automatic: false,
        }));
        assert_eq!(app.busy_label().unwrap(), "compacting\u{2026}");
        app.update(Event::Agent(AgentEvent::Compacted {
            automatic: true,
            tokens_before: 900_000,
            tokens_after: 12_000,
            replaced: 24,
        }));
        assert_eq!(app.busy_label().unwrap(), "thinking\u{2026}");
        assert_eq!(
            app.entries,
            vec![Entry::Notice(Notice::new(
                NoticeLevel::Info,
                "conversation compacted automatically: ~900,000 -> ~12,000 tokens (24 messages summarized)"
            ))]
        );
        let c = app.status.context().unwrap();
        assert_eq!((c.used, c.estimated, c.is_warning()), (12_000, true, false));
        // a failure says so and keeps going
        app.update(Event::Agent(AgentEvent::CompactionStarted {
            automatic: true,
        }));
        app.update(Event::Agent(AgentEvent::CompactionFailed {
            error: "boom".into(),
        }));
        assert!(!app.compacting);
        assert!(matches!(
            app.entries.last(),
            Some(Entry::Notice(n)) if n.level == NoticeLevel::Warning && n.text.contains("boom")
        ));
    }

    #[test]
    fn a_resumed_compacted_conversation_shows_a_marker_and_hides_the_stand_ins() {
        let mut app = app();
        let history = codeforme_core::apply_compaction(
            &[Message::user_text("old"), Message::user_text("kept prompt")],
            1,
            codeforme_core::summary_message("what happened"),
        );
        app.load_history(&history);
        assert_eq!(
            app.entries,
            vec![
                Entry::Notice(Notice::new(NoticeLevel::Info, SUMMARY_RESUMED_NOTICE)),
                Entry::User("kept prompt".into()),
            ]
        );
    }

    #[test]
    fn completion_table() {
        use Completion::*;
        let choices = |p: &str, n: &[&str]| Choices {
            prefix: p.into(),
            names: n.iter().map(ToString::to_string).collect(),
        };
        for (input, want) in [
            ("hello", None),
            ("/he", Replace("/help ".into())),
            ("/q", Replace("/quit ".into())),
            (
                "/",
                choices(
                    "/",
                    &[
                        "/help",
                        "/undo",
                        "/sessions",
                        "/model",
                        "/effort",
                        "/provider",
                        "/usage",
                        "/context",
                        "/review",
                        "/compact",
                        "/clear",
                        "/quit",
                    ],
                ),
            ),
            ("/c", choices("/c", &["/context", "/compact", "/clear"])),
            ("/co", choices("/co", &["/context", "/compact"])),
            ("/com", Replace("/compact ".into())),
            ("/con", Replace("/context ".into())),
            ("/s", Replace("/sessions ".into())),
            ("/u", choices("/u", &["/undo", "/usage"])),
            ("/mo", Replace("/model ".into())),
            ("/rev", Replace("/review ".into())),
            ("/re", Replace("/review ".into())),
            ("/model x", None),
            ("/effort q", None),
            ("/effort h", Replace("/effort high".into())),
            ("/effort me", Replace("/effort medium".into())),
            ("/effort m", None),
            ("/effort ", None),
        ] {
            assert_eq!(complete(input), want, "{input:?}");
        }
    }

    #[test]
    fn tab_completes_commands_in_the_input() {
        let mut app = app();
        type_text(&mut app, "/ef");
        app.update(key(KeyCode::Tab));
        assert_eq!(app.input_text(), "/effort ");
        type_text(&mut app, "x");
        app.update(key(KeyCode::Tab));
        assert_eq!(app.input_text(), "/effort xhigh");
        app.set_input("/effort q");
        app.update(key(KeyCode::Tab));
        assert_eq!(app.input_text(), "/effort q");
        app.set_input("/u");
        app.update(key(KeyCode::Tab));
        assert_eq!(app.input_text(), "/u");
        assert!(matches!(app.entries.last(), Some(Entry::Notice(n)) if n.text == "/undo  /usage"));
    }

    #[test]
    fn commands_become_effects_and_prompts_stay_prompts() {
        let mut app = app();
        for (line, want) in [
            (
                "/model claude-sonnet-5-5",
                vec![Effect::SetModel("claude-sonnet-5-5".into())],
            ),
            ("/effort low", vec![Effect::SetEffort("low".into())]),
            ("/provider local", vec![Effect::SetProvider("local".into())]),
            ("/undo 2", vec![Effect::PlanUndo { steps: 2 }]),
            ("/sessions", vec![Effect::ListSessions]),
            ("/usage", vec![Effect::ShowUsage]),
            ("/context", vec![Effect::ShowContext]),
            ("/quit", vec![Effect::Quit]),
        ] {
            app.set_input(line);
            assert_eq!(app.update(key(KeyCode::Enter)), want, "{line}");
            assert_eq!(app.input_text(), "", "{line}");
            assert!(!app.is_busy(), "a command does not start a turn: {line}");
        }
        // /help prints locally
        app.set_input("/help");
        assert!(app.update(key(KeyCode::Enter)).is_empty());
        let Some(Entry::Notice(n)) = app.entries.last() else {
            panic!("no help");
        };
        assert!(
            n.text.contains("/undo [N]") && n.text.contains("Ctrl-T"),
            "{}",
            n.text
        );
        // a typo is reported, not sent to the model
        app.set_input("/modle x");
        assert!(app.update(key(KeyCode::Enter)).is_empty());
        assert!(matches!(app.entries.last(), Some(Entry::Notice(n))
            if n.level == NoticeLevel::Warning && n.text.contains("unknown command")));
        // a path is an ordinary prompt
        app.set_input("/etc/hosts has what?");
        assert_eq!(
            app.update(key(KeyCode::Enter)),
            vec![Effect::SendPrompt("/etc/hosts has what?".into())]
        );
        // while the turn runs only the read-only commands work
        app.set_input("/model other");
        assert!(app.update(key(KeyCode::Enter)).is_empty());
        assert!(
            matches!(app.entries.last(), Some(Entry::Notice(n)) if n.text.contains("needs the running turn"))
        );
        app.set_input("/usage");
        assert_eq!(app.update(key(KeyCode::Enter)), vec![Effect::ShowUsage]);
        // commands are recalled like prompts
        app.update(key(KeyCode::Up));
        assert_eq!(app.input_text(), "/usage");
    }

    fn context_request(text: &str) -> Event {
        Event::Context(Box::new(ContextView {
            request: codeforme_core::ChatRequest {
                model: "m".into(),
                system: "sys".into(),
                messages: vec![Message::user_text(text)],
                tools: Vec::new(),
                max_tokens: None,
                hints: Default::default(),
            },
            note: None,
            tools_known: true,
        }))
    }

    #[test]
    fn context_opens_a_read_only_view_that_scrolls_and_closes() {
        let mut app = app();
        app.update(context_request("hello there"));
        let Some(Modal::Context { lines, scroll: 0 }) = &app.modal else {
            panic!("no context view: {:?}", app.modal);
        };
        assert!(
            lines.iter().any(|l| l.heading && l.text == "[1] user")
                && lines.iter().any(|l| !l.heading && l.text == "hello there"),
            "{lines:?}"
        );
        // nothing was added to the transcript, so nothing would be sent to the model
        assert!(app.entries.is_empty());
        app.modal_view.set(ViewMetrics {
            total_lines: 100,
            height: 10,
            ..Default::default()
        });
        app.update(key(KeyCode::Down));
        app.update(key(KeyCode::PageDown));
        assert!(matches!(app.modal, Some(Modal::Context { scroll: 9, .. })));
        // typing does nothing to the input behind it
        app.update(key(KeyCode::Char('x')));
        assert_eq!(app.input_text(), "");
        for close in [KeyCode::Esc, KeyCode::Char('q'), KeyCode::Enter] {
            app.update(context_request("again"));
            assert!(app.modal.is_some());
            app.update(key(close));
            assert!(app.modal.is_none(), "{close:?}");
        }
        // Ctrl-C closes it too, and does not quit
        app.update(context_request("again"));
        assert!(app.update(ctrl_key('c')).is_empty());
        assert!(app.modal.is_none());
    }

    #[test]
    fn context_waits_for_the_turn_to_finish() {
        let mut app = app();
        app.set_input("go");
        app.update(key(KeyCode::Enter));
        app.set_input("/context");
        assert!(app.update(key(KeyCode::Enter)).is_empty());
        assert!(
            matches!(app.entries.last(), Some(Entry::Notice(n)) if n.text.contains("/context needs the running turn"))
        );
    }

    #[test]
    fn review_starts_a_turn_like_a_prompt_and_waits_for_an_idle_session() {
        let mut app = app();
        app.set_input("/review main..HEAD");
        assert_eq!(
            app.update(key(KeyCode::Enter)),
            vec![Effect::Review {
                range: Some("main..HEAD".into())
            }]
        );
        assert!(app.is_busy());
        assert_eq!(app.entries, vec![Entry::User("/review main..HEAD".into())]);
        assert_eq!(app.input_text(), "");
        // not while a turn runs
        app.set_input("/review");
        assert!(app.update(key(KeyCode::Enter)).is_empty());
        assert!(
            matches!(app.entries.last(), Some(Entry::Notice(n)) if n.text.contains("/review needs the running turn"))
        );
        // the loop ends the turn when there is nothing to review
        app.update(Event::TurnFinished(Ok(FinishReason::EndTurn)));
        assert!(!app.is_busy());
        app.set_input("/review");
        assert_eq!(
            app.update(key(KeyCode::Enter)),
            vec![Effect::Review { range: None }]
        );
        assert!(help_text().contains("/review [range]"));
    }

    #[test]
    fn clear_forgets_the_screen_and_session_figures_and_settings_update_the_bar() {
        let mut app = app();
        app.entries.push(Entry::User("x".into()));
        app.update(Event::Agent(AgentEvent::Request {
            record: codeforme_usage::RequestRecord {
                provider: "mock".into(),
                model: "claude-opus-5-5".into(),
                usage: usage(),
                cost: None,
                kind: Default::default(),
            },
        }));
        assert_eq!(app.status.run.requests, 1);
        app.set_input("/clear");
        assert_eq!(app.update(key(KeyCode::Enter)), vec![Effect::NewSession]);
        assert!(app.entries.is_empty());
        assert_eq!(app.status.run.requests, 0);
        app.update(Event::Settings {
            provider: "local".into(),
            model: "qwen".into(),
            effort: "low".into(),
        });
        assert_eq!(app.status.model_text(), "local/qwen | low");
    }

    /// `/clear` starts a new session but the budget is for the whole process.
    #[test]
    fn clear_does_not_refill_the_budget() {
        let mut app = app();
        let spend = |app: &mut App| {
            let usage = TokenUsage {
                output: 10_000,
                ..Default::default()
            };
            let cost = app.status.pricing().cost("claude-opus-5-5", &usage);
            app.update(Event::Agent(AgentEvent::Request {
                record: codeforme_usage::RequestRecord {
                    provider: "anthropic".into(),
                    model: "claude-opus-5-5".into(),
                    usage,
                    cost,
                    kind: Default::default(),
                },
            }));
        };
        // 10k output tokens on opus at $20/MTok is $0.20 of the $1 budget
        spend(&mut app);
        assert_eq!(app.status.budget_text().unwrap(), "budget $0.8000 left");
        app.set_input("/clear");
        assert_eq!(app.update(key(KeyCode::Enter)), vec![Effect::NewSession]);
        assert_eq!(app.status.run.requests, 0);
        assert_eq!(app.status.carried(), Cost::from_usd(0.2));
        assert_eq!(app.status.budget_text().unwrap(), "budget $0.8000 left");
        spend(&mut app);
        assert_eq!(app.status.budget_text().unwrap(), "budget $0.6000 left");
        // a switch of model changes nothing either
        app.update(Event::Settings {
            provider: "anthropic".into(),
            model: "claude-sonnet-5-5".into(),
            effort: "low".into(),
        });
        assert_eq!(app.status.budget_text().unwrap(), "budget $0.6000 left");
    }

    #[test]
    fn undo_is_confirmed_in_a_modal() {
        let preview = |force| UndoPreview {
            text: "Undo 1 turn of session s (x):\n  restore  a.rs\n".into(),
            needs_force: force,
        };
        // confirm
        let mut app = app();
        app.update(Event::UndoPlan {
            steps: 2,
            result: Ok(preview(false)),
        });
        assert!(matches!(app.modal, Some(Modal::Undo { steps: 2, .. })));
        // typing goes nowhere while it is open
        type_text(&mut app, "zz");
        assert_eq!(app.input_text(), "");
        assert_eq!(
            app.update(key(KeyCode::Char('y'))),
            vec![Effect::ApplyUndo {
                steps: 2,
                force: false
            }]
        );
        assert!(app.modal.is_none());
        // a plan with conflicts is applied with force once confirmed
        app.update(Event::UndoPlan {
            steps: 1,
            result: Ok(preview(true)),
        });
        assert_eq!(
            app.update(key(KeyCode::Char('y'))),
            vec![Effect::ApplyUndo {
                steps: 1,
                force: true
            }]
        );
        // n, Esc and Ctrl-C leave everything alone (and Ctrl-C does not quit)
        for cancel in [key(KeyCode::Char('n')), key(KeyCode::Esc), ctrl_key('c')] {
            app.update(Event::UndoPlan {
                steps: 1,
                result: Ok(preview(false)),
            });
            assert!(app.update(cancel).is_empty());
            assert!(app.modal.is_none());
            assert!(!app.should_quit);
        }
        // a failed plan is an error line, not a modal
        app.update(Event::UndoPlan {
            steps: 1,
            result: Err("session has no changes to undo".into()),
        });
        assert!(app.modal.is_none());
        assert!(
            matches!(app.entries.last(), Some(Entry::Notice(n)) if n.level == NoticeLevel::Error)
        );
    }
}
