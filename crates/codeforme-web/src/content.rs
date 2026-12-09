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

/// The charset a `<meta>` tag in the start of an HTML document names.
fn meta_charset(head: &[u8]) -> Option<&'static Encoding> {
    let text = String::from_utf8_lossy(&head[..head.len().min(SNIFF_BYTES)]).to_ascii_lowercase();
    let at = text.find("charset")? + "charset".len();
    let rest = text[at..].trim_start().strip_prefix('=')?.trim_start();
    let label: String = rest
        .trim_start_matches(['"', '\''])
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
        .collect();
    Encoding::for_label(label.as_bytes())
}

/// Decode a body to text. A byte order mark wins, then the header's charset, then (for
/// HTML) a `<meta>` tag, then UTF-8. Bytes the character set cannot represent become U+FFFD.
pub fn decode(body: &[u8], header_charset: Option<&str>, html: bool) -> String {
    let encoding = header_charset
        .and_then(|c| Encoding::for_label(c.as_bytes()))
        .or_else(|| if html { meta_charset(body) } else { None })
        .unwrap_or(encoding_rs::UTF_8);
    encoding.decode(body).0.into_owned()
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
        assert!(decode(http_equiv, None, true).ends_with("\u{201c}q\u{201d}"));
        assert!(decode(meta_page, None, true).contains("caf\u{e9}"));
    }
}
