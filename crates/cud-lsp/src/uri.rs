//! `file://` URIs and paths.

use lsp_types::Uri;
use std::path::{Path, PathBuf};
use std::str::FromStr;

const FILE_SCHEME: &str = "file://";

/// Bytes that stay as they are in the path of a URI.
fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/')
}

/// The `file://` URI of an absolute path.
pub fn path_to_uri(path: &Path) -> Uri {
    use std::os::unix::ffi::OsStrExt;
    let mut s = String::from(FILE_SCHEME);
    for &b in path.as_os_str().as_bytes() {
        if unreserved(b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    Uri::from_str(&s).expect("a percent-encoded path is a valid URI")
}

/// The path of a `file://` URI; `None` for any other scheme.
pub fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let rest = uri.as_str().strip_prefix(FILE_SCHEME)?;
    // an authority (`localhost`) before the path is allowed and ignored
    let rest = &rest[rest.find('/')?..];
    let raw = rest.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match raw[i] {
            b'%' if i + 2 < raw.len() && hex(raw[i + 1]).is_some() && hex(raw[i + 2]).is_some() => {
                out.push((hex(raw[i + 1])? * 16 + hex(raw[i + 2])?) as u8);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_round_trip_through_uris() {
        for p in [
            "/a/b.rs",
            "/with space/\u{e9}t\u{e9}.rs",
            "/100%/a#b?c.rs",
            "/plus+and&amp.rs",
        ] {
            let uri = path_to_uri(Path::new(p));
            assert!(uri.as_str().starts_with("file:///"), "{}", uri.as_str());
            assert!(!uri.as_str().contains(' '));
            assert_eq!(uri_to_path(&uri), Some(PathBuf::from(p)), "{p}");
        }
        assert_eq!(path_to_uri(Path::new("/a b/c")).as_str(), "file:///a%20b/c");
    }

    #[test]
    fn other_schemes_and_authorities() {
        assert_eq!(
            uri_to_path(&Uri::from_str("untitled:Untitled-1").unwrap()),
            None
        );
        assert_eq!(
            uri_to_path(&Uri::from_str("file://localhost/x/y").unwrap()),
            Some(PathBuf::from("/x/y"))
        );
    }
}
