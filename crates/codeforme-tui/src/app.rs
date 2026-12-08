//! The state of the interactive session and how events change it.
//!
//! [`App::update`] takes one [`Event`] and returns the [`Effect`]s the I/O loop must carry
//! out (start a turn, cancel it, answer a permission question, quit). It does no I/O of its
//! own and never looks at the terminal, so the whole behavior can be tested by feeding it
//! events. Drawing happens elsewhere, from a shared reference to this state.

use crate::status::Status;
use codeforme_core::{AgentEvent, ContentBlock, FinishReason, Message, Role};
use codeforme_perm::{Answer, describe};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use ratatui_textarea::{TextArea, WrapMode};
use serde_json::Value;
use std::cell::Cell;
use std::collections::VecDeque;
use std::path::PathBuf;

/// Lines moved by one turn of the mouse wheel.
pub const WHEEL_LINES: usize = 3;
/// Most characters of a tool call's one-line summary.
const SUMMARY_MAX_CHARS: usize = 100;
/// Prompts remembered for Up/Down recall.
const HISTORY_MAX: usize = 200;
/// Keys of the arguments worth showing in a tool call's summary, in order of preference.
const KEY_ARGUMENTS: [&str; 6] = ["path", "pattern", "command", "query", "url", "glob"];
pub const SPINNER_FRAMES: [&str; 10] = [
    "\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}", "\u{2827}",
    "\u{2807}", "\u{280f}",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

/// A line of the transcript that is not part of the conversation: a warning from a tool,
/// a stop reason, a command's output.
#[derive(Debug, Clone, PartialEq, Eq)]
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

#[derive(Debug, Clone, PartialEq)]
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
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    User(String),
    /// Assistant text, as Markdown; grows while streaming.
    Assistant(String),
    Thinking(String),
    Tool(ToolEntry),
    Notice(Notice),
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Modal {
    Permission {
        prompt: PermissionPrompt,
        /// Lines scrolled down in the body.
        scroll: usize,
    },
}

/// Something the loop must do because of an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    SendPrompt(String),
    /// Cancel the running turn (and whatever question it has open).
    CancelTurn,
    AnswerPermission {
        id: u64,
        answer: Answer,
    },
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
}

pub struct App {
    pub entries: Vec<Entry>,
    pub input: TextArea<'static>,
    pub status: Status,
    pub modal: Option<Modal>,
    pub busy: Option<Busy>,
    pub show_thinking: bool,
    pub expand_tools: bool,
    pub spinner: usize,
    pub should_quit: bool,
    /// First visible transcript line while the user has scrolled back; `None` follows the
    /// newest output.
    pub scroll_top: Option<usize>,
    pub view: Cell<ViewMetrics>,
    workspace: PathBuf,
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
            show_thinking: false,
            expand_tools: false,
            spinner: 0,
            should_quit: false,
            scroll_top: None,
            view: Cell::new(ViewMetrics::default()),
            workspace,
            queued: VecDeque::new(),
            history: Vec::new(),
            recall: None,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy.is_some()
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
    pub fn load_history(&mut self, messages: &[Message]) {
        for m in messages {
            for block in &m.content {
                match (m.role, block) {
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
                    ) => self.finish_tool(tool_use_id, *is_error, content),
                    _ => {}
                }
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
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.on_key(key),
            Event::Key(_) => Vec::new(),
            Event::Mouse(m) => {
                match m.kind {
                    MouseEventKind::ScrollUp => self.scroll_up(WHEEL_LINES),
                    MouseEventKind::ScrollDown => self.scroll_down(WHEEL_LINES),
                    _ => {}
                }
                Vec::new()
            }
            Event::Paste(text) => {
                if self.modal.is_none() {
                    self.input
                        .insert_str(text.replace("\r\n", "\n").replace('\r', "\n"));
                }
                Vec::new()
            }
            Event::Resize(..) => Vec::new(),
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
                    None => self.modal = Some(Modal::Permission { prompt, scroll: 0 }),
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
            Event::TurnFinished(result) => {
                self.busy = None;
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
    }

    fn on_agent(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::Text { text } => self.append_assistant(&text),
            AgentEvent::Thinking { text } => self.append_thinking(&text),
            AgentEvent::ToolCall { id, name, input } => {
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
            _ if ctrl(&key, 't') => self.show_thinking = !self.show_thinking,
            _ if ctrl(&key, 'o') => self.expand_tools = !self.expand_tools,
            _ => {
                self.input.input(key);
            }
        }
        Vec::new()
    }

    fn on_ctrl_c(&mut self) -> Vec<Effect> {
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
        let Some(Modal::Permission { prompt, scroll }) = &mut self.modal else {
            return Vec::new();
        };
        let answer = match key.code {
            KeyCode::Char('y' | 'Y') => Some(Answer::Yes),
            KeyCode::Char('n' | 'N') | KeyCode::Esc => Some(Answer::No),
            KeyCode::Char('a' | 'A') if prompt.always.is_some() => Some(Answer::Always),
            KeyCode::Up => {
                *scroll = scroll.saturating_sub(1);
                None
            }
            KeyCode::Down => {
                *scroll += 1;
                None
            }
            KeyCode::PageUp => {
                *scroll = scroll.saturating_sub(PAGE_STEP);
                None
            }
            KeyCode::PageDown => {
                *scroll += PAGE_STEP;
                None
            }
            _ => None,
        };
        match answer {
            Some(answer) => {
                let id = prompt.id;
                self.next_modal();
                vec![Effect::AnswerPermission { id, answer }]
            }
            None => Vec::new(),
        }
    }

    // ---- input -----------------------------------------------------------------------

    fn submit(&mut self) -> Vec<Effect> {
        let text = self.input_text().trim_end().to_string();
        if text.trim().is_empty() {
            return Vec::new();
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
        self.busy = Some(Busy::default());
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
}
