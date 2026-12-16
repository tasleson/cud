//! The base protocol: `Content-Length` framed JSON messages.

use serde_json::Value;

/// Largest message accepted; a server that announces more is broken or hostile.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const HEADER_END: &[u8] = b"\r\n\r\n";
const CONTENT_LENGTH: &str = "content-length";

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("malformed header line {0:?}")]
    BadHeader(String),
    #[error("missing Content-Length header")]
    NoLength,
    #[error("invalid Content-Length {0:?}")]
    BadLength(String),
    #[error("message of {0} bytes exceeds the {MAX_MESSAGE_BYTES} byte limit")]
    TooLarge(usize),
    /// The frame was well formed but its body is not JSON. The frame is consumed, so
    /// reading can go on.
    #[error("message body is not JSON: {0}")]
    BadJson(String),
}

impl FrameError {
    /// After a fatal error the byte stream cannot be trusted any more.
    pub fn is_fatal(&self) -> bool {
        !matches!(self, FrameError::BadJson(_))
    }
}

/// `msg` with its header, ready to write.
pub fn encode(msg: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(msg).expect("a JSON value always serializes");
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    out
}

/// Cuts a byte stream into messages, however the bytes arrive: in pieces, or several
/// messages at once.
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete message, `None` when more bytes are needed.
    pub fn next_message(&mut self) -> Result<Option<Value>, FrameError> {
        let Some(end) = self
            .buf
            .windows(HEADER_END.len())
            .position(|w| w == HEADER_END)
        else {
            // a header that never ends must not grow without bound
            if self.buf.len() > 8 * 1024 {
                return Err(FrameError::BadHeader("header too long".into()));
            }
            return Ok(None);
        };
        let length = parse_headers(&self.buf[..end])?;
        if length > MAX_MESSAGE_BYTES {
            return Err(FrameError::TooLarge(length));
        }
        let start = end + HEADER_END.len();
        if self.buf.len() < start + length {
            return Ok(None);
        }
        let body: Vec<u8> = self.buf.drain(..start + length).skip(start).collect();
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(|e| FrameError::BadJson(e.to_string()))
    }
}

fn parse_headers(head: &[u8]) -> Result<usize, FrameError> {
    let head = String::from_utf8_lossy(head);
    let mut length = None;
    for line in head.split("\r\n") {
        let Some((name, value)) = line.split_once(':') else {
            return Err(FrameError::BadHeader(line.to_string()));
        };
        if name.trim().eq_ignore_ascii_case(CONTENT_LENGTH) {
            let v = value.trim();
            length = Some(
                v.parse::<usize>()
                    .map_err(|_| FrameError::BadLength(v.to_string()))?,
            );
        }
    }
    length.ok_or(FrameError::NoLength)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn all(d: &mut Decoder) -> Vec<Value> {
        std::iter::from_fn(|| d.next_message().unwrap()).collect()
    }

    #[test]
    fn round_trip_including_multibyte_text() {
        let msg = json!({"jsonrpc": "2.0", "method": "x", "params": {"s": "h\u{e9}llo \u{1f600}"}});
        let bytes = encode(&msg);
        assert!(bytes.starts_with(b"Content-Length: "));
        let mut d = Decoder::default();
        d.push(&bytes);
        assert_eq!(all(&mut d), [msg]);
    }

    #[test]
    fn a_message_split_at_every_byte_is_reassembled() {
        let msgs = [json!({"id": 1, "r": "\u{e9}"}), json!({"id": 2})];
        let bytes: Vec<u8> = msgs.iter().flat_map(encode).collect();
        let mut d = Decoder::default();
        let mut got = Vec::new();
        for b in &bytes {
            d.push(std::slice::from_ref(b));
            got.extend(all(&mut d));
        }
        assert_eq!(got, msgs);
    }

    #[test]
    fn several_messages_in_one_chunk() {
        let msgs = [json!(1), json!({"a": 2}), json!("three")];
        let mut d = Decoder::default();
        d.push(&msgs.iter().flat_map(encode).collect::<Vec<_>>());
        assert_eq!(all(&mut d), msgs);
        assert_eq!(d.next_message(), Ok(None));
    }

    #[test]
    fn header_names_are_case_insensitive_and_other_headers_ignored() {
        let mut d = Decoder::default();
        d.push(b"content-type: application/vscode-jsonrpc; charset=utf-8\r\nCONTENT-LENGTH:  2 \r\n\r\n{}");
        assert_eq!(all(&mut d), [json!({})]);
    }

    #[test]
    fn bad_headers_are_errors() {
        for (bytes, want) in [
            (
                &b"Content-Length: 2\r\nnonsense\r\n\r\n{}"[..],
                FrameError::BadHeader("nonsense".into()),
            ),
            (b"Content-Type: x\r\n\r\n{}", FrameError::NoLength),
            (
                b"Content-Length: abc\r\n\r\n{}",
                FrameError::BadLength("abc".into()),
            ),
            (
                b"Content-Length: -1\r\n\r\n{}",
                FrameError::BadLength("-1".into()),
            ),
            (
                b"Content-Length: 99999999999\r\n\r\n",
                FrameError::TooLarge(99_999_999_999),
            ),
        ] {
            let mut d = Decoder::default();
            d.push(bytes);
            let err = d.next_message().unwrap_err();
            assert_eq!(err, want);
            assert!(err.is_fatal());
        }
    }

    #[test]
    fn a_bad_body_is_not_fatal_and_the_next_message_still_reads() {
        let mut d = Decoder::default();
        d.push(b"Content-Length: 3\r\n\r\nabc");
        d.push(&encode(&json!({"ok": true})));
        let err = d.next_message().unwrap_err();
        assert!(matches!(err, FrameError::BadJson(_)) && !err.is_fatal());
        assert_eq!(d.next_message(), Ok(Some(json!({"ok": true}))));
    }

    #[test]
    fn a_header_that_never_ends_is_refused() {
        let mut d = Decoder::default();
        d.push(&[b'x'; 9000]);
        assert!(matches!(d.next_message(), Err(FrameError::BadHeader(_))));
    }
}
