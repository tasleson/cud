//! Measuring and flattening a parsed page without recursion. The tree is the one html5ever
//! builds, the same shape `dom_smoothie` and `htmd` get, so its depth is the depth they
//! would recurse to. `dom_query` keeps nodes in an arena, so neither building nor dropping
//! it recurses, and the walks here use an explicit stack.
//!
//! html5ever itself is quadratic in the depth (every start tag looks down the stack of open
//! elements for a `<p>` to close), so a hostile page is not parsed to the end: the parser is
//! fed in small pieces, the tree is measured between them, and once it is too deep the rest
//! of the page is read as a fresh document, so only its text is kept and each piece stays
//! shallow.

use dom_query::{Document, NodeRef};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::tree_builder::TreeBuilderOpts;
use html5ever::{ParseOpts, parse_document};

/// Elements whose content is not text a reader sees.
const HIDDEN_TAGS: &[&str] = &["script", "style", "template", "noscript"];
/// Elements that start and end a line of text.
const BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "body",
    "br",
    "caption",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hr",
    "html",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "tr",
    "title",
    "ul",
];

/// How big a parsed page is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shape {
    /// The most elements on one path from the root, `html` counting as one.
    pub max_depth: usize,
    pub elements: usize,
}

/// The smallest and largest piece of the page the parser is given between measurements. A
/// piece of tags makes a tree about as deep as it is long, and the parse of that is
/// quadratic, so the largest piece bounds the work; the pieces grow with the page so that
/// measuring a big, ordinary page (a pass over the whole tree) stays cheap.
const MIN_PIECE: usize = 2 * 1024;
const MAX_PIECE: usize = 32 * 1024;

/// What became of a page.
pub enum Page {
    /// The whole page, parsed, within the limits.
    Tree(Document),
    /// The page was too deep or too big for the converters: its text, one block per line.
    Text(String),
}

/// Parse `html` the way `dom_query` does, unless the tree gets deeper than `max_depth` or
/// has more than `max_elements` elements, in which case the page's text is returned.
pub fn parse(html: &str, max_depth: usize, max_elements: usize) -> Page {
    let within = |s: Shape| s.max_depth <= max_depth && s.elements <= max_elements;
    let mut texts = Vec::new();
    let mut rest = html;
    loop {
        let (doc, used) = parse_until_over(rest, &within);
        if used == html.len() && within(shape(&doc)) {
            return Page::Tree(doc);
        }
        let text = plain_text(&doc);
        if !text.is_empty() {
            texts.push(text);
        }
        rest = &rest[used..];
        if rest.is_empty() {
            return Page::Text(texts.join("\n"));
        }
    }
}

/// How much of `text` is the next piece: about `want` bytes, ending at a character
/// boundary and, when one is near, just after a `>` so that a tag is not cut in two.
fn piece_len(text: &str, want: usize) -> usize {
    const LOOK_BACK: usize = 256;
    let mut end = want.min(text.len());
    while !text.is_char_boundary(end) {
        end += 1;
    }
    let from = end.saturating_sub(LOOK_BACK);
    // `from` need not be a character boundary, and `>` is ASCII, so search the bytes
    text.as_bytes()[from..end]
        .iter()
        .rposition(|&b| b == b'>')
        .map_or(end, |i| from + i + 1)
}

/// Feed `html` to the parser piece by piece, measuring after each, and stop at the first
/// piece after which the tree is not `within` the limits. Returns the tree and how many
/// bytes of `html` it was made from: all of it when the page is within the limits (and the
/// parse is finished), or what was read up to the piece that went over.
fn parse_until_over(html: &str, within: &impl Fn(Shape) -> bool) -> (Document, usize) {
    // Scripting off, as `dom_query` parses. `htmd` re-parses with scripting on, which reads
    // `<noscript>` as markup, so its tree can be a few levels deeper (1 to 3 in fuzzing).
    // That is bounded, and well inside what the depth cap and the large stack allow for.
    let opts = ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut parser = parse_document(Document::default(), opts);
    let mut used = 0;
    while used < html.len() {
        let want = (used / 8).clamp(MIN_PIECE, MAX_PIECE);
        let end = used + piece_len(&html[used..], want);
        parser.process(StrTendril::from_slice(&html[used..end]));
        used = end;
        if !within(shape(&parser.tokenizer.sink.sink)) {
            return (std::mem::take(&mut parser.tokenizer.sink.sink), used);
        }
    }
    (parser.finish(), used)
}

pub fn shape(doc: &Document) -> Shape {
    let mut shape = Shape {
        max_depth: 0,
        elements: 0,
    };
    let mut stack = vec![(doc.root(), 0usize)];
    while let Some((node, depth)) = stack.pop() {
        let depth = if node.is_element() {
            shape.elements += 1;
            depth + 1
        } else {
            depth
        };
        shape.max_depth = shape.max_depth.max(depth);
        stack.extend(node.children_it(false).map(|c| (c, depth)));
        // a template's contents hang off a parentless fragment, not off its children
        let contents = node.element_ref().and_then(|el| el.template_contents);
        if let Some(fragment) = contents.and_then(|id| node.tree.get(&id)) {
            stack.push((fragment, depth + 1));
        }
    }
    shape
}

enum Step<'a> {
    Visit(NodeRef<'a>),
    EndBlock,
}

/// The visible text of the page in document order, one line per block, blank lines dropped.
pub fn plain_text(doc: &Document) -> String {
    let mut raw = String::new();
    let mut stack = vec![Step::Visit(doc.root())];
    while let Some(step) = stack.pop() {
        let node = match step {
            Step::EndBlock => {
                raw.push('\n');
                continue;
            }
            Step::Visit(node) => node,
        };
        if node.is_text() {
            raw.push_str(&node.text());
            continue;
        }
        let mut block = false;
        if node.is_element() {
            let name = node.node_name().unwrap_or_default().to_ascii_lowercase();
            if HIDDEN_TAGS.contains(&name.as_str()) {
                continue;
            }
            block = BLOCK_TAGS.contains(&name.as_str());
        }
        if block {
            raw.push('\n');
            stack.push(Step::EndBlock);
        }
        // pushed reversed so the first child is visited first
        stack.extend(node.children().into_iter().rev().map(Step::Visit));
    }
    raw.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape_of(html: &str) -> Shape {
        shape(&Document::from(html))
    }

    #[test]
    fn template_contents_are_measured() {
        // (html, depth, elements); html, head and body are added by the parser, and the
        // contents sit one level below the template
        let cases = [
            ("<template><div></div></template>", 5, 5),
            (
                "<template><template><div></div></template></template>",
                7,
                6,
            ),
            ("<template><p><b>x</b></p></template>", 6, 6),
            // not an html template: an ordinary element
            ("<svg><template><g></g></template></svg>", 5, 6),
        ];
        for (html, depth, elements) in cases {
            let got = shape_of(html);
            assert_eq!((got.max_depth, got.elements), (depth, elements), "{html}");
        }
    }

    #[test]
    fn depth_and_count_come_from_the_parsed_tree() {
        // html, head and body are added by the parser
        let cases = [
            ("<p>hi</p>", 3, 4),
            ("<div><div><span>x</span></div><div></div></div>", 5, 7),
            ("<ul><li>a<li>b<li>c</ul>", 4, 7),
            ("<!-->", 2, 3),
        ];
        for (html, depth, elements) in cases {
            let got = shape_of(html);
            assert_eq!((got.max_depth, got.elements), (depth, elements), "{html}");
        }
    }

    #[test]
    fn plain_text_table() {
        let cases = [
            ("<p>Hello,  <b>world</b>!</p>", "Hello, world!"),
            ("a<br>b", "a\nb"),
            ("<script>evil()</script>x<style>p{}</style>", "x"),
            (
                "<div><noscript>n</noscript><template>t</template></div>y",
                "y",
            ),
            ("<!-- hidden -->shown", "shown"),
            ("<p>one</p><p>two</p>", "one\ntwo"),
            ("<ul><li>a<li>b</ul>", "a\nb"),
            ("1 &lt; 2 &amp;&amp; it&#39;s&nbsp;ok", "1 < 2 && it's ok"),
            ("<title>T</title><div>body</div>", "T\nbody"),
        ];
        for (html, want) in cases {
            assert_eq!(plain_text(&Document::from(html)), want, "{html}");
        }
    }
}
