//! Positions. The model talks in 1-based lines and 1-based columns counted in characters
//! (Unicode scalar values) or in symbol names; a server counts `character` in UTF-16 code
//! units, UTF-8 bytes or code points, whichever was negotiated. These functions convert.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encoding {
    Utf8,
    /// What every server supports and the default of the protocol.
    #[default]
    Utf16,
    Utf32,
}

impl Encoding {
    /// From the `positionEncoding` a server announced (`utf-8`, `utf-16`, `utf-32`).
    pub fn from_name(name: Option<&str>) -> Encoding {
        match name {
            Some("utf-8") => Encoding::Utf8,
            Some("utf-32") => Encoding::Utf32,
            _ => Encoding::Utf16,
        }
    }

    /// How many units `c` takes in this encoding.
    pub fn width(self, c: char) -> usize {
        match self {
            Encoding::Utf8 => c.len_utf8(),
            Encoding::Utf16 => c.len_utf16(),
            Encoding::Utf32 => 1,
        }
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum PositionError {
    #[error("line {line} is out of range: the file has {count} lines")]
    Line { line: usize, count: usize },
    #[error("column {column} is out of range: line {line} has {max} columns (1..={max})")]
    Column {
        line: usize,
        column: usize,
        max: usize,
    },
    #[error("`{symbol}` does not occur{nth} on line {line}: {text}")]
    Symbol {
        symbol: String,
        nth: String,
        line: usize,
        text: String,
    },
    #[error("give either a column or a symbol name to locate the position on line {0}")]
    Unspecified(usize),
}

/// The UTF-8 byte order mark: not a character of the first line, for the model or the servers.
pub const BOM: &str = "\u{feff}";

/// `text` without a leading byte order mark.
pub fn strip_bom(text: &str) -> &str {
    text.strip_prefix(BOM).unwrap_or(text)
}

/// The lines of a text as language servers see them: `\n` and `\r\n` end a line (a lone `\r`
/// does not, as in rust-analyzer), and a leading byte order mark belongs to no line.
pub struct Lines<'a> {
    text: &'a str,
    /// Byte range of each line, terminator excluded.
    ranges: Vec<(usize, usize)>,
}

impl<'a> Lines<'a> {
    pub fn new(text: &'a str) -> Lines<'a> {
        let bytes = text.as_bytes();
        let mut ranges = Vec::new();
        let mut start = text.len() - strip_bom(text).len();
        for (i, _) in bytes.iter().enumerate().filter(|&(_, &b)| b == b'\n') {
            let end = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            ranges.push((start, end));
            start = i + 1;
        }
        ranges.push((start, bytes.len()));
        Lines { text, ranges }
    }

    /// Number of lines; the text after a final terminator counts as an empty line.
    pub fn count(&self) -> usize {
        self.ranges.len()
    }

    /// Text of the 0-based line.
    pub fn get(&self, line0: usize) -> Option<&'a str> {
        self.ranges.get(line0).map(|&(s, e)| &self.text[s..e])
    }
}

/// The server's `character` for the 1-based character column `column` of `line`. The
/// column just past the last character is allowed (the end of the line).
pub fn to_character(line: &str, column: usize, enc: Encoding) -> Option<u32> {
    let before = column.checked_sub(1)?;
    let mut units = 0usize;
    let mut chars = line.chars();
    for _ in 0..before {
        units += enc.width(chars.next()?);
    }
    u32::try_from(units).ok()
}

/// The 1-based character column of the server's `character` on `line`. A `character`
/// inside a multi-unit character maps to that character; one past the end, to the end.
pub fn from_character(line: &str, character: u32, enc: Encoding) -> usize {
    let mut units = 0usize;
    let mut column = 1;
    for c in line.chars() {
        let next = units + enc.width(c);
        if next > character as usize {
            return column;
        }
        units = next;
        column += 1;
    }
    column
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The 1-based character column where the `nth` (1-based) whole-word occurrence of
/// `symbol` starts in `line`. A symbol that does not begin or end with a word character
/// (an operator, `#[derive]`) only has to match as text.
pub fn find_symbol(line: &str, symbol: &str, nth: usize) -> Option<usize> {
    if symbol.is_empty() || nth == 0 {
        return None;
    }
    let first_word = symbol.chars().next().is_some_and(is_word_char);
    let last_word = symbol.chars().next_back().is_some_and(is_word_char);
    let mut seen = 0;
    for (byte, _) in line.match_indices(symbol) {
        let before = line[..byte].chars().next_back();
        let after = line[byte + symbol.len()..].chars().next();
        let ok = !(first_word && before.is_some_and(is_word_char))
            && !(last_word && after.is_some_and(is_word_char));
        if ok {
            seen += 1;
            if seen == nth {
                return Some(line[..byte].chars().count() + 1);
            }
        }
    }
    None
}

/// What the model said about where on a line.
#[derive(Debug, Clone, Copy, Default)]
pub struct Target<'a> {
    /// 1-based, in characters.
    pub column: Option<usize>,
    pub symbol: Option<&'a str>,
    /// Which occurrence of the symbol on the line (default the first).
    pub occurrence: Option<usize>,
}

/// The 1-based character column a [`Target`] names on the 1-based `line` of `text`, with
/// the text of that line.
pub fn resolve<'a>(
    text: &'a str,
    line: usize,
    target: Target<'_>,
) -> Result<(usize, &'a str), PositionError> {
    let lines = Lines::new(text);
    let line_text = line
        .checked_sub(1)
        .and_then(|l| lines.get(l))
        .ok_or(PositionError::Line {
            line,
            count: lines.count(),
        })?;
    let column = match (target.column, target.symbol) {
        (Some(c), _) => {
            let max = line_text.chars().count() + 1;
            if c == 0 || c > max {
                return Err(PositionError::Column {
                    line,
                    column: c,
                    max,
                });
            }
            c
        }
        (None, Some(sym)) => {
            let nth = target.occurrence.unwrap_or(1);
            find_symbol(line_text, sym, nth).ok_or_else(|| PositionError::Symbol {
                symbol: sym.to_string(),
                nth: if nth > 1 {
                    format!(" {nth} times")
                } else {
                    String::new()
                },
                line,
                text: line_text.trim().to_string(),
            })?
        }
        (None, None) => return Err(PositionError::Unspecified(line)),
    };
    Ok((column, line_text))
}

#[cfg(test)]
mod tests {
    use super::*;

    // e-acute is 2 bytes / 1 unit, the rocket 4 bytes / 2 units / 1 code point
    const LINE: &str = "a\u{e9}\u{1f680}b";

    #[test]
    fn columns_convert_for_each_encoding() {
        // (1-based column, utf8, utf16, utf32)
        for (col, u8_, u16_, u32_) in [
            (1, 0, 0, 0),
            (2, 1, 1, 1),
            (3, 3, 2, 2),
            (4, 7, 4, 3),
            (5, 8, 5, 4),
        ] {
            assert_eq!(
                to_character(LINE, col, Encoding::Utf8),
                Some(u8_),
                "utf8 {col}"
            );
            assert_eq!(
                to_character(LINE, col, Encoding::Utf16),
                Some(u16_),
                "utf16 {col}"
            );
            assert_eq!(
                to_character(LINE, col, Encoding::Utf32),
                Some(u32_),
                "utf32 {col}"
            );
            // and back
            assert_eq!(from_character(LINE, u8_, Encoding::Utf8), col);
            assert_eq!(from_character(LINE, u16_, Encoding::Utf16), col);
            assert_eq!(from_character(LINE, u32_, Encoding::Utf32), col);
        }
        assert_eq!(to_character(LINE, 6, Encoding::Utf16), None, "past the end");
        assert_eq!(to_character(LINE, 0, Encoding::Utf16), None);
    }

    #[test]
    fn a_character_inside_a_wide_one_maps_to_it_and_past_the_end_clamps() {
        assert_eq!(
            from_character(LINE, 3, Encoding::Utf16),
            3,
            "second half of a surrogate pair"
        );
        assert_eq!(from_character(LINE, 2, Encoding::Utf8), 2, "inside e-acute");
        assert_eq!(from_character(LINE, 99, Encoding::Utf16), 5);
    }

    #[test]
    fn encoding_is_negotiated_from_the_server_name() {
        assert_eq!(Encoding::from_name(Some("utf-8")), Encoding::Utf8);
        assert_eq!(Encoding::from_name(Some("utf-32")), Encoding::Utf32);
        assert_eq!(Encoding::from_name(Some("utf-16")), Encoding::Utf16);
        assert_eq!(Encoding::from_name(Some("ebcdic")), Encoding::Utf16);
        assert_eq!(Encoding::from_name(None), Encoding::Utf16);
    }

    #[test]
    fn lines_split_like_the_protocol() {
        // (text, its lines)
        for (text, want) in [
            ("a\nb\r\nc\rd\n", &["a", "b", "c\rd", ""][..]),
            ("", &[""]),
            ("\r\n\n", &["", "", ""]),
            ("a\r", &["a\r"]),
            ("\u{feff}a\nb", &["a", "b"]),
            ("\u{feff}", &[""]),
            ("a\u{feff}\nb", &["a\u{feff}", "b"]),
        ] {
            let l = Lines::new(text);
            let got: Vec<&str> = (0..l.count()).map(|i| l.get(i).unwrap()).collect();
            assert_eq!(got, want, "{text:?}");
            assert_eq!(l.get(want.len()), None);
        }
    }

    #[test]
    fn a_byte_order_mark_does_not_shift_columns() {
        let text = "\u{feff}fn main() {}\n";
        let (col, line) = resolve(
            text,
            1,
            Target {
                symbol: Some("fn"),
                ..Target::default()
            },
        )
        .unwrap();
        assert_eq!((col, line), (1, "fn main() {}"));
        assert_eq!(strip_bom(text), "fn main() {}\n");
        assert_eq!(strip_bom("x"), "x");
    }

    #[test]
    fn symbols_match_whole_words_and_count_characters() {
        let line = "let r\u{e9}sum\u{e9} = foo(foo_bar, foo);";
        assert_eq!(find_symbol(line, "foo", 1), Some(14));
        assert_eq!(find_symbol(line, "foo", 2), Some(27));
        assert_eq!(find_symbol(line, "foo", 3), None);
        assert_eq!(find_symbol(line, "foo_bar", 1), Some(18));
        assert_eq!(find_symbol(line, "r\u{e9}sum\u{e9}", 1), Some(5));
        assert_eq!(find_symbol(line, "oo", 1), None, "inside a word");
        assert_eq!(find_symbol("a == b", "==", 1), Some(3));
        assert_eq!(find_symbol(line, "", 1), None);
    }

    #[test]
    fn resolve_uses_a_column_or_a_symbol_and_explains_failures() {
        let text = "fn main() {\n    let x = 1;\n}\n";
        let sym = |s| Target {
            symbol: Some(s),
            ..Target::default()
        };
        assert_eq!(resolve(text, 2, sym("x")).unwrap(), (9, "    let x = 1;"));
        assert_eq!(
            resolve(
                text,
                1,
                Target {
                    column: Some(4),
                    ..Target::default()
                }
            )
            .unwrap()
            .0,
            4
        );
        // a column wins over a symbol
        assert_eq!(
            resolve(
                text,
                1,
                Target {
                    column: Some(1),
                    symbol: Some("main"),
                    occurrence: None
                }
            )
            .unwrap()
            .0,
            1
        );
        for (line, target, want) in [
            (9, sym("x"), "line 9 is out of range: the file has 4 lines"),
            (0, sym("x"), "line 0 is out of range"),
            (2, sym("y"), "`y` does not occur on line 2: let x = 1;"),
            (
                1,
                Target {
                    column: Some(99),
                    ..Target::default()
                },
                "column 99 is out of range",
            ),
            (1, Target::default(), "give either a column or a symbol"),
        ] {
            let err = resolve(text, line, target).unwrap_err().to_string();
            assert!(err.contains(want), "{err}");
        }
    }
}
