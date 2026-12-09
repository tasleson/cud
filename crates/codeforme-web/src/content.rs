//! Telling text from binary and decoding it: content types, character sets.

use encoding_rs::Encoding;
use mime::Mime;

/// How many leading bytes are looked at for a `<meta charset>` or a binary giveaway.
const SNIFF_BYTES: usize = 4096;

/// What a response is, from its `Content-Type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Html,
    /// Plain text, JSON, XML, Markdown: returned as it is.
    Text,
    /// Images, archives, PDFs and the like.
    Binary,
    /// No type, or a generic one (`application/octet-stream`): decided from the bytes.
    Unknown,
}

/// The kind of a `Content-Type` header value, and its `charset` parameter.
pub fn classify(content_type: Option<&str>) -> (Kind, Option<String>) {
    let Some(mime) = content_type.and_then(|c| c.parse::<Mime>().ok()) else {
        return (Kind::Unknown, None);
    };
    let charset = mime
        .get_param(mime::CHARSET)
        .map(|c| c.as_str().to_string());
    let subtype = mime.subtype().as_str();
    let kind = match (
        mime.type_().as_str(),
        subtype,
        mime.suffix().map(|s| s.as_str()),
    ) {
        (_, "html" | "xhtml", _) => Kind::Html,
        ("text", ..) => Kind::Text,
        (_, _, Some("json" | "xml")) => Kind::Text,
        (
            "application",
            "json" | "xml" | "x-ndjson" | "yaml" | "x-yaml" | "toml" | "javascript",
            _,
        ) => Kind::Text,
        ("application", "octet-stream", _) => Kind::Unknown,
        _ => Kind::Binary,
    };
    (kind, charset)
}

/// Whether the start of a body of unknown type looks like HTML.
pub fn looks_like_html(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(&head[..head.len().min(SNIFF_BYTES)]);
    let start = text.trim_start().to_ascii_lowercase();
    start.starts_with("<!doctype html") || start.starts_with("<html")
}

/// Whether the start of a body is binary: a NUL byte or a known file signature.
pub fn looks_binary(head: &[u8]) -> bool {
    const SIGNATURES: &[&[u8]] = &[
        b"%PDF-",
        b"\x89PNG",
        b"GIF8",
        b"\xff\xd8\xff",
        b"PK\x03\x04",
        b"\x1f\x8b",
    ];
    let head = &head[..head.len().min(SNIFF_BYTES)];
    head.contains(&0) || SIGNATURES.iter().any(|s| head.starts_with(s))
}

/// The charset a `<meta>` tag in the start of an HTML document names. Only inside a
/// `<meta` tag counts, not any "charset" in the text. As the HTML standard has it, a UTF-16
/// label there means UTF-8 (the page was read as ASCII-compatible text to find the tag).
fn meta_charset(head: &[u8]) -> Option<&'static Encoding> {
    let text = String::from_utf8_lossy(&head[..head.len().min(SNIFF_BYTES)]).to_ascii_lowercase();
    let mut pos = 0;
    while let Some(off) = text[pos..].find('<') {
        let at = pos + off;
        let rest = &text[at..];
        if rest.starts_with("<!--") {
            // a comment hides any tags in it; one that is never closed hides the rest
            // `<!-->` and `<!--->` are empty comments, so look for the end from the
            // second dash of the opener
            pos = at + 2 + rest[2..].find("-->")? + 3;
        } else if is_meta_start(rest) {
            let end = tag_end(rest);
            if let Some(found) = charset_in(&rest[..end]) {
                return Some(found);
            }
            pos = at + end;
        } else {
            pos = at + 1;
        }
    }
    None
}

/// Whether `text` starts a `<meta` tag, not another element whose name begins with it.
fn is_meta_start(text: &str) -> bool {
    text.strip_prefix("<meta")
        .and_then(|after| after.bytes().next())
        .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'))
}

/// Where the tag at the start of `tag` ends: after the first `>` outside quotes, or the end
/// of the text.
fn tag_end(tag: &str) -> usize {
    let mut quote = None;
    for (i, b) in tag.bytes().enumerate() {
        match (quote, b) {
            (None, b'>') => return i + 1,
            (None, b'"' | b'\'') => quote = Some(b),
            (Some(q), b) if b == q => quote = None,
            _ => {}
        }
    }
    tag.len()
}

/// The encoding a lower-cased `<meta ...>` tag names with `charset=`.
fn charset_in(tag: &str) -> Option<&'static Encoding> {
    let rest = &tag[tag.find("charset")? + "charset".len()..];
    let rest = rest.trim_start().strip_prefix('=')?.trim_start();
    let label: String = rest
        .trim_start_matches(['"', '\''])
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
        .collect();
    Encoding::for_label(label.as_bytes()).map(html_encoding)
}

/// The encoding to read HTML in when its header or meta tag names `encoding`: UTF-16
/// cannot be right for a page whose tag was found as ASCII text, and a header without a
/// byte order mark rarely is, so both mean UTF-8. (A byte order mark still wins in
/// [`decode`].)
fn html_encoding(encoding: &'static Encoding) -> &'static Encoding {
    if encoding == encoding_rs::UTF_16LE || encoding == encoding_rs::UTF_16BE {
        encoding_rs::UTF_8
    } else {
        encoding
    }
}

/// Decode a body to text. A byte order mark wins, then the header's charset, then (for
/// HTML) a `<meta>` tag, then UTF-8. Bytes the character set cannot represent become U+FFFD.
/// For HTML a UTF-16 charset from the header or a tag is read as UTF-8.
pub fn decode(body: &[u8], header_charset: Option<&str>, html: bool) -> String {
    let from_header = header_charset.and_then(|c| Encoding::for_label(c.as_bytes()));
    let encoding = if html {
        from_header
            .map(html_encoding)
            .or_else(|| meta_charset(body))
    } else {
        from_header
    };
    encoding
        .unwrap_or(encoding_rs::UTF_8)
        .decode(body)
        .0
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_type_table() {
        let cases = [
            (Some("text/html; charset=utf-8"), Kind::Html, Some("utf-8")),
            (Some("application/xhtml+xml"), Kind::Html, None),
            (Some("TEXT/PLAIN"), Kind::Text, None),
            (Some("text/markdown"), Kind::Text, None),
            (Some("application/json"), Kind::Text, None),
            (
                Some("application/ld+json; charset=\"utf-16\""),
                Kind::Text,
                Some("utf-16"),
            ),
            (Some("application/atom+xml"), Kind::Text, None),
            (Some("application/octet-stream"), Kind::Unknown, None),
            (Some("image/png"), Kind::Binary, None),
            (Some("application/pdf"), Kind::Binary, None),
            (Some("application/zip"), Kind::Binary, None),
            (Some("video/mp4"), Kind::Binary, None),
            (Some("nonsense"), Kind::Unknown, None),
            (None, Kind::Unknown, None),
        ];
        for (header, kind, charset) in cases {
            let (k, c) = classify(header);
            assert_eq!((k, c.as_deref()), (kind, charset), "{header:?}");
        }
    }

    #[test]
    fn sniffing() {
        assert!(looks_like_html(b"  \n<!DOCTYPE html><html>"));
        assert!(looks_like_html(b"<HTML lang=en>"));
        assert!(!looks_like_html(b"{\"a\":1}"));
        assert!(looks_binary(b"%PDF-1.7 ..."));
        assert!(looks_binary(b"ab\0cd"));
        assert!(!looks_binary("plain text, caf\u{e9}".as_bytes()));
    }

    #[test]
    fn charset_table() {
        let latin1_header = b"caf\xe9";
        let meta_page =
            b"<html><head><meta charset=\"iso-8859-1\"></head><body>caf\xe9</body></html>";
        let http_equiv = b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=windows-1252\">\x93q\x94";
        let utf8_bom = b"\xef\xbb\xbfh\xc3\xa9";
        let cases: &[(&[u8], Option<&str>, bool, &str)] = &[
            (b"h\xc3\xa9llo", None, false, "h\u{e9}llo"),
            (latin1_header, Some("iso-8859-1"), false, "caf\u{e9}"),
            (latin1_header, Some("no-such-charset"), false, "caf\u{fffd}"),
            // the header beats a meta tag
            (
                meta_page,
                Some("utf-8"),
                true,
                "<html><head><meta charset=\"iso-8859-1\"></head><body>caf\u{fffd}</body></html>",
            ),
            (
                b"<meta charset=utf-8>h\xc3\xa9",
                None,
                true,
                "<meta charset=utf-8>h\u{e9}",
            ),
            (utf8_bom, None, false, "h\u{e9}"),
            // a meta tag only counts in HTML
            (
                b"<meta charset=iso-8859-1>\xe9",
                None,
                false,
                "<meta charset=iso-8859-1>\u{fffd}",
            ),
        ];
        for (body, charset, html, want) in cases {
            assert_eq!(decode(body, *charset, *html), *want, "{body:?}");
        }
        // only a charset inside a <meta> tag counts, and only near the start
        let late = [
            &b" ".repeat(SNIFF_BYTES)[..],
            b"<meta charset=iso-8859-1>\xe9",
        ]
        .concat();
        let in_text = b"<p>the charset=iso-8859-1 option</p> caf\xc3\xa9";
        assert_eq!(
            decode(in_text, None, true),
            "<p>the charset=iso-8859-1 option</p> caf\u{e9}"
        );
        assert!(decode(&late, None, true).ends_with("\u{fffd}"));
        // a later tag is found when an earlier one names nothing
        let second =
            b"<meta name=x><meta http-equiv=a content=\"text/html; charset=iso-8859-1\">\xe9";
        assert!(decode(second, None, true).ends_with('\u{e9}'));
        // UTF-16 from a tag or the header, without a byte order mark, is UTF-8 for HTML
        for label in ["utf-16", "UTF-16LE", "utf-16be"] {
            let meta = format!("<meta charset=\"{label}\">h\u{e9}");
            assert_eq!(decode(meta.as_bytes(), None, true), meta, "{label}");
            assert_eq!(
                decode("h\u{e9}".as_bytes(), Some(label), true),
                "h\u{e9}",
                "{label}"
            );
        }
        // but plain text with that header is decoded as it says, and a BOM always wins
        assert_eq!(decode(b"h\0i\0", Some("utf-16le"), false), "hi");
        assert_eq!(decode(b"\xff\xfeh\0i\0", Some("utf-16"), true), "hi");
        assert!(decode(http_equiv, None, true).ends_with("\u{201c}q\u{201d}"));
        assert!(decode(meta_page, None, true).contains("caf\u{e9}"));
    }

    #[test]
    fn the_meta_prescan_reads_tags_as_a_browser_does() {
        let latin1 = Some(encoding_rs::WINDOWS_1252);
        let cases: &[(&[u8], bool)] = &[
            (b"<meta charset=iso-8859-1>", true),
            (b"<meta\tcharset=iso-8859-1>", true),
            (b"<meta/charset=iso-8859-1>", true),
            // another element that starts with `meta`
            (b"<metadata charset=iso-8859-1>", false),
            (b"<metadata><meta charset=iso-8859-1>", true),
            // a commented-out tag does not count; a tag after the comment does
            (b"<!-- <meta charset=iso-8859-1> -->", false),
            (b"<!-- x --><meta charset=iso-8859-1>", true),
            (b"<!--><meta charset=iso-8859-1>", true),
            (b"<!---><meta charset=iso-8859-1>", true),
            (b"<!----><meta charset=iso-8859-1>", true),
            (b"<!-- --><meta charset=iso-8859-1>", true),
            (b"<!--x--><meta charset=iso-8859-1>", true),
            (b"<!-- never closed <meta charset=iso-8859-1>", false),
            // a `>` inside quotes does not end the tag
            (b"<meta name=\"a>b\" charset=iso-8859-1>", true),
            (b"<meta content='>' charset=iso-8859-1>", true),
            // and what follows a quoted `>` is not text outside the tag
            (b"<meta name=\"a>\"><p charset=iso-8859-1>", false),
        ];
        for (html, want) in cases {
            let got = meta_charset(html);
            let want = want.then_some(latin1).flatten();
            assert_eq!(got, want, "{}", String::from_utf8_lossy(html));
        }
    }
}
