//! Minimal Server-Sent Events parser plus the glue that turns an HTTP body into
//! normalized [`StreamEvent`]s via a provider-specific [`Decoder`].

use bytes::Bytes;
use codeforme_core::{EventStream, ProviderError, StreamEvent};
use futures::stream::{self, BoxStream, StreamExt};
use std::collections::VecDeque;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// The `event:` field, if any.
    pub event: Option<String>,
    /// The `data:` lines joined with `\n`.
    pub data: String,
}

/// Incremental parser; feed arbitrary byte chunks (they may split lines or UTF-8).
///
/// Lines end with `\n`, `\r\n` or a bare `\r`, per the SSE spec.
#[derive(Debug, Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
    started: bool,
    /// The previous byte was `\r`; a directly following `\n` belongs to the same
    /// terminator, even when it arrives in the next chunk.
    after_cr: bool,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        let mut out = Vec::new();
        for &b in chunk {
            if std::mem::take(&mut self.after_cr) && b == b'\n' {
                continue;
            }
            match b {
                b'\n' | b'\r' => {
                    self.after_cr = b == b'\r';
                    let line = std::mem::take(&mut self.buf);
                    if let Some(ev) = self.line(&String::from_utf8_lossy(&line)) {
                        out.push(ev);
                    }
                }
                _ => self.buf.push(b),
            }
        }
        out
    }

    /// Flush a final event not terminated by a blank line.
    pub fn finish(&mut self) -> Option<SseEvent> {
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            if let Some(ev) = self.line(&String::from_utf8_lossy(&rest)) {
                return Some(ev);
            }
        }
        self.dispatch()
    }

    fn line(&mut self, line: &str) -> Option<SseEvent> {
        let line = if self.started {
            line
        } else {
            line.strip_prefix('\u{feff}').unwrap_or(line)
        };
        self.started = true;
        if line.is_empty() {
            return self.dispatch();
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => self.data.push(value.to_string()),
            _ => {} // id, retry and unknown fields are irrelevant here
        }
        None
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let event = self.event.take();
        if self.data.is_empty() {
            return None;
        }
        Some(SseEvent {
            event,
            data: std::mem::take(&mut self.data).join("\n"),
        })
    }
}

/// Provider-specific translation of SSE events.
pub trait Decoder: Send + 'static {
    fn on_event(&mut self, ev: SseEvent) -> Result<Vec<StreamEvent>, ProviderError>;
    /// Called once when the body ends.
    fn on_end(&mut self) -> Result<Vec<StreamEvent>, ProviderError>;
}

struct State<D> {
    body: BoxStream<'static, Result<Bytes, reqwest::Error>>,
    parser: SseParser,
    decoder: D,
    queue: VecDeque<Result<StreamEvent, ProviderError>>,
    done: bool,
}

impl<D: Decoder> State<D> {
    fn push(&mut self, r: Result<Vec<StreamEvent>, ProviderError>) {
        match r {
            Ok(evs) => self.queue.extend(evs.into_iter().map(Ok)),
            Err(e) => {
                self.queue.push_back(Err(e));
                self.done = true;
            }
        }
    }
}

/// Drive `decoder` from an HTTP response body.
pub fn decode_response<D: Decoder>(resp: reqwest::Response, decoder: D) -> EventStream {
    let state = State {
        body: resp.bytes_stream().boxed(),
        parser: SseParser::new(),
        decoder,
        queue: VecDeque::new(),
        done: false,
    };
    stream::unfold(state, |mut st| async move {
        loop {
            if let Some(item) = st.queue.pop_front() {
                return Some((item, st));
            }
            if st.done {
                return None;
            }
            match st.body.next().await {
                Some(Ok(chunk)) => {
                    for ev in st.parser.feed(&chunk) {
                        let r = st.decoder.on_event(ev);
                        st.push(r);
                        if st.done {
                            break;
                        }
                    }
                }
                Some(Err(e)) => {
                    st.queue
                        .push_back(Err(ProviderError::Stream(e.to_string())));
                    st.done = true;
                }
                None => {
                    if let Some(ev) = st.parser.finish() {
                        let r = st.decoder.on_event(ev);
                        st.push(r);
                    }
                    if !st.done {
                        let r = st.decoder.on_end();
                        st.push(r);
                    }
                    st.done = true;
                }
            }
        }
    })
    .boxed()
}

/// Feed whole fixtures through a decoder (used by tests).
#[cfg(test)]
pub fn decode_str<D: Decoder>(
    decoder: &mut D,
    text: &str,
    chunk: usize,
) -> Result<Vec<StreamEvent>, ProviderError> {
    let mut parser = SseParser::new();
    let mut out = Vec::new();
    for piece in text.as_bytes().chunks(chunk.max(1)) {
        for ev in parser.feed(piece) {
            out.extend(decoder.on_event(ev)?);
        }
    }
    if let Some(ev) = parser.finish() {
        out.extend(decoder.on_event(ev)?);
    }
    out.extend(decoder.on_end()?);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str, chunk: usize) -> Vec<SseEvent> {
        let mut p = SseParser::new();
        let mut out: Vec<SseEvent> = input
            .as_bytes()
            .chunks(chunk)
            .flat_map(|c| p.feed(c))
            .collect();
        out.extend(p.finish());
        out
    }

    fn ev(event: Option<&str>, data: &str) -> SseEvent {
        SseEvent {
            event: event.map(Into::into),
            data: data.into(),
        }
    }

    #[test]
    fn parser_table() {
        let cases: Vec<(&str, Vec<SseEvent>)> = vec![
            ("event: a\ndata: 1\n\n", vec![ev(Some("a"), "1")]),
            (
                "data: 1\r\n\r\ndata: 2\r\n\r\n",
                vec![ev(None, "1"), ev(None, "2")],
            ),
            ("data: a\ndata: b\n\n", vec![ev(None, "a\nb")]),
            (": comment\ndata:x\n\n", vec![ev(None, "x")]),
            ("\u{feff}data: bom\n\n", vec![ev(None, "bom")]),
            ("data: tail", vec![ev(None, "tail")]),
            ("event: ping\n\n", vec![]),
            (
                "data: h\u{e9}llo \u{1f600}\n\n",
                vec![ev(None, "h\u{e9}llo \u{1f600}")],
            ),
            ("data: 1\r\rdata: 2\r\r", vec![ev(None, "1"), ev(None, "2")]),
            ("event: a\rdata: 1\r\n\r\n", vec![ev(Some("a"), "1")]),
            (
                "data: 1\n\r\ndata: 2\n\n",
                vec![ev(None, "1"), ev(None, "2")],
            ),
            ("id: 7\nretry: 5\ndata: k\n\n", vec![ev(None, "k")]),
        ];
        for (input, want) in cases {
            // Every chunk size, including 1 byte (splits multi-byte UTF-8).
            for chunk in [1, 2, 3, 7, 1000] {
                assert_eq!(parse(input, chunk), want, "{input:?} chunk={chunk}");
            }
        }
    }
}
