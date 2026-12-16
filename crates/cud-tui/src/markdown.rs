//! Markdown to styled, already wrapped terminal lines.
//!
//! The transcript renders assistant text again on every frame, from the text received so
//! far, so this has to cope with unfinished input (an unclosed code fence is a code block
//! up to the end). Lines are wrapped here, to the width given, rather than by the widget,
//! so the caller knows exactly how many lines there are when it scrolls.

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub const STYLE_H1: Style = Style::new()
    .fg(Color::Cyan)
    .add_modifier(Modifier::BOLD.union(Modifier::UNDERLINED));
pub const STYLE_H2: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
pub const STYLE_H3: Style = Style::new().add_modifier(Modifier::BOLD);
pub const STYLE_BOLD: Style = Style::new().add_modifier(Modifier::BOLD);
pub const STYLE_ITALIC: Style = Style::new().add_modifier(Modifier::ITALIC);
pub const STYLE_STRIKE: Style = Style::new().add_modifier(Modifier::CROSSED_OUT);
pub const STYLE_INLINE_CODE: Style = Style::new().fg(Color::LightYellow);
pub const STYLE_CODE_BLOCK: Style = Style::new().fg(Color::Green).bg(Color::Indexed(236));
pub const STYLE_LINK: Style = Style::new()
    .fg(Color::Blue)
    .add_modifier(Modifier::UNDERLINED);
pub const STYLE_DIM: Style = Style::new().add_modifier(Modifier::DIM);

const BULLETS: [&str; 3] = ["\u{2022} ", "\u{25e6} ", "\u{25aa} "];
const QUOTE_BAR: &str = "\u{258e} ";
const RULE_CHAR: &str = "\u{2500}";
const RULE_MAX_WIDTH: usize = 40;
const LIST_INDENT: usize = 2;
const TABLE_SEPARATOR: &str = " \u{2502} ";
const ELLIPSIS: char = '\u{2026}';

enum Container {
    Quote,
    List(Option<u64>),
    Item { bullet: String, used: bool },
}

#[derive(Default)]
struct Table {
    rows: Vec<Vec<Vec<(String, Style)>>>,
    header_rows: usize,
}

struct Renderer {
    width: usize,
    lines: Vec<Line<'static>>,
    runs: Vec<(String, Style)>,
    styles: Vec<Style>,
    containers: Vec<Container>,
    code: Option<String>,
    link: Vec<String>,
    table: Option<Table>,
}

/// Render `markdown` into lines no wider than `width` columns.
pub fn render(markdown: &str, width: u16) -> Vec<Line<'static>> {
    let mut r = Renderer {
        width: usize::from(width).max(1),
        lines: Vec::new(),
        runs: Vec::new(),
        styles: vec![Style::new()],
        containers: Vec::new(),
        code: None,
        link: Vec::new(),
        table: None,
    };
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for event in Parser::new_ext(markdown, options) {
        r.event(event);
    }
    r.flush();
    while r.lines.last().is_some_and(|l| l.spans.is_empty()) {
        r.lines.pop();
    }
    r.lines
}

fn heading_style(level: HeadingLevel) -> Style {
    match level {
        HeadingLevel::H1 => STYLE_H1,
        HeadingLevel::H2 => STYLE_H2,
        _ => STYLE_H3,
    }
}

impl Renderer {
    fn style(&self) -> Style {
        *self.styles.last().expect("base style")
    }

    fn push_style(&mut self, s: Style) {
        let merged = self.style().patch(s);
        self.styles.push(merged);
    }

    fn pop_style(&mut self) {
        if self.styles.len() > 1 {
            self.styles.pop();
        }
    }

    fn run(&mut self, text: &str) {
        let style = self.style();
        self.runs.push((text.to_string(), style));
    }

    /// Spans in front of the first line and of the following lines of the current block.
    fn prefixes(&self) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
        let (mut first, mut rest) = (Vec::new(), Vec::new());
        for c in &self.containers {
            match c {
                Container::Quote => {
                    first.push(Span::styled(QUOTE_BAR, STYLE_DIM));
                    rest.push(Span::styled(QUOTE_BAR, STYLE_DIM));
                }
                Container::List(_) => {}
                Container::Item { bullet, used } => {
                    let pad = " ".repeat(bullet.width());
                    first.push(Span::raw(if *used { pad.clone() } else { bullet.clone() }));
                    rest.push(Span::raw(pad));
                }
            }
        }
        (first, rest)
    }

    fn mark_items_used(&mut self) {
        for c in &mut self.containers {
            if let Container::Item { used, .. } = c {
                *used = true;
            }
        }
    }

    fn blank_if_outer(&mut self) {
        if !self
            .containers
            .iter()
            .any(|c| matches!(c, Container::Item { .. }))
        {
            self.lines.push(Line::default());
        }
    }

    /// Wrap the pending inline text into lines under the container prefixes.
    fn flush(&mut self) {
        if self.runs.is_empty() {
            return;
        }
        let runs = std::mem::take(&mut self.runs);
        let (first, rest) = self.prefixes();
        let prefix_width: usize = first.iter().map(|s| s.content.width()).sum();
        let avail = self.width.saturating_sub(prefix_width).max(1);
        let wrapped = wrap(&runs, avail);
        for (i, spans) in wrapped.into_iter().enumerate() {
            let mut line: Vec<Span<'static>> = if i == 0 { first.clone() } else { rest.clone() };
            line.extend(spans);
            self.lines.push(Line::from(line));
        }
        self.mark_items_used();
    }

    fn code_block(&mut self, code: &str) {
        let (first, rest) = self.prefixes();
        let prefix_width: usize = first.iter().map(|s| s.content.width()).sum();
        let avail = self.width.saturating_sub(prefix_width).max(1);
        let mut n = 0;
        for raw in code.strip_suffix('\n').unwrap_or(code).split('\n') {
            for chunk in hard_split(&raw.replace('\t', "    "), avail) {
                let pad = avail.saturating_sub(chunk.width());
                let mut line = if n == 0 { first.clone() } else { rest.clone() };
                line.push(Span::styled(
                    format!("{chunk}{}", " ".repeat(pad)),
                    STYLE_CODE_BLOCK,
                ));
                self.lines.push(Line::from(line));
                n += 1;
            }
        }
        self.mark_items_used();
    }

    fn table_cell_end(&mut self) {
        let cell = std::mem::take(&mut self.runs);
        if let Some(t) = &mut self.table
            && let Some(row) = t.rows.last_mut()
        {
            row.push(cell);
        }
    }

    fn finish_table(&mut self) {
        let Some(t) = self.table.take() else { return };
        let cols = t.rows.iter().map(Vec::len).max().unwrap_or(0);
        let text =
            |cell: &Vec<(String, Style)>| cell.iter().map(|(s, _)| s.as_str()).collect::<String>();
        let widths: Vec<usize> = (0..cols)
            .map(|c| {
                t.rows
                    .iter()
                    .filter_map(|r| r.get(c))
                    .map(|cell| text(cell).width())
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let (prefix, _) = self.prefixes();
        for (ri, row) in t.rows.iter().enumerate() {
            let mut spans = prefix.clone();
            for (ci, w) in widths.iter().enumerate() {
                if ci > 0 {
                    spans.push(Span::styled(TABLE_SEPARATOR, STYLE_DIM));
                }
                let cell = row.get(ci).cloned().unwrap_or_default();
                let used: usize = cell.iter().map(|(s, _)| s.width()).sum();
                for (s, st) in cell {
                    let st = if ri < t.header_rows {
                        st.patch(STYLE_BOLD)
                    } else {
                        st
                    };
                    spans.push(Span::styled(s, st));
                }
                spans.push(Span::raw(" ".repeat(w.saturating_sub(used))));
            }
            self.lines.push(clip_line(Line::from(spans), self.width));
            if ri + 1 == t.header_rows {
                let rule = widths
                    .iter()
                    .map(|w| RULE_CHAR.repeat(*w))
                    .collect::<Vec<_>>()
                    .join(&format!("{RULE_CHAR}\u{253c}{RULE_CHAR}"));
                let mut spans = prefix.clone();
                spans.push(Span::styled(rule, STYLE_DIM));
                self.lines.push(clip_line(Line::from(spans), self.width));
            }
        }
        self.lines.push(Line::default());
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => match &mut self.code {
                Some(code) => code.push_str(&t),
                None => self.run(&t),
            },
            Event::Code(t) => {
                let s = self.style().patch(STYLE_INLINE_CODE);
                self.runs.push((t.to_string(), s));
            }
            Event::SoftBreak => self.run(" "),
            Event::HardBreak => self.run("\n"),
            Event::Html(t) | Event::InlineHtml(t) => self.run(&t),
            Event::Rule => {
                self.flush();
                let w = self.width.min(RULE_MAX_WIDTH);
                self.lines
                    .push(Line::from(Span::styled(RULE_CHAR.repeat(w), STYLE_DIM)));
                self.lines.push(Line::default());
            }
            Event::TaskListMarker(done) => self.run(if done { "[x] " } else { "[ ] " }),
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Heading { level, .. } => {
                self.flush();
                self.push_style(heading_style(level));
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.containers.push(Container::Quote);
            }
            Tag::CodeBlock(_) => {
                self.flush();
                self.code = Some(String::new());
            }
            Tag::List(start) => {
                self.flush();
                self.containers.push(Container::List(start));
            }
            Tag::Item => {
                self.flush();
                let depth = self
                    .containers
                    .iter()
                    .filter(|c| matches!(c, Container::List(_)))
                    .count();
                let bullet = match self.containers.iter_mut().rev().find_map(|c| match c {
                    Container::List(n) => Some(n),
                    _ => None,
                }) {
                    Some(Some(n)) => {
                        let b = format!("{n}. ");
                        *n += 1;
                        b
                    }
                    _ => BULLETS[depth.saturating_sub(1) % BULLETS.len()].to_string(),
                };
                let bullet = format!("{}{bullet}", " ".repeat(LIST_INDENT.saturating_sub(2)));
                self.containers.push(Container::Item {
                    bullet,
                    used: false,
                });
            }
            Tag::Emphasis => self.push_style(STYLE_ITALIC),
            Tag::Strong => self.push_style(STYLE_BOLD),
            Tag::Strikethrough => self.push_style(STYLE_STRIKE),
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                self.link.push(dest_url.to_string());
                self.push_style(STYLE_LINK);
            }
            Tag::Table(_) => {
                self.flush();
                self.table = Some(Table::default());
            }
            Tag::TableHead => {
                if let Some(t) = &mut self.table {
                    t.rows.push(Vec::new());
                }
            }
            Tag::TableRow => {
                if let Some(t) = &mut self.table {
                    t.rows.push(Vec::new());
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                self.blank_if_outer();
            }
            TagEnd::Heading(_) => {
                self.flush();
                self.pop_style();
                self.lines.push(Line::default());
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.containers.pop();
                self.blank_if_outer();
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    self.code_block(&code);
                }
                self.blank_if_outer();
            }
            TagEnd::List(_) => {
                self.flush();
                self.containers.pop();
                self.blank_if_outer();
            }
            TagEnd::Item => {
                self.flush();
                self.containers.pop();
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => self.pop_style(),
            TagEnd::Link | TagEnd::Image => {
                self.pop_style();
                if let Some(url) = self.link.pop() {
                    let s = self.style().patch(STYLE_DIM);
                    self.runs.push((format!(" ({url})"), s));
                }
            }
            TagEnd::TableCell => self.table_cell_end(),
            TagEnd::TableHead => {
                if let Some(t) = &mut self.table {
                    t.header_rows = t.rows.len();
                }
            }
            TagEnd::Table => self.finish_table(),
            _ => {}
        }
    }
}

fn clip_line(line: Line<'static>, width: usize) -> Line<'static> {
    let total: usize = line.spans.iter().map(|s| s.content.width()).sum();
    if total <= width {
        return line;
    }
    let mut left = width.saturating_sub(1);
    let mut spans = Vec::new();
    for s in line.spans {
        if left == 0 {
            break;
        }
        let mut kept = String::new();
        for c in s.content.chars() {
            let w = c.width().unwrap_or(0);
            if w > left {
                left = 0;
                break;
            }
            left -= w;
            kept.push(c);
        }
        spans.push(Span::styled(kept, s.style));
    }
    spans.push(Span::raw(ELLIPSIS.to_string()));
    Line::from(spans)
}

/// Split `s` into pieces of at most `width` columns.
pub fn hard_split(s: &str, width: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut used = 0;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width && used > 0 {
            out.push(String::new());
            used = 0;
        }
        out.last_mut().expect("never empty").push(c);
        used += w;
    }
    out
}

/// Word-wrap plain `text` (newlines kept) to `width` columns in one style.
pub fn wrap_plain(text: &str, style: Style, width: usize) -> Vec<Line<'static>> {
    wrap(&[(text.to_string(), style)], width.max(1))
        .into_iter()
        .map(Line::from)
        .collect()
}

/// Greedy word wrap of styled runs to `width` columns. A `\n` in a run forces a break.
fn wrap(runs: &[(String, Style)], width: usize) -> Vec<Vec<Span<'static>>> {
    let mut lines: Vec<Vec<Span<'static>>> = vec![Vec::new()];
    let mut used = 0usize;
    // whitespace waiting for the next word; dropped at a line start or end
    let mut pending: Vec<(String, Style)> = Vec::new();
    let mut pending_width = 0usize;
    let new_line = |lines: &mut Vec<Vec<Span<'static>>>, used: &mut usize| {
        lines.push(Vec::new());
        *used = 0;
    };
    for (text, style) in runs {
        let mut rest = text.as_str();
        while !rest.is_empty() {
            let c = rest.chars().next().expect("not empty");
            if c == '\n' {
                pending.clear();
                new_line(&mut lines, &mut used);
                rest = &rest[1..];
                continue;
            }
            let is_space = c.is_whitespace();
            let end = rest
                .char_indices()
                .find(|(_, ch)| *ch == '\n' || ch.is_whitespace() != is_space)
                .map_or(rest.len(), |(i, _)| i);
            let (word, tail) = rest.split_at(end);
            rest = tail;
            if is_space {
                // collapses to one space, and only between words
                if used > 0 {
                    pending = vec![(" ".to_string(), *style)];
                    pending_width = 1;
                }
                continue;
            }
            let ww = word.width();
            if used > 0 && used + pending_width + ww > width {
                pending.clear();
                new_line(&mut lines, &mut used);
            }
            for (sp, st) in pending.drain(..) {
                used += sp.width();
                lines.last_mut().expect("line").push(Span::styled(sp, st));
            }
            if ww <= width.saturating_sub(used) {
                used += ww;
                lines
                    .last_mut()
                    .expect("line")
                    .push(Span::styled(word.to_string(), *style));
            } else {
                // longer than a whole line: break it anywhere
                for piece in hard_split(word, width) {
                    if used + piece.width() > width {
                        new_line(&mut lines, &mut used);
                    }
                    used += piece.width();
                    lines
                        .last_mut()
                        .expect("line")
                        .push(Span::styled(piece, *style));
                }
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line<'_>]) -> Vec<String> {
        lines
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

    /// The style of the first span containing `needle`.
    fn style_of(lines: &[Line<'_>], needle: &str) -> Style {
        lines
            .iter()
            .flat_map(|l| &l.spans)
            .find(|s| s.content.contains(needle))
            .unwrap_or_else(|| panic!("no span with {needle:?} in {lines:?}"))
            .style
    }

    #[test]
    fn text_table() {
        // (markdown, width, expected lines)
        let rule = "\u{2500}".repeat(40);
        let cases: &[(&str, u16, &[&str])] = &[
            ("hello world", 80, &["hello world"]),
            ("a\n\nb", 80, &["a", "", "b"]),
            ("soft\nbreak", 80, &["soft break"]),
            ("hard  \nbreak", 80, &["hard", "break"]),
            ("one two three four", 9, &["one two", "three", "four"]),
            ("abcdefghij", 4, &["abcd", "efgh", "ij"]),
            ("# Title\n\ntext", 80, &["Title", "", "text"]),
            (
                "- a\n- b\n- c",
                80,
                &["\u{2022} a", "\u{2022} b", "\u{2022} c"],
            ),
            ("1. one\n2. two", 80, &["1. one", "2. two"]),
            (
                "- outer\n  - inner\n- next",
                80,
                &["\u{2022} outer", "  \u{25e6} inner", "\u{2022} next"],
            ),
            (
                "- a long item that wraps around",
                14,
                &["\u{2022} a long item", "  that wraps", "  around"],
            ),
            ("> quote\n> more", 80, &["\u{258e} quote more"]),
            ("```rust\nfn main() {}\n```", 12, &["fn main() {}"]),
            ("```\none\ntwo\n```\nafter", 8, &["one", "two", "", "after"]),
            // an unfinished fence (streaming) is still a code block
            ("```\nlet x = 1;", 20, &["let x = 1;"]),
            ("[docs](https://x.io/a)", 80, &["docs (https://x.io/a)"]),
            ("---", 80, &[rule.as_str()]),
            (
                "- [x] done\n- [ ] todo",
                80,
                &["\u{2022} [x] done", "\u{2022} [ ] todo"],
            ),
            (
                "| a | b |\n|---|---|\n| 1 | 22 |",
                80,
                &[
                    "a \u{2502} b",
                    "\u{2500}\u{2500}\u{253c}\u{2500}\u{2500}\u{2500}",
                    "1 \u{2502} 22",
                ],
            ),
            ("", 80, &[]),
        ];
        for (md, width, want) in cases {
            let got = plain(&render(md, *width));
            assert_eq!(&got, want, "markdown {md:?} at width {width}");
        }
    }

    #[test]
    fn styles_table() {
        let lines = render(
            "# Big\n\n## Mid\n\n**bold** and *italic* and ~~gone~~ and `code`\n\n```\nblock\n```\n\n[linktext](http://u)",
            80,
        );
        for (needle, want) in [
            ("Big", STYLE_H1),
            ("Mid", STYLE_H2),
            ("bold", STYLE_BOLD),
            ("italic", STYLE_ITALIC),
            ("gone", STYLE_STRIKE),
            ("code", STYLE_INLINE_CODE),
            ("block", STYLE_CODE_BLOCK),
            ("linktext", STYLE_LINK),
        ] {
            let got = style_of(&lines, needle);
            assert_eq!(got, want, "{needle}");
        }
        // code blocks fill their width so the background reads as a block
        let block = render("```\nx\n```", 10);
        assert_eq!(block[0].spans.last().unwrap().content.len(), 10);
        // nested emphasis combines
        let both = render("***both***", 80);
        let s = style_of(&both, "both");
        assert!(s.add_modifier.contains(Modifier::BOLD | Modifier::ITALIC));
    }

    #[test]
    fn lines_never_exceed_the_width() {
        let md = "# Heading that is quite long indeed\n\n- item with `inline code` and a veryveryverylongwordthatcannotfit here\n\n> quoted text that also needs wrapping at some point\n\n```\nsome code line that is far too wide for the box\n```\n\n| col a | col b is wide |\n|---|---|\n| x | y |";
        for width in [10u16, 17, 33, 80] {
            for line in render(md, width) {
                let w: usize = line.spans.iter().map(|s| s.content.width()).sum();
                assert!(w <= usize::from(width), "width {width}: {line:?}");
            }
        }
    }
}
