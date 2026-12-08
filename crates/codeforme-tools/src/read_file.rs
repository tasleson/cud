//! `read_file`: numbered lines from a file inside the workspace.

use crate::env::{FileStamp, ToolEnv};
use crate::path::resolve_in_workspace;
use async_trait::async_trait;
use codeforme_core::{Tool, ToolContext, ToolError, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::sync::Arc;

pub const DEFAULT_LINE_LIMIT: usize = 2000;
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
pub const MAX_LINE_CHARS: usize = 2000;
/// Hard bound on bytes buffered per line (UTF-8 chars are at most 4 bytes), so a file
/// without newlines cannot exhaust memory.
pub const MAX_LINE_BYTES: usize = MAX_LINE_CHARS * 4;
const BINARY_SNIFF_BYTES: usize = 8192;

#[derive(Debug, Deserialize)]
struct Input {
    path: String,
    /// 1-based first line.
    offset: Option<usize>,
    limit: Option<usize>,
    /// Show the last `limit` lines instead (like `tail`).
    from_end: Option<bool>,
}

pub struct ReadFile {
    env: Arc<ToolEnv>,
}

impl ReadFile {
    pub fn new(env: Arc<ToolEnv>) -> ReadFile {
        ReadFile { env }
    }
}

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        "Read a text file inside the workspace. Returns lines prefixed with their 1-based line number. \
         Use offset and limit to page through large files, or from_end to see the last lines. \
         Output is capped in size. Read a file before editing it."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, relative to the workspace root."},
                "offset": {"type": "integer", "minimum": 1, "description": "1-based line to start at (default 1)."},
                "limit": {"type": "integer", "minimum": 1, "description": "Maximum number of lines (default 2000)."},
                "from_end": {"type": "boolean", "description": "Return the last `limit` lines instead of starting at offset (like tail). Cannot be combined with offset."}
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = ToolError::parse_input(input)?;
        let path = resolve_in_workspace(&ctx.workspace_root, &input.path)?;
        let offset = input.offset.unwrap_or(1).max(1);
        let limit = input.limit.unwrap_or(DEFAULT_LINE_LIMIT).max(1);
        let from_end = input.from_end.unwrap_or(false);
        if from_end && input.offset.is_some() {
            return Err(ToolError::InvalidInput(
                "offset cannot be combined with from_end".into(),
            ));
        }
        let shown = input.path.clone();
        let env = self.env.clone();
        tokio::task::spawn_blocking(move || {
            let (out, stamp) = read_lines(&path, &shown, offset, limit, from_end)?;
            env.record_read(&path, stamp);
            Ok(out)
        })
        .await
        .map_err(|e| ToolError::Failed(format!("read task failed: {e}")))?
    }
}

/// Read one line into `buf`, keeping at most `MAX_LINE_BYTES` of it and discarding the
/// rest. Returns `None` at EOF, else whether the line was cut short.
fn read_line_bounded(reader: &mut impl BufRead, buf: &mut Vec<u8>) -> io::Result<Option<bool>> {
    buf.clear();
    reader
        .by_ref()
        .take(MAX_LINE_BYTES as u64 + 1)
        .read_until(b'\n', buf)?;
    if buf.is_empty() {
        return Ok(None);
    }
    if buf.len() <= MAX_LINE_BYTES || buf.last() == Some(&b'\n') {
        return Ok(Some(false));
    }
    // Over the limit: drop the extra byte and skip the remainder of the line without
    // buffering it.
    buf.truncate(MAX_LINE_BYTES);
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => {
                reader.consume(i + 1);
                break;
            }
            None => {
                let n = chunk.len();
                reader.consume(n);
            }
        }
    }
    Ok(Some(true))
}

fn read_lines(
    path: &std::path::Path,
    shown: &str,
    offset: usize,
    limit: usize,
    from_end: bool,
) -> Result<(ToolOutput, FileStamp), ToolError> {
    let io = |e: std::io::Error| ToolError::Failed(format!("cannot read {shown}: {e}"));
    // `path` is canonical, so this follows no symlinks. Reject FIFOs, sockets and devices
    // before opening: opening a FIFO would block this thread indefinitely.
    let meta = std::fs::metadata(path).map_err(io)?;
    if meta.is_dir() {
        return Err(ToolError::Failed(format!(
            "{shown} is a directory; use list_dir"
        )));
    }
    if !meta.is_file() {
        return Err(ToolError::Failed(format!("{shown} is not a regular file")));
    }
    // Taken before reading: a concurrent change makes the file look stale, never fresh.
    let stamp = FileStamp::from_metadata(&meta);
    let mut sniff = Vec::new();
    File::open(path)
        .map_err(io)?
        .take(BINARY_SNIFF_BYTES as u64)
        .read_to_end(&mut sniff)
        .map_err(io)?;
    if sniff.contains(&0) {
        return Err(ToolError::Failed(format!(
            "{shown} looks like a binary file"
        )));
    }

    let mut reader = BufReader::new(File::open(path).map_err(io)?);
    let mut buf = Vec::new();
    let mut lineno = 0usize;
    let render = |lineno: usize, buf: &[u8], cut: bool| {
        let text = String::from_utf8_lossy(buf);
        let text = text.trim_end_matches(['\n', '\r']);
        let mut rendered = format!("{lineno:>6}\t");
        if cut || text.chars().count() > MAX_LINE_CHARS {
            rendered.extend(text.chars().take(MAX_LINE_CHARS));
            rendered.push_str(" [line truncated]");
        } else {
            rendered.push_str(text);
        }
        rendered.push('\n');
        rendered
    };

    if from_end {
        // Keep only the newest lines that fit both caps.
        let mut tail: VecDeque<(usize, String)> = VecDeque::new();
        let mut bytes = 0usize;
        while let Some(cut) = read_line_bounded(&mut reader, &mut buf).map_err(io)? {
            lineno += 1;
            let rendered = render(lineno, &buf, cut);
            bytes += rendered.len();
            tail.push_back((lineno, rendered));
            while tail.len() > limit || (bytes > MAX_OUTPUT_BYTES && tail.len() > 1) {
                let (_, old) = tail.pop_front().expect("non-empty");
                bytes -= old.len();
            }
        }
        if lineno == 0 {
            return Ok((ToolOutput::text("[empty file]\n"), stamp));
        }
        let first = tail.front().map_or(1, |(n, _)| *n);
        let mut out: String = tail.into_iter().map(|(_, r)| r).collect();
        if first > 1 {
            out.push_str(&format!(
                "[showing the last lines of {lineno}; lines 1-{} omitted, read them with offset=1]\n",
                first - 1
            ));
        }
        return Ok((ToolOutput::text(out), stamp));
    }

    let mut out = String::new();
    let mut last_shown = 0usize;
    let mut stop_note = None;
    while let Some(cut) = read_line_bounded(&mut reader, &mut buf).map_err(io)? {
        lineno += 1;
        if lineno < offset {
            continue;
        }
        if lineno - offset >= limit {
            stop_note = Some(format!("line limit of {limit} reached"));
            break;
        }
        let rendered = render(lineno, &buf, cut);
        if out.len() + rendered.len() > MAX_OUTPUT_BYTES {
            stop_note = Some(format!(
                "output size limit of {MAX_OUTPUT_BYTES} bytes reached"
            ));
            break;
        }
        out.push_str(&rendered);
        last_shown = lineno;
    }
    if let Some(note) = stop_note {
        let next = if last_shown == 0 {
            offset
        } else {
            last_shown + 1
        };
        out.push_str(&format!(
            "[truncated: {note}; continue with offset={next}]\n"
        ));
    } else if last_shown == 0 {
        out = if lineno == 0 {
            "[empty file]\n".into()
        } else {
            format!("[offset {offset} is past the end of the file ({lineno} lines)]\n")
        };
    }
    Ok((ToolOutput::text(out), stamp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn ctx(dir: &tempfile::TempDir) -> ToolContext {
        ToolContext::new(dir.path().join("ws"))
    }

    fn setup() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("ws")).unwrap();
        fs::write(dir.path().join("ws/f.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        fs::write(dir.path().join("ws/empty.txt"), "").unwrap();
        fs::write(dir.path().join("ws/bin"), [1u8, 0, 2]).unwrap();
        fs::write(dir.path().join("ws/big.txt"), "x\n".repeat(5000)).unwrap();
        fs::write(dir.path().join("ws/huge.txt"), "x\n".repeat(20_000)).unwrap();
        fs::write(dir.path().join("ws/wide.txt"), "y".repeat(5000)).unwrap();
        fs::write(dir.path().join("secret.txt"), "TOP SECRET").unwrap();
        dir
    }

    async fn read(dir: &tempfile::TempDir, input: Value) -> Result<String, ToolError> {
        ReadFile::new(ToolEnv::detached())
            .call(input, &ctx(dir))
            .await
            .map(|o| o.content)
    }

    #[tokio::test]
    async fn reads_with_line_numbers_and_paging() {
        let dir = setup();
        // (input, substrings that must appear, substrings that must not)
        let cases = [
            (
                json!({"path": "f.txt"}),
                vec!["     1\tone", "     4\tfour"],
                vec!["truncated"],
            ),
            (
                json!({"path": "f.txt", "offset": 2, "limit": 2}),
                vec!["     2\ttwo", "     3\tthree", "offset=4"],
                vec!["one", "four"],
            ),
            (
                json!({"path": "f.txt", "offset": 99}),
                vec!["past the end"],
                vec![],
            ),
            (json!({"path": "empty.txt"}), vec!["empty file"], vec![]),
            (
                json!({"path": "big.txt"}),
                vec!["[truncated: line limit of 2000", "offset=2001"],
                vec![],
            ),
            (
                json!({"path": "wide.txt"}),
                vec!["[line truncated]"],
                vec![],
            ),
        ];
        for (input, must, must_not) in cases {
            let out = read(&dir, input.clone()).await.unwrap();
            for m in must {
                assert!(out.contains(m), "{input}: missing {m:?} in {out:?}");
            }
            for m in must_not {
                assert!(!out.contains(m), "{input}: unexpected {m:?}");
            }
            assert!(out.len() <= MAX_OUTPUT_BYTES + 200);
        }
    }

    #[tokio::test]
    async fn from_end_shows_the_tail() {
        let dir = setup();
        // (input, must contain, must not contain)
        let cases = [
            (
                json!({"path": "f.txt", "from_end": true, "limit": 2}),
                vec!["     3\tthree", "     4\tfour", "lines 1-2 omitted"],
                vec!["one", "two"],
            ),
            (
                json!({"path": "f.txt", "from_end": true}),
                vec!["     1\tone", "     4\tfour"],
                vec!["omitted"],
            ),
            (
                json!({"path": "empty.txt", "from_end": true}),
                vec!["empty file"],
                vec![],
            ),
            (
                json!({"path": "huge.txt", "from_end": true, "limit": 100_000}),
                vec!["20000\tx", "omitted"],
                vec![],
            ),
        ];
        for (input, must, must_not) in cases {
            let out = read(&dir, input.clone()).await.unwrap();
            for m in must {
                assert!(out.contains(m), "{input}: missing {m:?}");
            }
            for m in must_not {
                assert!(!out.contains(m), "{input}: unexpected {m:?}");
            }
            assert!(out.len() <= MAX_OUTPUT_BYTES + 200);
        }
        let err = read(
            &dir,
            json!({"path": "f.txt", "from_end": true, "offset": 2}),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn reading_records_the_file_for_stale_checks() {
        let dir = setup();
        let env = ToolEnv::detached();
        let p = dir.path().join("ws/f.txt").canonicalize().unwrap();
        assert!(env.check_fresh(&p, "f.txt").is_err());
        ReadFile::new(env.clone())
            .call(json!({"path": "f.txt", "limit": 1}), &ctx(&dir))
            .await
            .unwrap();
        env.check_fresh(&p, "f.txt").unwrap();
    }

    #[tokio::test]
    async fn huge_lines_are_bounded() {
        let dir = setup();
        let ws = dir.path().join("ws");
        // 256 KiB with no newline, then a normal line: the long line is truncated and the
        // reader resynchronizes on the next line.
        let mut content = "z".repeat(256 << 10);
        content.push_str("\nafter\n");
        fs::write(ws.join("long.txt"), content).unwrap();
        let out = read(&dir, json!({"path": "long.txt"})).await.unwrap();
        assert!(
            out.contains("[line truncated]") && out.contains("     2\tafter"),
            "{}",
            &out[out.len() - 80..]
        );
        assert!(out.len() < MAX_LINE_CHARS + 200);
        // A file that is one giant line with no terminator at all.
        fs::write(ws.join("nonl.txt"), "q".repeat(256 << 10)).unwrap();
        let out = read(&dir, json!({"path": "nonl.txt"})).await.unwrap();
        assert!(out.contains("[line truncated]") && out.len() < MAX_LINE_CHARS + 200);
    }

    #[tokio::test]
    async fn output_size_is_capped() {
        let dir = setup();
        let out = read(&dir, json!({"path": "huge.txt", "limit": 100_000}))
            .await
            .unwrap();
        assert!(
            out.contains("output size limit"),
            "{}",
            &out[out.len().saturating_sub(120)..]
        );
        assert!(out.len() <= MAX_OUTPUT_BYTES + 200);
    }

    #[tokio::test]
    async fn refuses_paths_outside_workspace() {
        let dir = setup();
        let abs = dir.path().join("secret.txt").display().to_string();
        for path in [
            "../secret.txt",
            "../ws/../secret.txt",
            abs.as_str(),
            "/etc/passwd",
        ] {
            let err = read(&dir, json!({"path": path})).await.unwrap_err();
            assert!(matches!(err, ToolError::Denied(_)), "{path}: {err:?}");
        }
    }

    #[tokio::test]
    async fn rejects_bad_inputs() {
        let dir = setup();
        let cases = [
            (json!({}), "invalid input"),
            (json!({"path": 5}), "invalid input"),
            (json!({"path": "f.txt", "offset": -1}), "invalid input"),
            (json!({"path": "bin"}), "binary"),
            (json!({"path": "."}), "directory"),
            (json!({"path": "nope"}), "no such file"),
        ];
        for (input, want) in cases {
            let err = read(&dir, input.clone()).await.unwrap_err().to_string();
            assert!(err.contains(want), "{input}: {err}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn special_files_are_rejected_without_blocking() {
        let dir = setup();
        let fifo = dir.path().join("ws/pipe");
        // No libc/nix dev-dependency: use mkfifo(1) and skip where it is unavailable.
        match std::process::Command::new("mkfifo").arg(&fifo).status() {
            Ok(st) if st.success() => {}
            _ => return,
        }
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read(&dir, json!({"path": "pipe"})),
        )
        .await
        .expect("read_file blocked on a FIFO")
        .unwrap_err()
        .to_string();
        assert!(err.contains("not a regular file"), "{err}");
        // Device files are rejected the same way.
        let err = ReadFile::new(ToolEnv::detached())
            .call(json!({"path": "/dev/null"}), &ToolContext::new("/dev"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a regular file"), "{err}");
    }
}
