//! A small, non-recursive HTML tag scanner. It is not a parser: it exists to size up an
//! untrusted page cheaply (how deeply are elements nested, how many are there) before the
//! recursive libraries see it, and to flatten a page those libraries must not see to text.

/// Elements that never have content or an end tag.
const VOID: &[&str] = &[
    "area", "base", "basefont", "bgsound", "br", "col", "embed", "frame", "hr", "img", "input",
    "keygen", "link", "meta", "param", "source", "track", "wbr",
];
/// The open elements a start tag closes implicitly, so a list or table written without
/// end tags is flat, as a browser reads it.
fn implicitly_closes(name: &str) -> &'static [&'static str] {
    match name.to_ascii_lowercase().as_str() {
        "li" => &["li"],
        "dt" | "dd" => &["dt", "dd"],
        "p" => &["p"],
        "option" => &["option"],
        "td" | "th" => &["td", "th"],
        "tr" => &["td", "th", "tr"],
        "thead" | "tbody" | "tfoot" => &["td", "th", "tr", "thead", "tbody", "tfoot"],
        _ => &[],
    }
}

/// Elements whose content is not markup.
const RAW_TEXT: &[&str] = &["script", "style"];
/// Elements where `/>` really closes the element, as it does not in HTML.
const FOREIGN: &[&str] = &["svg", "math"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Token<'a> {
    Open { name: &'a str, self_closing: bool },
    Close(&'a str),
    Text(&'a str),
}

pub struct Tokens<'a> {
    html: &'a str,
    pos: usize,
}

pub fn tokens(html: &str) -> Tokens<'_> {
    Tokens { html, pos: 0 }
}

fn is_name_end(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'/' | b'>')
}

impl<'a> Tokens<'a> {
    /// The position just after the `>` that ends the tag whose attributes start at `from`;
    /// quoted values may hold a `>`.
    fn tag_end(&self, from: usize) -> usize {
        let mut quote = None;
        for (i, &b) in self.html.as_bytes()[from..].iter().enumerate() {
            match (quote, b) {
                (None, b'>') => return from + i + 1,
                (None, b'"' | b'\'') => quote = Some(b),
                (Some(q), b) if b == q => quote = None,
                _ => {}
            }
        }
        self.html.len()
    }

    fn skip_past(&mut self, from: usize, needle: &str) {
        self.pos = self.html[from..]
            .find(needle)
            .map_or(self.html.len(), |i| from + i + needle.len());
    }

    /// Where the raw text of `<name>` ends: at the next `</name`, in any case.
    fn raw_text_end(&self, name: &str) -> usize {
        let bytes = self.html.as_bytes();
        let want = name.as_bytes();
        let mut i = self.pos;
        while let Some(off) = bytes[i..].iter().position(|&b| b == b'<') {
            let at = i + off;
            if bytes.len() >= at + 2 + want.len()
                && bytes[at + 1] == b'/'
                && bytes[at + 2..at + 2 + want.len()].eq_ignore_ascii_case(want)
            {
                return at;
            }
            i = at + 1;
        }
        bytes.len()
    }
}

impl<'a> Iterator for Tokens<'a> {
    type Item = Token<'a>;

    fn next(&mut self) -> Option<Token<'a>> {
        let html = self.html;
        let bytes = html.as_bytes();
        loop {
            if self.pos >= bytes.len() {
                return None;
            }
            if bytes[self.pos] != b'<' {
                let end = html[self.pos..]
                    .find('<')
                    .map_or(html.len(), |i| self.pos + i);
                let text = &html[self.pos..end];
                self.pos = end;
                return Some(Token::Text(text));
            }
            let at = self.pos;
            if html[at..].starts_with("<!--") {
                self.skip_past(at + 4, "-->");
                continue;
            }
            let next = bytes.get(at + 1).copied();
            let closing = next == Some(b'/');
            let name_start = at + 1 + usize::from(closing);
            let name_end = bytes[name_start.min(bytes.len())..]
                .iter()
                .position(|&b| is_name_end(b))
                .map_or(bytes.len(), |i| name_start + i);
            let name = &html[name_start.min(bytes.len())..name_end];
            let is_tag = bytes
                .get(name_start)
                .is_some_and(|b| b.is_ascii_alphabetic());
            if !is_tag {
                if matches!(next, Some(b'!' | b'?' | b'/')) {
                    // a doctype, a processing instruction or a bogus comment
                    self.pos = self.tag_end(at + 1);
                    continue;
                }
                self.pos = at + 1;
                return Some(Token::Text("<"));
            }
            let end = self.tag_end(name_end);
            self.pos = end;
            if closing {
                return Some(Token::Close(name));
            }
            let self_closing = end >= 2 && bytes[end - 1] == b'>' && bytes[end - 2] == b'/';
            if !self_closing && RAW_TEXT.iter().any(|t| name.eq_ignore_ascii_case(t)) {
                self.pos = self.raw_text_end(name);
            }
            return Some(Token::Open { name, self_closing });
        }
    }
}

fn is_one_of(name: &str, set: &[&str]) -> bool {
    set.iter().any(|t| name.eq_ignore_ascii_case(t))
}

/// How big a page's element tree is, as far as a scan can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Shape {
    pub max_depth: usize,
    pub elements: usize,
}

/// The deepest nesting and the number of elements in `html`. The scan stops as soon as
/// either passes its limit, so the answer is then only "more than that" and the cost is
/// bounded by the page and the limits, however hostile the page.
pub fn shape(html: &str, max_depth: usize, max_elements: usize) -> Shape {
    let mut shape = Shape::default();
    let mut open: Vec<&str> = Vec::new();
    let mut foreign = 0usize;
    for token in tokens(html) {
        match token {
            Token::Text(_) => {}
            Token::Open { name, self_closing } => {
                shape.elements += 1;
                if is_one_of(name, VOID) {
                    continue;
                }
                let in_foreign = foreign > 0 || is_one_of(name, FOREIGN);
                if self_closing && in_foreign {
                    continue;
                }
                let closes = implicitly_closes(name);
                while open.last().is_some_and(|top| is_one_of(top, closes)) {
                    open.pop();
                }
                if is_one_of(name, FOREIGN) {
                    foreign += 1;
                }
                open.push(name);
                shape.max_depth = shape.max_depth.max(open.len());
                if shape.max_depth > max_depth || shape.elements > max_elements {
                    return shape;
                }
            }
            Token::Close(name) => {
                if let Some(i) = open.iter().rposition(|t| t.eq_ignore_ascii_case(name)) {
                    foreign -= open[i..].iter().filter(|t| is_one_of(t, FOREIGN)).count();
                    open.truncate(i);
                }
            }
        }
    }
    shape
}

/// The character a named or numeric entity stands for; the few that text has.
fn entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ => {
            let digits = name.strip_prefix('#')?;
            let code = match digits.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => digits.parse().ok()?,
            };
            char::from_u32(code).filter(|c| *c != '\0')
        }
    }
}

/// The longest entity name looked for after a `&`.
const MAX_ENTITY_LEN: usize = 10;

fn push_decoded(out: &mut String, text: &str) {
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let decoded = rest[1..]
            .char_indices()
            .take(MAX_ENTITY_LEN + 1)
            .find(|(_, c)| *c == ';')
            .and_then(|(i, _)| entity(&rest[1..=i]).map(|c| (c, i + 2)));
        match decoded {
            Some((c, used)) => {
                out.push(c);
                rest = &rest[used..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
}

/// The text of `html` with every tag removed, the common entities decoded and runs of
/// white space made one space. Works in one pass over the page, however it is nested.
pub fn plain_text(html: &str) -> String {
    let mut raw = String::with_capacity(html.len() / 2);
    for token in tokens(html) {
        match token {
            Token::Text(text) => push_decoded(&mut raw, text),
            Token::Open { .. } | Token::Close(_) => raw.push(' '),
        }
    }
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn depth(html: &str) -> usize {
        shape(html, usize::MAX, usize::MAX).max_depth
    }

    #[test]
    fn depth_table() {
        let cases = [
            ("<p>hi</p>", 1),
            ("<div><div><span>x</span></div><div></div></div>", 3),
            // void elements, comments and raw text do not nest
            ("<div><br><img src=x><input><hr></div>", 1),
            ("<div><!-- <b><i><u> --></div>", 1),
            ("<div><script>if (a<b) { '<div><div>' }</script></div>", 2),
            ("<div><style>a > b { }</style></div>", 2),
            ("<SCRIPT>x</SCRIPT><DIV><P>y</P></DIV>", 2),
            // a `>` in an attribute value does not end the tag
            ("<a title=\"<b><b>\"><i>x</i></a>", 2),
            // lists and paragraphs written without end tags are flat
            ("<ul><li>a<li>b<li>c<li>d</ul>", 2),
            ("<p>a<p>b<p>c", 1),
            ("<table><tr><td>a<td>b<tr><td>c</table>", 3),
            // `/>` is no end tag in HTML but is in svg
            ("<div/><div/><div/>", 3),
            ("<svg><path/><path/><path/></svg>", 1),
            // a stray end tag changes nothing; an end tag closes what it encloses
            ("</b><div>x</div></i>", 1),
            ("<div><b><i>x</div><p>y</p>", 3),
            ("<<<>>> < <3 <!doctype html> <?php ?>", 0),
            ("<div", 1),
        ];
        for (html, want) in cases {
            assert_eq!(depth(html), want, "{html}");
        }
    }

    #[test]
    fn elements_are_counted_and_the_scan_stops_at_a_limit() {
        assert_eq!(shape("<p><b>x</b><br></p>", 100, 100).elements, 3);
        let s = shape(&"<a>".repeat(1000), 10, usize::MAX);
        assert_eq!((s.max_depth, s.elements), (11, 11));
        let s = shape(&"<br>".repeat(1000), usize::MAX, 10);
        assert_eq!(s.elements, 1000, "void elements never trip the cap early");
        let s = shape(&"<p></p>".repeat(1000), usize::MAX, 10);
        assert_eq!(s.elements, 11);
    }

    #[test]
    fn plain_text_table() {
        let cases = [
            ("<p>Hello,  <b>world</b>!</p>", "Hello, world !"),
            ("a<br>b", "a b"),
            ("<script>evil()</script>x<style>p{}</style>", "x"),
            ("<!-- hidden -->shown", "shown"),
            (
                "1 &lt; 2 &amp;&amp; 3 &gt; 2 &quot;q&quot; it&#39;s&nbsp;ok",
                "1 < 2 && 3 > 2 \"q\" it's ok",
            ),
            ("&#x41;&#66; &unknown; &amp", "AB &unknown; &amp"),
            ("a &#0; b &#xD800; c", "a &#0; b &#xD800; c"),
            ("caf\u{e9} <b>na\u{ef}ve</b>", "caf\u{e9} na\u{ef}ve"),
            ("a < b", "a < b"),
        ];
        for (html, want) in cases {
            assert_eq!(plain_text(html), want, "{html}");
        }
    }

    #[test]
    fn a_huge_nested_page_is_scanned_and_flattened_in_one_pass() {
        let n = 200_000;
        let html = format!("{}deep{}", "<div>".repeat(n), "</div>".repeat(n));
        assert_eq!(depth(&html), n);
        assert_eq!(plain_text(&html), "deep");
    }
}
