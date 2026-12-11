//! Drawing the [`App`] on a ratatui frame. Reads state only; the one thing it reports back
//! is how many transcript lines there were, so scrolling can stay in range.

use crate::app::{
    App, Entry, Modal, Notice, NoticeLevel, PermissionPrompt, SPINNER_FRAMES, ToolEntry,
    UndoPreview, ViewMetrics,
};
use crate::context_view::ContextLine;
use crate::markdown::{self, STYLE_DIM, hard_split, wrap_plain};
use crate::selection::widen_to_chars;
use crate::status::Level;
use codeforme_usage::duration_label;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use std::cell::Cell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use unicode_width::UnicodeWidthStr;

pub const STYLE_USER: Style = Style::new().fg(Color::Green).add_modifier(Modifier::BOLD);
pub const STYLE_THINKING: Style = Style::new()
    .fg(Color::DarkGray)
    .add_modifier(Modifier::ITALIC);
pub const STYLE_TOOL: Style = Style::new().fg(Color::Magenta);
pub const STYLE_OK: Style = Style::new().fg(Color::Green);
pub const STYLE_ERR: Style = Style::new().fg(Color::Red);
pub const STYLE_WARN: Style = Style::new().fg(Color::Yellow);
pub const STYLE_ADD: Style = Style::new().fg(Color::Green);
pub const STYLE_DEL: Style = Style::new().fg(Color::Red);
pub const STYLE_STATUS: Style = Style::new().bg(Color::Indexed(236)).fg(Color::Indexed(252));
pub const STYLE_STATUS_WARN: Style = Style::new()
    .bg(Color::Indexed(236))
    .fg(Color::Yellow)
    .add_modifier(Modifier::BOLD);
pub const STYLE_BUSY: Style = Style::new()
    .bg(Color::Indexed(236))
    .fg(Color::Cyan)
    .add_modifier(Modifier::BOLD);

const INPUT_MAX_ROWS: u16 = 8;
const STATUS_MAX_ROWS: usize = 3;
const TOOL_RESULT_MAX_LINES: usize = 20;
const MODAL_MAX_WIDTH: u16 = 84;
/// Shown in place of the key list while a permission prompt is still ignoring keys.
const KEYS_GUARDED_HINT: &str = " keys enabled in a moment ";
/// Starts a heading in the `/context` view.
const CONTEXT_HEADING_MARK: &str = "== ";
/// Body lines of the `/context` view start with this.
const CONTEXT_BODY_INDENT: &str = "  ";
const SEPARATOR: &str = " \u{2502} ";
pub const INPUT_TITLE: &str = " Enter sends | Alt+Enter newline | /help ";
pub const PLACEHOLDER: &str = "Ask codeforme to work on this directory...";
const WELCOME: [&str; 3] = [
    "codeforme",
    "Type a request and press Enter. /help lists the commands, Ctrl-D quits.",
    "Ctrl-T shows thinking, Ctrl-O expands tool results, PageUp/PageDown scroll.",
];

/// Make model- or tool-supplied text safe to put on the screen: control characters
/// (escape sequences!) and bidi overrides are shown as `\xNN`; `\n` stays and a tab
/// becomes spaces.
pub fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            '\r' => {}
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
                out.push_str(&format!("\\u{{{:04x}}}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// `text` under a prefix on its first line. With `verbatim` each line is only cut at the
/// width, so indentation and spacing survive (pasted code); otherwise it is word-wrapped.
fn prefixed(
    prefix: &str,
    style: Style,
    text: &str,
    width: usize,
    verbatim: bool,
) -> Vec<Line<'static>> {
    let pw = prefix.width();
    let room = width.saturating_sub(pw).max(1);
    let text = sanitize(text);
    let body: Vec<Line<'static>> = if verbatim {
        text.split('\n')
            .flat_map(|l| hard_split(l, room))
            .map(Line::from)
            .collect()
    } else {
        wrap_plain(&text, Style::new(), room)
    };
    body.into_iter()
        .enumerate()
        .map(|(i, mut line)| {
            let lead = if i == 0 {
                Span::styled(prefix.to_string(), style)
            } else {
                Span::raw(" ".repeat(pw))
            };
            line.spans.insert(0, lead);
            line
        })
        .collect()
}

/// One diff-ish line, colored by its first character, wrapped to `width` (the pieces of
/// a long line all keep its color).
fn diff_lines(text: &str, width: usize) -> Vec<Line<'static>> {
    let style = match text.chars().next() {
        Some('+') => STYLE_ADD,
        Some('-') => STYLE_DEL,
        _ => STYLE_DIM,
    };
    hard_split(&sanitize(text), width.max(1))
        .into_iter()
        .map(|piece| Line::from(Span::styled(piece, style)))
        .collect()
}

fn tool_lines(t: &ToolEntry, expanded: bool, width: usize) -> Vec<Line<'static>> {
    let (mark, mark_style) = match &t.result {
        None => ("\u{2026}", STYLE_DIM),
        Some((false, _)) => ("\u{2713}", STYLE_OK),
        Some((true, _)) => ("\u{2717}", STYLE_ERR),
    };
    let arrow = if expanded { "\u{25be} " } else { "\u{25b8} " };
    let summary = hard_split(&sanitize(&t.summary), width.saturating_sub(4).max(1))
        .into_iter()
        .next()
        .unwrap_or_default();
    let mut lines = vec![Line::from(vec![
        Span::styled(arrow, STYLE_TOOL),
        Span::styled(summary, STYLE_TOOL),
        Span::raw(" "),
        Span::styled(mark, mark_style),
    ])];
    if !expanded {
        return lines;
    }
    let indent = |mut l: Line<'static>| {
        l.spans.insert(0, Span::raw("  "));
        l
    };
    if let Some(p) = &t.preview {
        lines.extend(
            p.lines()
                .flat_map(|l| diff_lines(l, width.saturating_sub(2)))
                .map(indent),
        );
    }
    if let Some((is_error, content)) = &t.result {
        let style = if *is_error { STYLE_ERR } else { STYLE_DIM };
        let text = sanitize(content);
        let all: Vec<&str> = text.lines().collect();
        for l in all.iter().take(TOOL_RESULT_MAX_LINES) {
            for piece in hard_split(l, width.saturating_sub(2).max(1)) {
                lines.push(indent(Line::from(Span::styled(piece, style))));
            }
        }
        if all.len() > TOOL_RESULT_MAX_LINES {
            lines.push(indent(Line::from(Span::styled(
                format!("... {} more lines", all.len() - TOOL_RESULT_MAX_LINES),
                STYLE_DIM,
            ))));
        }
    }
    lines
}

fn notice_lines(n: &Notice, width: usize) -> Vec<Line<'static>> {
    let (mark, style) = match n.level {
        NoticeLevel::Info => ("", STYLE_DIM),
        NoticeLevel::Warning => ("\u{26a0} ", STYLE_WARN),
        NoticeLevel::Error => ("\u{2717} ", STYLE_ERR),
    };
    let mut out = Vec::new();
    for (i, raw) in sanitize(&n.text).lines().enumerate() {
        let lead = if i == 0 { mark } else { "  " };
        let room = width.saturating_sub(lead.width()).max(1);
        for (j, piece) in hard_split(raw, room).into_iter().enumerate() {
            let lead = if i == 0 && j == 0 {
                mark
            } else if mark.is_empty() {
                ""
            } else {
                "  "
            };
            out.push(Line::from(vec![
                Span::styled(lead.to_string(), style),
                Span::styled(piece, style),
            ]));
        }
    }
    out
}

/// The lines of one transcript entry, with the blank separator after it where it has one.
fn entry_lines(
    entry: &Entry,
    show_thinking: bool,
    expand_tools: bool,
    width: u16,
) -> Vec<Line<'static>> {
    let w = usize::from(width).max(1);
    let mut lines: Vec<Line<'static>> = Vec::new();
    match entry {
        Entry::User(text) => {
            lines.extend(prefixed("\u{276f} ", STYLE_USER, text, w, true));
            lines.push(Line::default());
        }
        Entry::Assistant(text) => {
            lines.extend(markdown::render(&sanitize(text), width));
            lines.push(Line::default());
        }
        Entry::Thinking(text) if show_thinking => {
            lines.extend(
                prefixed("\u{273b} ", STYLE_THINKING, text.trim(), w, false)
                    .into_iter()
                    .map(|l| {
                        Line::from(
                            l.spans
                                .into_iter()
                                .map(|s| Span::styled(s.content, STYLE_THINKING))
                                .collect::<Vec<_>>(),
                        )
                    }),
            );
            lines.push(Line::default());
        }
        Entry::Thinking(text) => {
            let n = text.lines().count().max(1);
            lines.push(Line::from(Span::styled(
                format!(
                    "\u{273b} thinking ({n} line{}, Ctrl-T to show)",
                    if n == 1 { "" } else { "s" }
                ),
                STYLE_THINKING,
            )));
        }
        Entry::Tool(t) => lines.extend(tool_lines(t, expand_tools, w)),
        Entry::Notice(n) => lines.extend(notice_lines(n, w)),
    }
    lines
}

/// What a cached entry was rendered from. Hashing the entry is far cheaper than
/// sanitizing and parsing its Markdown again, and catches any change to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CacheKey {
    width: u16,
    show_thinking: bool,
    expand_tools: bool,
    content: u64,
}

impl CacheKey {
    fn new(entry: &Entry, app: &App, width: u16) -> CacheKey {
        let mut h = DefaultHasher::new();
        entry.hash(&mut h);
        CacheKey {
            width,
            show_thinking: app.show_thinking,
            expand_tools: app.expand_tools,
            content: h.finish(),
        }
    }
}

/// Rendered lines per transcript entry, so a frame only renders what changed (in practice
/// the entry still streaming) and clones only the lines on screen.
#[derive(Debug, Default)]
pub struct RenderCache {
    slots: Vec<(CacheKey, Vec<Line<'static>>)>,
    /// How many entries were rendered, for tests that check the cache works.
    pub renders: usize,
}

impl RenderCache {
    fn refresh(&mut self, app: &App, width: u16) {
        self.slots.truncate(app.entries.len());
        for (i, entry) in app.entries.iter().enumerate() {
            let key = CacheKey::new(entry, app, width);
            if self.slots.get(i).is_some_and(|(k, _)| *k == key) {
                continue;
            }
            let lines = entry_lines(entry, app.show_thinking, app.expand_tools, width);
            self.renders += 1;
            match self.slots.get_mut(i) {
                Some(slot) => *slot = (key, lines),
                None => self.slots.push((key, lines)),
            }
        }
    }

    /// Lines at the end of the transcript that are blank and so not worth showing.
    fn trailing_blank(&self) -> usize {
        let mut n = 0;
        for (_, lines) in self.slots.iter().rev() {
            n += lines
                .iter()
                .rev()
                .take_while(|l| l.spans.is_empty())
                .count();
            if lines.iter().any(|l| !l.spans.is_empty()) {
                break;
            }
        }
        n
    }
}

/// The part of the transcript to show.
struct Visible {
    total: usize,
    /// First line shown, after clamping.
    top: usize,
    lines: Vec<Line<'static>>,
}

/// `height` lines of the transcript at `width` columns from line `top` (the end when
/// `None`), and how many lines it has in all.
fn visible(app: &App, width: u16, top: Option<usize>, height: usize) -> Visible {
    if app.entries.is_empty() {
        let lines: Vec<Line<'static>> = WELCOME
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let style = if i == 0 { STYLE_USER } else { STYLE_DIM };
                Line::from(Span::styled((*l).to_string(), style))
            })
            .collect();
        let total = lines.len();
        let top = top.map_or(0, |t| t.min(total.saturating_sub(height)));
        let lines = lines.into_iter().skip(top).take(height).collect();
        return Visible { total, top, lines };
    }
    let mut cache = app.render_cache.borrow_mut();
    cache.refresh(app, width);
    let total = cache
        .slots
        .iter()
        .map(|(_, l)| l.len())
        .sum::<usize>()
        .saturating_sub(cache.trailing_blank());
    let max_top = total.saturating_sub(height);
    let top = top.map_or(max_top, |t| t.min(max_top));
    let end = top.saturating_add(height).min(total);
    let mut lines = Vec::with_capacity(end - top);
    let mut offset = 0;
    for (_, slot) in &cache.slots {
        if offset >= end {
            break;
        }
        let from = top.saturating_sub(offset).min(slot.len());
        let to = (end - offset).min(slot.len());
        lines.extend_from_slice(&slot[from..to]);
        offset += slot.len();
    }
    Visible { total, top, lines }
}

fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// The plain text of `count` transcript lines at `width` columns from line `from`.
pub fn transcript_text(app: &App, width: u16, from: usize, count: usize) -> Vec<String> {
    let v = visible(app, width, Some(from), count);
    v.lines
        .iter()
        .skip(from.saturating_sub(v.top))
        .take(count)
        .map(line_text)
        .collect()
}

/// The whole transcript as wrapped lines.
pub fn transcript_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    visible(app, width, Some(0), usize::MAX).lines
}

fn fit(text: &str, width: usize) -> String {
    hard_split(text, width.max(1))
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// The status bar: busy state with the turn's clock, model, context, tokens, cost, today,
/// budget and the timings of the latest request and turn, flowed
/// over as many rows as the width needs (at most [`STATUS_MAX_ROWS`]), each padded to
/// `width`.
pub fn status_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    let w = usize::from(width);
    let st = &app.status;
    let mut segments: Vec<(String, Style)> = Vec::new();
    segments.push(match app.busy_label() {
        Some(label) => {
            let clock = app
                .turn_elapsed()
                .map_or(String::new(), |d| format!(" {}", duration_label(d)));
            (
                format!(
                    "{} {label}{clock}",
                    SPINNER_FRAMES[app.spinner % SPINNER_FRAMES.len()]
                ),
                STYLE_BUSY,
            )
        }
        None => ("ready".into(), STYLE_STATUS),
    });
    segments.push((st.model_text(), STYLE_STATUS));
    if let Some(auto) = st.auto_text() {
        segments.push((auto.into(), STYLE_STATUS));
    }
    if let Some((text, level)) = st.context_text() {
        let style = if level == Level::Warning {
            STYLE_STATUS_WARN
        } else {
            STYLE_STATUS
        };
        segments.push((text, style));
    }
    segments.push((st.tokens_text(), STYLE_STATUS));
    segments.push((format!("cost {}", st.cost_text()), STYLE_STATUS));
    if let Some(today) = st.today_text() {
        segments.push((format!("today {today}"), STYLE_STATUS));
    }
    if let Some(b) = st.budget_text() {
        segments.push((b, STYLE_STATUS));
    }
    // Last, so that on a narrow terminal the timings are what gives way first.
    segments.extend(
        [st.request_timing_text(), st.turn_text()]
            .into_iter()
            .flatten()
            .map(|t| (t, STYLE_STATUS)),
    );

    let mut rows: Vec<Vec<Span<'static>>> = vec![vec![Span::styled(" ", STYLE_STATUS)]];
    let mut used = 1usize;
    for (text, style) in segments {
        let seg_w = text.width();
        let row = rows.last_mut().expect("a row");
        let first = row.len() == 1;
        if !first && used + SEPARATOR.width() + seg_w > w {
            rows.push(vec![Span::styled(" ", STYLE_STATUS)]);
            used = 1;
        } else if !first {
            row.push(Span::styled(SEPARATOR, STYLE_STATUS));
            used += SEPARATOR.width();
        }
        let room = w.saturating_sub(used);
        let text = if seg_w > room { fit(&text, room) } else { text };
        used += text.width();
        rows.last_mut()
            .expect("a row")
            .push(Span::styled(text, style));
    }
    rows.into_iter()
        .take(STATUS_MAX_ROWS)
        .map(|mut spans| {
            let used: usize = spans.iter().map(|s| s.content.width()).sum();
            spans.push(Span::styled(
                " ".repeat(w.saturating_sub(used)),
                STYLE_STATUS,
            ));
            Line::from(spans)
        })
        .collect()
}

fn input_rows(app: &App, width: u16) -> u16 {
    let inner = usize::from(width.saturating_sub(2)).max(1);
    let rows: usize = app
        .input
        .lines()
        .iter()
        .map(|l| l.width().max(1).div_ceil(inner))
        .sum();
    u16::try_from(rows)
        .unwrap_or(INPUT_MAX_ROWS)
        .clamp(1, INPUT_MAX_ROWS)
}

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let status_rows = status_lines(app, area.width);
    let status_h = u16::try_from(status_rows.len()).unwrap_or(1);
    let input_h = input_rows(app, area.width) + 2;
    let [main, input, status] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(input_h.min(area.height.saturating_sub(status_h + 1))),
        Constraint::Length(status_h.min(area.height)),
    ])
    .areas(area);

    draw_transcript(frame, app, main);
    draw_input(frame, app, input);
    frame.render_widget(Paragraph::new(status_rows), status);
    match &app.modal {
        Some(Modal::Permission { prompt, scroll }) => {
            let width = modal_text_width(area);
            let title = format!(" Allow {}? ", sanitize(&prompt.tool));
            let keys = if app.key_guard_active() {
                KEYS_GUARDED_HINT
            } else if prompt.always.is_some() {
                " y yes | n no | a always | Esc deny | arrows scroll "
            } else {
                " y yes | n no | Esc deny | arrows scroll "
            };
            draw_modal(
                frame,
                area,
                &title,
                keys,
                &permission_lines(prompt, width),
                *scroll,
                &app.modal_view,
            );
        }
        Some(Modal::Undo {
            steps,
            preview,
            scroll,
        }) => {
            let width = modal_text_width(area);
            let title = format!(
                " Undo the last {steps} turn{}? ",
                if *steps == 1 { "" } else { "s" }
            );
            let keys = " y undo | n cancel | arrows scroll ";
            draw_modal(
                frame,
                area,
                &title,
                keys,
                &undo_lines(preview, width),
                *scroll,
                &app.modal_view,
            );
        }
        Some(Modal::Context { lines, scroll }) => {
            let keys = " Esc/q close | arrows, PageUp/PageDown scroll ";
            let width = modal_text_width(area);
            let mut cache = app.context_cache.borrow_mut();
            if cache.as_ref().is_none_or(|(w, _)| *w != width) {
                *cache = Some((width, context_body(lines, width)));
            }
            let body = &cache.as_ref().expect("just filled").1;
            draw_modal(
                frame,
                area,
                " Context (what the model sees) ",
                keys,
                body,
                *scroll,
                &app.modal_view,
            );
        }
        None => {}
    }
}

fn draw_transcript(frame: &mut Frame, app: &App, area: Rect) {
    let height = usize::from(area.height);
    let shown = visible(app, area.width, app.scroll_top, height);
    app.view.set(ViewMetrics {
        total_lines: shown.total,
        height,
        area,
        top: shown.top,
    });
    let (top, max_top) = (shown.top, shown.total.saturating_sub(height));
    let texts: Vec<String> = shown.lines.iter().map(line_text).collect();
    frame.render_widget(Paragraph::new(shown.lines), area);
    if let Some(sel) = &app.selection {
        let buf = frame.buffer_mut();
        for (i, text) in texts.iter().enumerate() {
            let Some((from, to)) = sel.cols_on(top + i, text.width()) else {
                continue;
            };
            let (from, to) = widen_to_chars(text, from, to);
            for col in from..to.min(usize::from(area.width)) {
                let x = area.x + u16::try_from(col).unwrap_or(0);
                let y = area.y + u16::try_from(i).unwrap_or(0);
                buf[(x, y)].modifier.insert(Modifier::REVERSED);
            }
        }
    }
    if top < max_top && area.height > 0 {
        let hint = format!(" {} more lines below (PageDown) ", max_top - top);
        let w = u16::try_from(hint.width())
            .unwrap_or(area.width)
            .min(area.width);
        let r = Rect::new(area.right() - w, area.bottom() - 1, w, 1);
        frame.render_widget(Paragraph::new(Span::styled(hint, STYLE_STATUS)), r);
    }
}

fn draw_input(frame: &mut Frame, app: &App, area: Rect) {
    let mut input = app.input.clone();
    input.set_block(
        Block::default()
            .borders(Borders::ALL)
            .title(INPUT_TITLE)
            .border_style(if app.is_busy() {
                STYLE_DIM
            } else {
                Style::new()
            }),
    );
    input.set_placeholder_text(PLACEHOLDER);
    frame.render_widget(&input, area);
}

fn modal_rect(area: Rect, want_h: u16) -> Rect {
    let w = area.width.saturating_sub(4).clamp(1, MODAL_MAX_WIDTH);
    let h = want_h.min(area.height.saturating_sub(2)).max(1);
    Rect::new(
        area.x + (area.width.saturating_sub(w)) / 2,
        area.y + (area.height.saturating_sub(h)) / 2,
        w.min(area.width),
        h.min(area.height),
    )
}

/// The lines of a permission question's body.
pub fn permission_lines(p: &PermissionPrompt, width: usize) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    for l in wrap_plain(&sanitize(&p.summary), STYLE_USER.fg(Color::White), width) {
        lines.push(l);
    }
    match &p.always {
        Some(scope) => {
            lines.extend(wrap_plain(
                &format!(
                    "[a]lways would allow, for this session: {}",
                    sanitize(scope)
                ),
                STYLE_WARN,
                width,
            ));
        }
        None => lines.push(Line::from(Span::styled(
            "\"always\" is not offered for this call",
            STYLE_DIM,
        ))),
    }
    if let Some(sandbox) = &p.sandbox {
        lines.extend(wrap_plain(
            &format!("sandbox: {}", sanitize(sandbox)),
            STYLE_DIM,
            width,
        ));
    }
    lines.push(Line::default());
    if let Some(preview) = &p.preview {
        lines.extend(preview.lines().flat_map(|l| diff_lines(l, width)));
    }
    lines
}

fn modal_text_width(area: Rect) -> usize {
    usize::from(area.width.saturating_sub(4).min(MODAL_MAX_WIDTH)).saturating_sub(2)
}

/// The plan of an undo, with a warning when it would discard later changes.
pub fn undo_lines(preview: &UndoPreview, width: usize) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    for raw in sanitize(&preview.text).lines() {
        let style = if raw.contains("changed since") {
            STYLE_WARN
        } else {
            Style::new()
        };
        for piece in hard_split(raw, width.max(1)) {
            lines.push(Line::from(Span::styled(piece, style)));
        }
    }
    if preview.needs_force {
        lines.push(Line::default());
        lines.extend(wrap_plain(
            "Files marked above changed after the agent wrote them; undoing discards those changes.",
            STYLE_WARN,
            width,
        ));
    }
    lines
}

/// The `/context` lines, sanitized (they hold model and tool output) and cut at the width.
/// A heading starts at the left edge with `== ` and a color; body text is indented, so no
/// body line, whatever it says, can look like a heading.
pub fn context_body(lines: &[ContextLine], width: usize) -> Vec<Line<'static>> {
    lines
        .iter()
        .flat_map(|l| {
            if l.heading {
                let text = format!("{CONTEXT_HEADING_MARK}{}", sanitize(&l.text));
                let style = STYLE_TOOL.add_modifier(Modifier::BOLD);
                hard_split(&text, width.max(1))
                    .into_iter()
                    .map(|p| Line::from(Span::styled(p, style)))
                    .collect::<Vec<_>>()
            } else {
                let room = width.saturating_sub(CONTEXT_BODY_INDENT.len()).max(1);
                hard_split(&sanitize(&l.text), room)
                    .into_iter()
                    .map(|p| Line::from(format!("{CONTEXT_BODY_INDENT}{p}")))
                    .collect()
            }
        })
        .collect()
}

/// How many lines of a modal body fit and where to start: while more is hidden below, the
/// last row is spent on a "more lines" marker.
fn modal_window(len: usize, rows: usize, scroll: usize) -> (usize, usize) {
    let top = scroll.min(len.saturating_sub(rows));
    let shown = if top + rows < len {
        rows.saturating_sub(1)
    } else {
        rows
    };
    (top, shown)
}

fn draw_modal(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    keys: &str,
    body: &[Line<'static>],
    scroll: usize,
    view: &Cell<ViewMetrics>,
) {
    let rect = modal_rect(area, u16::try_from(body.len() + 2).unwrap_or(u16::MAX));
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(STYLE_WARN)
        .title(title.to_string())
        .title_bottom(keys.to_string());
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let rows = usize::from(inner.height);
    view.set(ViewMetrics {
        total_lines: body.len(),
        height: rows,
        ..Default::default()
    });
    let (top, shown) = modal_window(body.len(), rows, scroll);
    let hidden = body.len() - (top + shown);
    let mut visible: Vec<Line<'static>> = body.iter().skip(top).take(shown).cloned().collect();
    if hidden > 0 {
        visible.push(Line::from(Span::styled(
            format!("... {hidden} more line{} below (Down)", plural(hidden)),
            STYLE_WARN,
        )));
    }
    frame.render_widget(Paragraph::new(visible), inner);
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Effect, Entry, Event, Modal};
    use crate::context_view::ContextView;
    use crate::status::Status;
    use codeforme_core::{AgentEvent, FinishReason};
    use codeforme_usage::{Cost, PricingTable, RequestRecord, TokenUsage};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use serde_json::json;
    use std::path::PathBuf;

    const W: u16 = 80;
    const H: u16 = 24;

    fn app() -> App {
        App::new(
            Status::new(
                "anthropic",
                "claude-opus-5-5",
                "high",
                PricingTable::builtin(),
                Some(Cost::from_usd(5.0)),
                None,
            ),
            PathBuf::from("/ws"),
        )
    }

    fn draw_app(app: &App) -> Buffer {
        let mut t = Terminal::new(TestBackend::new(W, H)).unwrap();
        t.draw(|f| draw(f, app)).unwrap();
        t.backend().buffer().clone()
    }

    fn rows(buf: &Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    fn screen(app: &App) -> String {
        rows(&draw_app(app)).join("\n")
    }

    fn request(usage: TokenUsage) -> Event {
        Event::Agent(AgentEvent::Request {
            record: RequestRecord {
                provider: "anthropic".into(),
                model: "claude-opus-5-5".into(),
                usage,
                cost: PricingTable::builtin().cost("claude-opus-5-5", &usage),
                kind: Default::default(),
            },
        })
    }

    /// Compare with `snapshots/<name>.txt`; run with `UPDATE_SNAPSHOTS=1` to rewrite it.
    fn assert_snapshot(name: &str, actual: &str) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("snapshots")
            .join(format!("{name}.txt"));
        if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("{actual}\n")).unwrap();
        }
        let want = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("missing snapshot {}: {e}", path.display()));
        assert_eq!(
            actual,
            want.trim_end_matches('\n'),
            "snapshot {name} differs (UPDATE_SNAPSHOTS=1 rewrites it)"
        );
    }

    fn conversation() -> App {
        let mut app = app();
        app.entries.push(Entry::User("fix the greeting".into()));
        app.update(Event::Agent(AgentEvent::Thinking {
            text: "look at the file\nthen edit".into(),
        }));
        app.update(Event::Agent(AgentEvent::ToolCall {
            id: "1".into(),
            name: "read_file".into(),
            input: json!({"path": "src/lib.rs"}),
        }));
        app.update(Event::Agent(AgentEvent::ToolResult {
            id: "1".into(),
            name: "read_file".into(),
            is_error: false,
            content: "1\tfn greeting() {}".into(),
        }));
        app.update(Event::Agent(AgentEvent::ToolCall {
            id: "2".into(),
            name: "edit".into(),
            input: json!({"path": "src/lib.rs", "old_string": "Hello", "new_string": "Howdy"}),
        }));
        app.update(Event::Agent(AgentEvent::ToolResult {
            id: "2".into(),
            name: "edit".into(),
            is_error: false,
            content: "edited".into(),
        }));
        app.update(Event::Agent(AgentEvent::Text {
            text: "# Done\n\nI changed **greeting** to `Howdy`:\n\n- one\n- two\n\n```rust\nfn x() {}\n```"
                .into(),
        }));
        app.update(request(TokenUsage {
            input: 1200,
            cache_read: 3400,
            output: 150,
            ..Default::default()
        }));
        app
    }

    /// The transcript rendered from scratch, without the cache.
    fn uncached(app: &App, width: u16) -> Vec<Line<'static>> {
        let mut lines: Vec<Line<'static>> = app
            .entries
            .iter()
            .flat_map(|e| entry_lines(e, app.show_thinking, app.expand_tools, width))
            .collect();
        while lines.last().is_some_and(|l| l.spans.is_empty()) {
            lines.pop();
        }
        lines
    }

    fn renders(app: &App) -> usize {
        app.render_cache.borrow().renders
    }

    #[test]
    fn cached_transcript_equals_uncached() {
        let mut variants = vec![conversation()];
        let mut odd = conversation();
        odd.entries
            .push(Entry::Notice(Notice::new(NoticeLevel::Info, "")));
        odd.entries
            .push(Entry::Notice(Notice::new(NoticeLevel::Warning, "careful")));
        odd.entries.push(Entry::Assistant("tail\n\n".into()));
        variants.push(odd);
        for (i, mut app) in variants.into_iter().enumerate() {
            for (thinking, expanded) in [(false, false), (true, true)] {
                app.show_thinking = thinking;
                app.expand_tools = expanded;
                for width in [1, 7, 40, 80, 200] {
                    // twice: the second pass is served from the cache
                    for _ in 0..2 {
                        assert_eq!(
                            transcript_lines(&app, width),
                            uncached(&app, width),
                            "variant {i} width {width} thinking {thinking} expanded {expanded}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn visible_window_is_a_slice_of_the_whole() {
        let app = conversation();
        let all = uncached(&app, 40);
        for (top, height) in [(0, 5), (3, 4), (all.len() - 2, 10), (1000, 3)] {
            let v = visible(&app, 40, Some(top), height);
            let top = top.min(all.len().saturating_sub(height));
            assert_eq!(v.total, all.len());
            assert_eq!(v.top, top);
            assert_eq!(v.lines, all[top..(top + height).min(all.len())]);
        }
        let end = visible(&app, 40, None, 4);
        assert_eq!(end.lines, all[all.len() - 4..]);
    }

    #[test]
    fn cache_renders_only_what_changed() {
        let mut app = conversation();
        let entries = app.entries.len();
        draw_app(&app);
        assert_eq!(renders(&app), entries, "first frame renders everything");
        draw_app(&app);
        draw_app(&app);
        assert_eq!(renders(&app), entries, "unchanged frames render nothing");

        // streaming: only the entry that grows is rendered again
        app.update(Event::Agent(AgentEvent::Text {
            text: " more".into(),
        }));
        draw_app(&app);
        assert_eq!(renders(&app), entries + 1);
        assert!(screen(&app).contains("more"));

        // a new entry renders just itself
        app.push_notice(NoticeLevel::Info, "hello");
        draw_app(&app);
        assert_eq!(renders(&app), entries + 2);

        // a tool result changes an entry in the middle
        app.entries[2] = Entry::Notice(Notice::new(NoticeLevel::Info, "replaced"));
        draw_app(&app);
        assert_eq!(renders(&app), entries + 3);
        assert!(screen(&app).contains("replaced"));

        // toggles and a new width re-render all, the same width again does not
        let before = renders(&app);
        app.expand_tools = true;
        draw_app(&app);
        assert_eq!(renders(&app), before + app.entries.len());
        let mut t = Terminal::new(TestBackend::new(W + 10, H)).unwrap();
        t.draw(|f| draw(f, &app)).unwrap();
        assert_eq!(renders(&app), before + 2 * app.entries.len());
        t.draw(|f| draw(f, &app)).unwrap();
        assert_eq!(renders(&app), before + 2 * app.entries.len());

        // clearing leaves nothing stale behind
        app.entries.clear();
        draw_app(&app);
        app.entries.push(Entry::User("fresh".into()));
        assert!(screen(&app).contains("fresh"));
    }

    #[test]
    fn empty_screen() {
        assert_snapshot("empty", &screen(&app()));
    }

    #[test]
    fn conversation_with_markdown_and_a_tool_call() {
        let mut app = conversation();
        assert_snapshot("conversation", &screen(&app));
        // expanded: results, the edit as a colored diff, and the thinking text
        app.expand_tools = true;
        app.show_thinking = true;
        let buf = draw_app(&app);
        assert_snapshot("conversation_expanded", &rows(&buf).join("\n"));
        let find = |text: &str| {
            let row = rows(&buf).iter().position(|r| r.contains(text)).unwrap();
            let col = rows(&buf)[row].find(text).unwrap();
            buf[(col as u16, row as u16)].style().fg
        };
        assert_eq!(find("- Hello"), Some(Color::Red));
        assert_eq!(find("+ Howdy"), Some(Color::Green));
    }

    #[test]
    fn permission_modal() {
        let mut app = conversation();
        // opened long ago: the key guard is over and the key list shows
        let opened = std::time::Instant::now() - std::time::Duration::from_secs(5);
        app.update_at(
            Event::Permission(PermissionPrompt {
                id: 1,
                tool: "bash".into(),
                summary: "bash: cargo test --workspace".into(),
                preview: Some("- old line\n+ new line".into()),
                always: Some("`bash` commands starting with `cargo test`".into()),
                sandbox: None,
            }),
            opened,
        );
        assert!(matches!(app.modal, Some(Modal::Permission { .. })));
        assert_snapshot("permission", &screen(&app));
    }

    /// While the prompt ignores keys it says so, in place of the key list.
    #[test]
    fn permission_modal_explains_the_key_guard() {
        let mut app = app();
        app.update(Event::Permission(PermissionPrompt {
            id: 1,
            tool: "bash".into(),
            summary: "bash: ls".into(),
            preview: None,
            always: None,
            sandbox: None,
        }));
        let s = screen(&app);
        assert!(s.contains("keys enabled in a moment"), "{s}");
        assert!(!s.contains("y yes"), "{s}");
    }

    #[test]
    fn long_modal_bodies_scroll() {
        let mut app = app();
        let preview = (0..40)
            .map(|i| format!("+ line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.update(Event::Permission(PermissionPrompt {
            id: 1,
            tool: "write".into(),
            summary: "write big.txt (400 bytes)".into(),
            preview: Some(preview),
            always: None,
            sandbox: None,
        }));
        assert!(screen(&app).contains("+ line 0"));
        let later = std::time::Instant::now() + std::time::Duration::from_secs(1);
        for _ in 0..30 {
            let down = Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
            app.update_at(down, later);
        }
        let s = screen(&app);
        assert!(s.contains("+ line 39") && !s.contains("+ line 0\n"), "{s}");
    }

    fn big_prompt(preview: String) -> Event {
        Event::Permission(PermissionPrompt {
            id: 1,
            tool: "write".into(),
            summary: "write big.txt".into(),
            preview: Some(preview),
            always: None,
            sandbox: None,
        })
    }

    #[test]
    fn user_text_keeps_indentation_and_blank_lines() {
        let code = "fix this:\n\nfn main() {\n\tif x {\n        y();   // two  spaces\n    }\n}";
        let rows = |width: u16| -> Vec<String> {
            let mut app = app();
            app.entries.push(Entry::User(code.into()));
            transcript_lines(&app, width)
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect()
        };
        let wide = rows(60);
        assert_eq!(
            wide,
            [
                "\u{276f} fix this:",
                "  ",
                "  fn main() {",
                "      if x {",
                "          y();   // two  spaces",
                "      }",
                "  }",
            ]
        );
        // narrow: lines are cut at the width, never re-flowed, and nothing is lost
        for width in [8u16, 12, 20] {
            let rows = rows(width);
            assert!(
                rows.iter().all(|r| r.width() <= usize::from(width)),
                "{rows:?}"
            );
            let joined: String = rows.iter().flat_map(|r| r.chars().skip(2)).collect();
            assert_eq!(
                joined,
                code.replace('\t', "    ").replace('\n', ""),
                "width {width}"
            );
        }
    }

    #[test]
    fn the_prompt_names_the_sandbox() {
        let mut p = PermissionPrompt {
            id: 1,
            tool: "bash".into(),
            summary: "bash: make".into(),
            preview: None,
            always: None,
            sandbox: Some("namespace; agent confined; shell network on".into()),
        };
        let text = |p: &PermissionPrompt| -> String {
            permission_lines(p, 80)
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(text(&p).contains("sandbox: namespace; agent confined; shell network on"));
        p.sandbox = None;
        assert!(!text(&p).contains("sandbox:"));
    }

    #[test]
    fn long_preview_lines_wrap_instead_of_being_cut() {
        let long = format!("+ {}END", "x".repeat(150));
        let p = PermissionPrompt {
            id: 1,
            tool: "write".into(),
            summary: "s".into(),
            preview: Some(long.clone()),
            always: None,
            sandbox: None,
        };
        for width in [20usize, 40, 78] {
            let pieces: Vec<String> = permission_lines(&p, width)
                .iter()
                .skip(2)
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .filter(|t| !t.is_empty())
                .collect();
            assert!(pieces.iter().all(|t| t.width() <= width), "{pieces:?}");
            assert_eq!(pieces.concat(), long, "width {width}: nothing is lost");
        }
        // every piece of a deleted line is red
        let del = diff_lines(&format!("- {}", "y".repeat(100)), 30);
        assert!(del.len() > 1);
        assert!(del.iter().all(|l| l.spans[0].style == STYLE_DEL));
    }

    #[test]
    fn modal_shows_how_much_is_below_and_scroll_stops_at_the_end() {
        let mut app = app();
        let preview = (0..40)
            .map(|i| format!("+ line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let t0 = std::time::Instant::now();
        app.update_at(big_prompt(preview), t0);
        let first = screen(&app);
        assert!(first.contains("more lines below"), "{first}");
        // far more presses than there are lines
        let later = t0 + std::time::Duration::from_secs(1);
        for _ in 0..200 {
            app.update_at(
                Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
                later,
            );
            draw_app(&app);
        }
        let Some(Modal::Permission { scroll, .. }) = &app.modal else {
            panic!("modal closed");
        };
        let view = app.modal_view.get();
        assert_eq!(*scroll, view.total_lines - view.height, "{view:?}");
        let last = screen(&app);
        assert!(
            last.contains("+ line 39") && !last.contains("more line"),
            "{last}"
        );
        // one Up shows the marker with a singular count
        app.update_at(
            Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            later,
        );
        assert!(screen(&app).contains("... 2 more lines below"));
    }

    #[test]
    fn modal_window_table() {
        // (body lines, rows, scroll) -> (first line, lines shown before the marker)
        for ((len, rows, scroll), want) in [
            ((5, 10, 0), (0, 10)),
            ((10, 10, 3), (0, 10)),
            ((40, 10, 0), (0, 9)),
            ((40, 10, 30), (30, 10)),
            ((40, 10, 999), (30, 10)),
            ((40, 10, 29), (29, 9)),
            ((3, 0, 0), (0, 0)),
        ] {
            assert_eq!(
                modal_window(len, rows, scroll),
                want,
                "{len} {rows} {scroll}"
            );
        }
    }

    #[test]
    fn status_bar_turns_to_the_warning_color_above_eighty_percent() {
        let ctx_fg = |used: u64| {
            let mut app = app();
            app.update(request(TokenUsage {
                cache_read: used,
                ..Default::default()
            }));
            let buf = draw_app(&app);
            let rows = rows(&buf);
            let row = rows.iter().position(|r| r.contains("ctx ")).unwrap();
            let col = rows[row].find("ctx ").unwrap();
            let cell = &buf[(col as u16, row as u16)];
            (
                cell.style().fg,
                cell.style().add_modifier,
                rows[row].clone(),
            )
        };
        let (fg, _, line) = ctx_fg(500_000);
        assert_eq!(fg, Some(Color::Indexed(252)), "{line}");
        let (fg, modifier, line) = ctx_fg(900_000);
        assert_eq!(fg, Some(Color::Yellow), "{line}");
        assert!(modifier.contains(Modifier::BOLD));
        assert!(line.contains("ctx 900,000/1,000,000 90%"), "{line}");
        // the busy state replaces "ready" with a spinner and what is happening
        let mut app = app();
        app.input.insert_str("go");
        app.update(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(screen(&app).contains("thinking\u{2026}"));
    }

    fn status_text(app: &App, width: u16) -> Vec<String> {
        status_lines(app, width)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn status_bar_times_the_turn_and_keeps_the_timings_after_it() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut app = app();
        app.input.insert_str("go");
        app.update_at(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            at(0),
        );
        // the clock follows the ticks while the turn runs
        app.update_at(Event::Tick, at(1_200));
        assert!(status_text(&app, 200)[0].contains("thinking\u{2026} 1.2s"));
        app.update_at(Event::Tick, at(2_500));
        assert!(status_text(&app, 200)[0].contains("thinking\u{2026} 2.5s"));
        app.update_at(
            request(TokenUsage {
                input: 10,
                output: 84,
                ..Default::default()
            }),
            at(2_600),
        );
        app.update_at(
            Event::Agent(AgentEvent::Timing(codeforme_core::RequestTiming::new(
                Duration::from_millis(850),
                Duration::from_millis(2_000),
            ))),
            at(2_600),
        );
        app.update_at(
            Event::Agent(AgentEvent::ToolCall {
                id: "t1".into(),
                name: "read_file".into(),
                input: json!({"path": "a"}),
            }),
            at(2_700),
        );
        let running = status_text(&app, 200).join(" ");
        assert!(running.contains("ttft 850ms, 42 tok/s"), "{running}");
        assert!(!running.contains("turn 1"), "{running}");
        app.update_at(Event::TurnFinished(Ok(FinishReason::EndTurn)), at(3_400));
        let done = status_text(&app, 200).join(" ");
        assert!(done.starts_with(" ready"), "{done}");
        assert!(
            done.contains("ttft 850ms, 42 tok/s \u{2502} turn 3.4s (1 req, 1 tool)"),
            "{done}"
        );
        // a narrow terminal drops the timings (the last segments) first, never the rest
        let narrow = status_text(&app, 40);
        assert!(narrow.len() <= STATUS_MAX_ROWS, "{narrow:?}");
        assert!(narrow[0].starts_with(" ready"), "{narrow:?}");
    }

    #[test]
    fn context_view_shows_the_text_and_cannot_inject_terminal_escapes() {
        let mut app = app();
        app.update(Event::Context(Box::new(ContextView {
            request: codeforme_core::ChatRequest {
                model: "m".into(),
                system: "sys \u{1b}]0;pwned\u{7}".into(),
                messages: vec![codeforme_core::Message::user_text("hi\u{1b}[31m there")],
                tools: Vec::new(),
                max_tokens: None,
                hints: Default::default(),
            },
            note: None,
            tools_known: true,
        })));
        let s = screen(&app);
        assert!(s.contains("Context (what the model sees)"), "{s}");
        assert!(s.contains("== system prompt"), "{s}");
        assert!(s.contains("  sys \\x1b]0;pwned\\x07"), "{s}");
        assert!(s.contains("  hi\\x1b[31m there"), "{s}");
        assert!(!s.contains('\u{1b}') && !s.contains('\u{7}'));
        // the wrapped body is kept for the width, so scrolling does not redo it
        assert_eq!(
            app.context_cache.borrow().as_ref().map(|c| c.0),
            Some(modal_text_width(Rect::new(0, 0, W, H)))
        );
    }

    #[test]
    fn context_body_text_cannot_pass_as_a_heading() {
        let line = |heading, text: &str| ContextLine {
            heading,
            text: text.into(),
        };
        let body = context_body(
            &[line(true, "[1] user"), line(false, "== [2] assistant")],
            40,
        );
        let text: Vec<String> = body
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(text, ["== [1] user", "  == [2] assistant"]);
        // a long body line stays indented when it wraps
        let long = context_body(&[line(false, &"x".repeat(50))], 20);
        assert!(long.len() > 1);
        assert!(long.iter().all(|l| l.spans[0].content.starts_with("  ")));
    }

    #[test]
    fn model_text_cannot_inject_terminal_escapes() {
        let mut app = app();
        app.update(Event::Agent(AgentEvent::Text {
            text: "bad \u{1b}[31mred\u{7} bell".into(),
        }));
        let s = screen(&app);
        assert!(s.contains("\\x1b[31mred\\x07 bell"), "{s}");
        assert!(!s.contains('\u{1b}'));
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    const LEFT: MouseButton = MouseButton::Left;

    /// Press at `from`, drag to `to`, release; the effects of the release.
    fn drag(app: &mut App, from: (u16, u16), to: (u16, u16)) -> Vec<Effect> {
        app.update(mouse(MouseEventKind::Down(LEFT), from.0, from.1));
        app.update(mouse(MouseEventKind::Drag(LEFT), to.0, to.1));
        app.update(mouse(MouseEventKind::Up(LEFT), to.0, to.1))
    }

    fn copied(effects: &[Effect]) -> Option<&str> {
        match effects {
            [Effect::CopyToClipboard(t)] => Some(t),
            _ => None,
        }
    }

    #[test]
    fn screen_positions_map_to_content_lines() {
        let mut app = conversation();
        for i in 0..60 {
            app.entries.push(Entry::Assistant(format!("line {i}")));
        }
        draw_app(&app);
        let v = app.view.get();
        assert!(v.area.width > 0 && v.area.height > 0);
        // (column, row offset into the area) -> expected (line offset, col)
        for (x, dy) in [(0, 0), (5, 1), (79, 2)] {
            let p = app.content_pos(v.area.x + x, v.area.y + dy);
            assert_eq!((p.line, p.col), (v.top + usize::from(dy), usize::from(x)));
        }
        // outside the area clamps to its edge
        let p = app.content_pos(500, 0);
        assert_eq!((p.line, p.col), (v.top, usize::from(v.area.width) - 1));
        // scrolled back: the same row is an earlier line
        app.scroll_top = Some(v.top - 1);
        assert_eq!(app.content_pos(0, v.area.y).line, v.top - 1);
    }

    #[test]
    fn dragging_copies_the_selected_text() {
        let mut app = conversation();
        draw_app(&app);
        let v = app.view.get();
        let lines = transcript_text(&app, v.area.width, v.top, 3);
        // from column 2 of the first line to column 3 (included) of the third
        let take = |s: &str, skip, n| s.chars().skip(skip).take(n).collect::<String>();
        let want = format!(
            "{}\n{}\n{}",
            take(&lines[0], 2, usize::MAX).trim_end(),
            lines[1].trim_end(),
            take(&lines[2], 0, 4).trim_end()
        );
        let (top, third) = (v.area.y, v.area.y + 2);
        // the same drag in both directions
        for (from, to) in [((2, top), (3, third)), ((3, third), (2, top))] {
            let effects = drag(&mut app, from, to);
            assert_eq!(copied(&effects), Some(want.as_str()), "{from:?} to {to:?}");
        }
    }

    #[test]
    fn a_click_without_a_drag_copies_nothing() {
        let mut app = conversation();
        draw_app(&app);
        let y = app.view.get().area.y;
        app.update(mouse(MouseEventKind::Down(LEFT), 3, y));
        assert!(app.selection.is_some());
        let effects = app.update(mouse(MouseEventKind::Up(LEFT), 3, y));
        assert!(effects.is_empty());
        assert!(app.selection.is_none());
    }

    #[test]
    fn selection_is_ignored_under_a_modal_and_cleared_by_a_key() {
        let mut app = conversation();
        draw_app(&app);
        let y = app.view.get().area.y;
        drag(&mut app, (0, y), (5, y));
        assert!(app.selection.is_some(), "kept after release");
        app.update(Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )));
        assert!(app.selection.is_none());
        app.update(Event::Permission(crate::app::PermissionPrompt {
            id: 1,
            tool: "bash".into(),
            summary: "ls".into(),
            preview: None,
            always: None,
            sandbox: None,
        }));
        app.update(mouse(MouseEventKind::Down(LEFT), 0, y));
        assert!(app.selection.is_none());
    }

    #[test]
    fn wide_characters_are_not_split_by_the_selection() {
        let mut app = app();
        app.entries
            .push(Entry::Assistant("\u{4f60}\u{597d}\u{4e16}\u{754c}".into()));
        draw_app(&app);
        let v = app.view.get();
        let lines = transcript_text(&app, v.area.width, 0, 10);
        let row = lines.iter().position(|l| l.contains('\u{597d}')).unwrap();
        let start = lines[row].find('\u{4f60}').unwrap();
        let col0 = u16::try_from(lines[row][..start].chars().count()).unwrap();
        let y = v.area.y + u16::try_from(row - v.top).unwrap();
        // column 1 is the right half of the first character, column 2 the left half of the
        // second: the selection keeps both whole
        let effects = drag(&mut app, (col0 + 1, y), (col0 + 2, y));
        assert_eq!(copied(&effects), Some("\u{4f60}\u{597d}"));
    }

    #[test]
    fn selected_cells_are_highlighted() {
        let mut app = conversation();
        draw_app(&app);
        let y = app.view.get().area.y;
        app.update(mouse(MouseEventKind::Down(LEFT), 2, y));
        app.update(mouse(MouseEventKind::Drag(LEFT), 4, y));
        let buf = draw_app(&app);
        let reversed: Vec<bool> = (0..7)
            .map(|x| buf[(x, y)].modifier.contains(Modifier::REVERSED))
            .collect();
        let text_w = line_text(&transcript_text_line(&app, y)).width();
        // 2..=4 are reversed, as far as the line has text there
        for (x, on) in reversed.into_iter().enumerate() {
            assert_eq!(on, (2..=4).contains(&x) && x < text_w, "column {x}");
        }
    }

    #[test]
    fn highlight_covers_whole_wide_characters() {
        let mut app = app();
        app.entries
            .push(Entry::Assistant("\u{4f60}\u{597d}\u{4e16}\u{754c}".into()));
        draw_app(&app);
        let v = app.view.get();
        let lines = transcript_text(&app, v.area.width, 0, 10);
        let row = lines.iter().position(|l| l.contains('\u{597d}')).unwrap();
        let col0 =
            u16::try_from(lines[row].chars().take_while(|c| *c != '\u{4f60}').count()).unwrap();
        let y = v.area.y + u16::try_from(row - v.top).unwrap();
        // from the right half of the first character to the left half of the second
        app.update(mouse(MouseEventKind::Down(LEFT), col0 + 1, y));
        app.update(mouse(MouseEventKind::Drag(LEFT), col0 + 2, y));
        let buf = draw_app(&app);
        // the backend only keeps the lead cell of a wide character (the terminal draws the
        // continuation with it)
        for dx in [0, 2] {
            assert!(
                buf[(col0 + dx, y)].modifier.contains(Modifier::REVERSED),
                "cell {dx}"
            );
        }
        assert!(!buf[(col0 + 4, y)].modifier.contains(Modifier::REVERSED));
    }

    fn transcript_text_line(app: &App, y: u16) -> Line<'static> {
        let v = app.view.get();
        let top = v.top + usize::from(y - v.area.y);
        Line::from(transcript_text(app, v.area.width, top, 1).remove(0))
    }
}
