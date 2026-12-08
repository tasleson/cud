//! Text files as the edit tools see them: UTF-8 with an optional BOM and a uniform
//! line ending, normalized to `\n` for editing and restored on write.

use codeforme_core::ToolError;
use std::path::Path;

const BOM: &str = "\u{feff}";
/// Edit tools refuse files larger than this; they are not source code.
pub const MAX_EDIT_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextFile {
    pub bom: bool,
    /// Every line ends in CRLF. A file with mixed endings is treated as LF and edited
    /// byte-for-byte, so its endings are never rewritten.
    pub crlf: bool,
    /// Content with CRLF normalized to LF (when `crlf`) and no BOM.
    pub body: String,
}

impl TextFile {
    pub fn decode(bytes: Vec<u8>, shown: &str) -> Result<TextFile, ToolError> {
        let text = String::from_utf8(bytes).map_err(|_| {
            ToolError::Failed(format!(
                "{shown} is not valid UTF-8; the edit tools only handle text files"
            ))
        })?;
        let (bom, text) = match text.strip_prefix(BOM) {
            Some(rest) => (true, rest.to_string()),
            None => (false, text),
        };
        let crlf_count = text.matches("\r\n").count();
        let crlf = crlf_count > 0 && crlf_count == text.matches('\n').count();
        let body = if crlf {
            text.replace("\r\n", "\n")
        } else {
            text
        };
        Ok(TextFile { bom, crlf, body })
    }

    pub fn from_new(body: String) -> TextFile {
        TextFile {
            bom: false,
            crlf: false,
            body,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = String::with_capacity(self.body.len() + 3);
        if self.bom {
            out.push_str(BOM);
        }
        if self.crlf {
            out.push_str(&self.body.replace('\n', "\r\n"));
        } else {
            out.push_str(&self.body);
        }
        out.into_bytes()
    }

    /// Make model-supplied text match this file's line endings (the model writes `\n`).
    pub fn normalize_input(&self, s: &str) -> String {
        if self.crlf {
            s.replace("\r\n", "\n")
        } else {
            s.to_string()
        }
    }
}

/// Read and decode an existing file.
pub fn read_text(path: &Path, shown: &str) -> Result<TextFile, ToolError> {
    let meta = std::fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            ToolError::Failed(format!("{shown} does not exist; use write to create it"))
        }
        _ => ToolError::Failed(format!("cannot read {shown}: {e}")),
    })?;
    if meta.is_dir() {
        return Err(ToolError::Failed(format!("{shown} is a directory")));
    }
    if !meta.is_file() {
        return Err(ToolError::Failed(format!("{shown} is not a regular file")));
    }
    if meta.len() > MAX_EDIT_BYTES {
        return Err(ToolError::Failed(format!(
            "{shown} is larger than {MAX_EDIT_BYTES} bytes; too large to edit"
        )));
    }
    let bytes =
        std::fs::read(path).map_err(|e| ToolError::Failed(format!("cannot read {shown}: {e}")))?;
    TextFile::decode(bytes, shown)
}

/// 1-based line number of byte offset `at` in `text`.
pub fn line_of(text: &str, at: usize) -> usize {
    text.as_bytes()[..at]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

/// Numbered excerpt of `lines` (1-based, inclusive range) in `read_file` format.
pub fn snippet(text: &str, from: usize, to: usize) -> String {
    text.lines()
        .enumerate()
        .skip(from.saturating_sub(1))
        .take(to.saturating_sub(from) + 1)
        .map(|(i, l)| {
            let l: String = l.chars().take(200).collect();
            format!("{:>6}\t{l}\n", i + 1)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_endings_and_bom() {
        for (bytes, bom, crlf) in [
            (&b"a\nb\n"[..], false, false),
            (b"a\r\nb\r\n", false, true),
            (b"\xef\xbb\xbfa\r\nb", true, true),
            (b"\xef\xbb\xbfa\nb\n", true, false),
            (b"a\r\nb\n", false, false), // mixed: left alone
            (b"", false, false),
        ] {
            let t = TextFile::decode(bytes.to_vec(), "f").unwrap();
            assert_eq!((t.bom, t.crlf), (bom, crlf), "{bytes:?}");
            assert_eq!(t.encode(), bytes, "{bytes:?}");
        }
        assert!(TextFile::decode(vec![0xff, 0xfe, 0x41], "f").is_err());
    }
}
