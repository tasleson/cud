//! HTML to Markdown: the main article by Readability, or the whole page.

use crate::tree;
use dom_smoothie::{Config, Readability};
use htmd::HtmlToMarkdown;
use serde::{Deserialize, Serialize};
use url::Url;

/// Pages with more elements than this are converted whole rather than scored by
/// Readability, whose cost grows with the element count.
const MAX_ELEMENTS_TO_PARSE: usize = 50_000;
/// Pages whose parsed tree is deeper than this are flattened to text rather than converted.
/// `htmd` recurses once per element and Readability is super-linear in the depth, so a
/// hostile page a few KB long can overflow the stack or take minutes. Real pages are a few
/// dozen levels deep.
pub const MAX_NESTING_DEPTH: usize = 256;
/// Pages whose parsed tree has more elements than this are flattened to text.
pub const MAX_ELEMENTS: usize = 400_000;
/// The extraction thread's stack. The depth cap keeps the libraries far below it; the
/// size is a second line of defence (the memory is only reserved, not used).
const EXTRACT_STACK_BYTES: usize = 64 * 1024 * 1024;
/// An article shorter than this many characters is probably a navigation block Readability
/// settled for; the whole page is more useful then.
const MIN_ARTICLE_CHARS: usize = 120;
/// Elements that hold no text a reader would see.
const SKIPPED_TAGS: &[&str] = &["script", "style", "noscript", "template", "svg", "head"];

/// How the Markdown was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Method {
    /// The main content found by Readability.
    Article,
    /// Every element of the page.
    FullPage,
    /// The page's text with the tags stripped, because the page is too deeply nested (or
    /// has too many elements) to convert safely.
    PlainText,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub title: Option<String>,
    pub markdown: String,
    pub method: Method,
}

fn to_markdown(html: &str) -> Result<String, String> {
    HtmlToMarkdown::builder()
        .skip_tags(SKIPPED_TAGS.to_vec())
        .build()
        .convert(html)
        .map(|md| md.trim().to_string())
        .map_err(|e| format!("cannot convert the page to Markdown: {e}"))
}

fn non_empty(s: &str) -> Option<String> {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    (!s.is_empty()).then_some(s)
}

/// Convert `html`, fetched from `url`. With `full_page` the Readability step is skipped.
/// Otherwise the whole page is the fallback when Readability finds no article.
pub fn html_to_markdown(html: &str, url: &Url, full_page: bool) -> Result<Extracted, String> {
    // Parse once, with the tree builder the libraries use, and measure the real tree: a
    // scan of the markup cannot predict what html5ever makes of malformed input.
    let doc = match tree::parse(html, MAX_NESTING_DEPTH, MAX_ELEMENTS) {
        tree::Page::Tree(doc) => doc,
        tree::Page::Text(markdown) => {
            return Ok(Extracted {
                title: None,
                markdown,
                method: Method::PlainText,
            });
        }
    };
    let config = Config {
        max_elements_to_parse: MAX_ELEMENTS_TO_PARSE,
        ..Config::default()
    };
    let readability = Readability::with_document(doc, Some(url.as_str()), Some(config));
    let mut title = None;
    let mut article = None;
    if let Ok(mut r) = readability {
        title = non_empty(&r.get_article_title());
        if !full_page {
            article = r.parse().ok();
        }
    }
    if let Some(a) = article {
        title = non_empty(&a.title).or(title);
        if a.text_content.trim().chars().count() >= MIN_ARTICLE_CHARS
            && let Ok(markdown) = to_markdown(&a.content)
            && !markdown.is_empty()
        {
            return Ok(Extracted {
                title,
                markdown,
                method: Method::Article,
            });
        }
    }
    Ok(Extracted {
        title,
        markdown: to_markdown(html)?,
        method: Method::FullPage,
    })
}

/// [`html_to_markdown`] on a thread of its own with a large stack. A `spawn_blocking` thread
/// has the default 2 MiB, and a task on it cannot be stopped, so a page that got past the
/// size check would still take the process down by overflowing it.
pub async fn convert(html: String, url: Url, full_page: bool) -> Result<Extracted, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("web-extract".into())
        .stack_size(EXTRACT_STACK_BYTES)
        .spawn(move || {
            let _ = tx.send(html_to_markdown(&html, &url, full_page));
        })
        .map_err(|e| format!("cannot start the page conversion: {e}"))?;
    rx.await
        .map_err(|_| "the page conversion failed unexpectedly".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARTICLE: &str = include_str!("../tests/fixtures/article.html");
    const NO_ARTICLE: &str = include_str!("../tests/fixtures/no_article.html");

    fn url() -> Url {
        Url::parse("https://example.com/post").unwrap()
    }

    #[test]
    fn an_article_keeps_its_text_and_loses_the_page_furniture() {
        let got = html_to_markdown(ARTICLE, &url(), false).unwrap();
        assert_eq!(got.method, Method::Article);
        assert_eq!(got.title.as_deref(), Some("Why Rust Pays Off"));
        let md = &got.markdown;
        assert!(
            md.contains("Memory safety without a garbage collector"),
            "{md}"
        );
        assert!(md.contains("[the book](https://example.com/book)"), "{md}");
        assert!(md.contains("```") || md.contains("    let "), "{md}");
        for furniture in ["Subscribe to our newsletter", "Home | About", "tracking()"] {
            assert!(!md.contains(furniture), "{furniture} in {md}");
        }
    }

    #[test]
    fn full_page_mode_keeps_everything_visible() {
        let got = html_to_markdown(ARTICLE, &url(), true).unwrap();
        assert_eq!(got.method, Method::FullPage);
        assert_eq!(got.title.as_deref(), Some("Why Rust Pays Off"));
        assert!(got.markdown.contains("Subscribe to our newsletter"));
        assert!(
            got.markdown
                .contains("Memory safety without a garbage collector")
        );
        assert!(!got.markdown.contains("tracking()"), "scripts are dropped");
    }

    #[test]
    fn a_page_without_an_article_falls_back_to_the_whole_page() {
        let got = html_to_markdown(NO_ARTICLE, &url(), false).unwrap();
        assert_eq!(got.method, Method::FullPage);
        assert_eq!(got.title.as_deref(), Some("Status"));
        assert!(
            got.markdown.contains("All systems operational"),
            "{}",
            got.markdown
        );
        assert!(
            got.markdown.contains("[Docs](https://example.com/docs)")
                || got.markdown.contains("Docs")
        );
    }

    fn nested(depth: usize, text: &str) -> String {
        format!(
            "<html><head><title>Deep</title></head><body>{}{text}{}</body></html>",
            "<div>".repeat(depth),
            "</div>".repeat(depth)
        )
    }

    /// The longest a page that is cut off must take, in a debug build; generous, since the
    /// failure it guards against is minutes (or a crash), not seconds.
    const QUICK: std::time::Duration = std::time::Duration::from_secs(10);
    /// `html` and `body` are two levels already.
    const PAGE_LEVELS: usize = 2;

    async fn timed(html: String, full_page: bool) -> Extracted {
        let started = std::time::Instant::now();
        let got = convert(html, url(), full_page).await.unwrap();
        assert!(started.elapsed() < QUICK, "took {:?}", started.elapsed());
        got
    }

    #[tokio::test]
    async fn a_page_just_under_the_depth_cap_is_still_converted() {
        let text = "A sentence that the reader wants to keep. ".repeat(10);
        let html = nested(MAX_NESTING_DEPTH - PAGE_LEVELS, &text);
        for full_page in [false, true] {
            let got = timed(html.clone(), full_page).await;
            assert_ne!(got.method, Method::PlainText, "full_page={full_page}");
            assert!(got.markdown.contains("keep."), "{}", got.markdown);
        }
    }

    #[tokio::test]
    async fn pages_over_the_depth_cap_become_plain_text() {
        let html = nested(MAX_NESTING_DEPTH - PAGE_LEVELS + 1, "visible text");
        let got = timed(html, false).await;
        assert_eq!(got.method, Method::PlainText);
        assert_eq!(got.markdown, "Deep\nvisible text");
    }

    #[tokio::test]
    async fn a_hundred_thousand_levels_neither_crash_nor_crawl() {
        let html = nested(100_000, "still readable &amp; shown");
        assert!(html.len() > 500_000);
        for full_page in [false, true] {
            let got = timed(html.clone(), full_page).await;
            assert_eq!(got.method, Method::PlainText);
            assert_eq!(got.markdown, "Deep\nstill readable & shown");
        }
        // the plain path alone is safe on a small stack too
        let got = html_to_markdown(&html, &url(), false).unwrap();
        assert_eq!(got.method, Method::PlainText);
    }

    /// Markup that a tag scanner reads as flat but html5ever nests `n` deep.
    fn hostile_pages(n: usize) -> Vec<(&'static str, String)> {
        let rep = |unit: &str| unit.repeat(n);
        vec![
            ("comment <!-->", format!("<!-->{}", rep("<div>"))),
            ("comment <!--->", format!("<!--->{}", rep("<div>"))),
            ("comment --!>", format!("<!-- a --!>{}", rep("<div>"))),
            ("quote in tag name", format!("<div '>{}", rep("<div>"))),
            ("quote in value", format!("<div a=b'>{}", rep("<div>"))),
            ("quote in end tag", format!("</div '>{}", rep("<div>"))),
            ("quote in bogus comment", format!("<!' >{}", rep("<div>"))),
            ("svg style", format!("<svg><style>{}", rep("<g>"))),
            ("svg script", format!("<svg><script>{}", rep("<g>"))),
            ("svg div", format!("<svg><div>{}", rep("<div/>"))),
            (
                "svg foreignObject",
                format!("<svg><foreignObject>{}", rep("<div/>")),
            ),
            ("svg desc", format!("<svg><desc>{}", rep("<span/>"))),
            ("math mi", format!("<math><mi>{}", rep("<span/>"))),
            ("object in div", rep("<div><object></div>")),
            ("marquee in div", rep("<div><marquee></div>")),
            ("td in div", rep("<div><table><td></div>")),
            ("object in li", format!("<ul>{}", rep("<li><object></li>"))),
            ("adoption b", rep("<b><div></b>")),
            ("adoption font", rep("<font><div></font>")),
            ("adoption a", rep("<a><div></a>")),
            ("implied tbody", rep("<table><td>")),
            ("well-formed", rep("<div>")),
        ]
    }

    fn check_hostile(n: usize, full_page: bool, only: &[&str]) {
        let pages = hostile_pages(n);
        for (name, body) in pages
            .into_iter()
            .filter(|(name, _)| only.is_empty() || only.contains(name))
        {
            let html = format!("<html><body>{body}visible text</body></html>");
            let started = std::time::Instant::now();
            // on the test thread's small stack: the plain-text path must not recurse
            let got = html_to_markdown(&html, &url(), full_page).unwrap();
            assert_eq!(got.method, Method::PlainText, "{name}");
            assert!(got.markdown.contains("visible text"), "{name}");
            assert!(
                started.elapsed() < QUICK,
                "{name} took {:?}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn markup_that_tricks_a_tag_scanner_is_still_cut_off() {
        check_hostile(2_000, false, &[]);
        check_hostile(2_000, true, &[]);
    }

    #[test]
    fn hostile_markup_a_hundred_thousand_deep_is_plain_text() {
        // the quadratic parse and the recursive converters are what this guards against
        let some = ["comment <!-->", "svg div", "adoption font", "well-formed"];
        check_hostile(100_000, false, &some);
        check_hostile(100_000, true, &["comment <!-->"]);
    }

    #[tokio::test]
    async fn a_page_with_too_many_elements_becomes_plain_text() {
        let html = format!("<body>{}tail</body>", "<i>x</i>".repeat(MAX_ELEMENTS));
        let got = timed(html, false).await;
        assert_eq!(got.method, Method::PlainText);
        assert!(got.markdown.ends_with("xtail"), "{}", &got.markdown[..20]);
    }

    #[test]
    fn multibyte_pages_over_the_piece_size_do_not_panic() {
        const SIZE: usize = 2 * 1024 * 1024;
        let cases = [
            ("cjk", format!("<p>{}</p>", "日本語のテキスト".repeat(3000))),
            ("e acute", format!("<p>{}</p>", "é".repeat(SIZE / 2))),
            (
                "euro in comment",
                format!("<!--{}-->x", "€".repeat(SIZE / 3)),
            ),
            ("emoji", format!("<p>{}</p>", "😀".repeat(SIZE / 4))),
            ("mixed", format!("<p>{}</p>", "é>€>😀>".repeat(300_000))),
        ];
        for (name, html) in cases {
            assert!(html.len() > 2048, "{name}");
            html_to_markdown(&html, &url(), true).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[test]
    fn templates_full_of_elements_become_plain_text() {
        let n = 100_000;
        let pages = [
            (
                "flat",
                format!("<template>{}</template>", "<div>".repeat(n)),
            ),
            (
                "nested",
                format!("{}{}", "<template>".repeat(n), "<div>".repeat(10)),
            ),
            (
                "in svg",
                format!("<svg><template>{}</template></svg>", "<div>".repeat(n)),
            ),
        ];
        for (name, body) in pages {
            let html = format!("<html><body>{body}visible text</body></html>");
            let started = std::time::Instant::now();
            let got = html_to_markdown(&html, &url(), false).unwrap();
            assert_eq!(got.method, Method::PlainText, "{name}");
            assert!(
                started.elapsed() < QUICK,
                "{name} took {:?}",
                started.elapsed()
            );
            eprintln!("{name}: {:?}", started.elapsed());
        }
    }
}
