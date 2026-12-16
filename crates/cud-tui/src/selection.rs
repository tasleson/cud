//! Mouse selection in the transcript: a linear (stream) selection like a terminal's, kept in
//! content coordinates so it stays on the same text when the view scrolls.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// A cell of the wrapped transcript: line index and display column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub line: usize,
    pub col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: Pos,
    pub cursor: Pos,
    /// The mouse moved after the button went down. A plain click selects nothing.
    pub dragged: bool,
}

impl Selection {
    pub fn new(at: Pos) -> Selection {
        Selection {
            anchor: at,
            cursor: at,
            dragged: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.dragged
    }

    /// The ends in reading order, both cells included.
    pub fn ordered(&self) -> (Pos, Pos) {
        (self.anchor.min(self.cursor), self.anchor.max(self.cursor))
    }

    /// The display columns `[from, to)` selected on `line`, whose text is `width` cells
    /// wide; `None` when none of its cells are.
    pub fn cols_on(&self, line: usize, width: usize) -> Option<(usize, usize)> {
        if self.is_empty() {
            return None;
        }
        let (start, end) = self.ordered();
        if line < start.line || line > end.line {
            return None;
        }
        let from = if line == start.line { start.col } else { 0 };
        let to = if line == end.line {
            end.col.saturating_add(1)
        } else {
            width
        };
        let to = to.min(width);
        (from < to).then_some((from, to))
    }

    /// The selected text of `lines`, which start at content line `first`: each line's
    /// selected part without trailing blanks, joined by newlines.
    pub fn text(&self, first: usize, lines: &[String]) -> String {
        lines
            .iter()
            .enumerate()
            .map(|(i, line)| match self.cols_on(first + i, line.width()) {
                Some((from, to)) => slice_cols(line, from, to).trim_end().to_string(),
                None => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The characters of `text` that occupy display columns `[from, to)`. A wide character
/// that is cut by either edge is kept whole.
pub fn slice_cols(text: &str, from: usize, to: usize) -> String {
    let mut col = 0;
    let mut out = String::new();
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if col < to && col + w.max(1) > from {
            out.push(c);
        }
        col += w;
    }
    out
}

/// `[from, to)` grown to the edges of the characters it touches, so that a highlight
/// covers exactly what [`slice_cols`] copies.
pub fn widen_to_chars(text: &str, from: usize, to: usize) -> (usize, usize) {
    let (mut lo, mut hi) = (from, to);
    let mut col = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if col < to && col + w.max(1) > from {
            lo = lo.min(col);
            hi = hi.max(col + w);
        }
        col += w;
    }
    (lo, hi)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos(line: usize, col: usize) -> Pos {
        Pos { line, col }
    }

    fn sel(anchor: Pos, cursor: Pos) -> Selection {
        Selection {
            anchor,
            cursor,
            dragged: true,
        }
    }

    #[test]
    fn ordered_normalizes_a_reversed_drag() {
        let forward = sel(pos(1, 4), pos(3, 2));
        let backward = sel(pos(3, 2), pos(1, 4));
        assert_eq!(forward.ordered(), (pos(1, 4), pos(3, 2)));
        assert_eq!(backward.ordered(), forward.ordered());
        // same line, cursor left of the anchor
        assert_eq!(sel(pos(2, 9), pos(2, 3)).ordered(), (pos(2, 3), pos(2, 9)));
    }

    #[test]
    fn cols_on_covers_first_middle_last_and_single_lines() {
        let s = sel(pos(1, 4), pos(3, 2));
        // (selection, line, line width) -> columns
        let cases = [
            (s, 0, 10, None),
            (s, 1, 10, Some((4, 10))),
            (s, 2, 7, Some((0, 7))),
            (s, 3, 10, Some((0, 3))),
            (s, 4, 10, None),
            (sel(pos(2, 3), pos(2, 5)), 2, 10, Some((3, 6))),
            // the cursor past the end of a short line
            (sel(pos(2, 3), pos(2, 50)), 2, 10, Some((3, 10))),
            // the start is past the end of the line
            (sel(pos(2, 30), pos(3, 1)), 2, 10, None),
            (Selection::new(pos(2, 3)), 2, 10, None),
        ];
        for (s, line, width, want) in cases {
            assert_eq!(s.cols_on(line, width), want, "{s:?} line {line}");
        }
    }

    #[test]
    fn slice_cols_keeps_wide_characters_whole() {
        // "a世界b": a=0, 世=1..3, 界=3..5, b=5
        let cases = [
            ("a世界b", 0, 1, "a"),
            ("a世界b", 1, 3, "世"),
            ("a世界b", 2, 4, "世界"),
            ("a世界b", 3, 6, "界b"),
            ("a世界b", 0, 99, "a世界b"),
            ("abc", 5, 9, ""),
        ];
        for (text, from, to, want) in cases {
            assert_eq!(slice_cols(text, from, to), want, "{text} {from}..{to}");
        }
    }

    #[test]
    fn widen_to_chars_covers_cut_wide_characters() {
        let cases = [
            ("a世界b", 2, 3, (1, 3)),
            ("a世界b", 2, 4, (1, 5)),
            ("a世界b", 0, 1, (0, 1)),
            ("a世界b", 3, 6, (3, 6)),
        ];
        for (text, from, to, want) in cases {
            assert_eq!(widen_to_chars(text, from, to), want, "{text} {from}..{to}");
        }
    }

    #[test]
    fn text_spans_lines_and_trims_trailing_blanks() {
        let lines: Vec<String> = ["hello world", "", "a世界   ", "tail"]
            .into_iter()
            .map(String::from)
            .collect();
        // from "world" on line 10 to the CJK char on line 12 (col 2 is inside 世)
        let s = sel(pos(10, 6), pos(12, 2));
        assert_eq!(s.text(10, &lines[..3]), "world\n\na世");
        // reversed gives the same text
        let r = sel(pos(12, 2), pos(10, 6));
        assert_eq!(r.text(10, &lines[..3]), "world\n\na世");
        // everything, with the trailing blanks of line 12 gone
        let all = sel(pos(10, 0), pos(13, 99));
        assert_eq!(all.text(10, &lines), "hello world\n\na世界\ntail");
    }
}
