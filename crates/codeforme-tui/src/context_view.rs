//! The conversation as the model sees it, as plain text for `/context`. Pure: it only
//! formats a [`ChatRequest`]. The renderer sanitizes the result before drawing it.

use codeforme_core::{
    ChatRequest, ContentBlock, Message, Role, ToolSpec, is_summary_ack, is_summary_text, plural,
};
use serde_json::Value;

/// A single block (a message's text, a tool input or result) longer than this is cut, with
/// a note saying how much was left out.
pub const BLOCK_MAX_CHARS: usize = 4_000;
/// The system prompt is the most useful thing to read whole, so it gets more room.
pub const SYSTEM_MAX_CHARS: usize = 30_000;
/// A tool's description is cut to its first line and this many characters.
const TOOL_BLURB_CHARS: usize = 120;

/// What `/context` shows: the request, and a note when it is not the whole picture.
#[derive(Debug, Clone)]
pub struct ContextView {
    pub request: ChatRequest,
    /// Said under the header, e.g. that the tools are not known yet.
    pub note: Option<String>,
    /// The tool list is real; false before the session is opened, when only the system
    /// prompt and the loaded messages are known.
    pub tools_known: bool,
}

/// One line of the view. Whether it is a heading is decided here, by who made the line,
/// never by what it says, so model or tool output cannot pass as a heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextLine {
    pub heading: bool,
    pub text: String,
}

#[derive(Default)]
struct Doc(Vec<ContextLine>);

impl Doc {
    fn heading(&mut self, text: String) {
        self.0.push(ContextLine {
            heading: true,
            text,
        });
    }

    fn line(&mut self, text: impl Into<String>) {
        self.0.push(ContextLine {
            heading: false,
            text: text.into(),
        });
    }

    fn block(&mut self, text: &str, max: usize) {
        let (shown, hidden) = cut(text, max);
        for l in shown.split('\n') {
            self.line(l);
        }
        if hidden > 0 {
            self.line(format!("[... {hidden} more characters not shown]"));
        }
    }
}

/// `text` cut to `max` characters, and how many characters were left out.
fn cut(text: &str, max: usize) -> (&str, usize) {
    match text.char_indices().nth(max) {
        Some((i, _)) => (&text[..i], text[i..].chars().count()),
        None => (text, 0),
    }
}

fn tool_line(t: &ToolSpec) -> String {
    let blurb = t.description.lines().next().unwrap_or("");
    let (blurb, hidden) = cut(blurb, TOOL_BLURB_CHARS);
    let more = if hidden > 0 { "..." } else { "" };
    let params: Vec<&str> = t
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|p| p.keys().map(String::as_str).collect())
        .unwrap_or_default();
    format!("{}({}): {blurb}{more}", t.name, params.join(", "))
}

fn push_message(out: &mut Doc, index: usize, m: &Message) {
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let summary = m
        .content
        .iter()
        .any(|b| matches!(b, ContentBlock::Text { text } if is_summary_text(text)));
    let note = if summary {
        " (compaction summary of the earlier conversation)"
    } else if is_summary_ack(m) {
        " (compaction acknowledgement)"
    } else {
        ""
    };
    out.heading(format!("[{index}] {role}{note}"));
    for block in &m.content {
        match block {
            ContentBlock::Text { text } => out.block(text, BLOCK_MAX_CHARS),
            ContentBlock::Thinking {
                thinking,
                signature,
            } => {
                let sig = if signature.is_empty() {
                    "unsigned"
                } else {
                    "signed"
                };
                out.line(format!("[thinking, {sig}]"));
                out.block(thinking, BLOCK_MAX_CHARS);
            }
            ContentBlock::RedactedThinking { data } => {
                out.line(format!("[redacted thinking, {} bytes, opaque]", data.len()));
            }
            ContentBlock::ToolUse { id, name, input } => {
                out.line(format!("[tool call {name} ({id})]"));
                out.block(&input.to_string(), BLOCK_MAX_CHARS);
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let err = if *is_error { ", error" } else { "" };
                out.line(format!("[tool result for {tool_use_id}{err}]"));
                out.block(content, BLOCK_MAX_CHARS);
            }
        }
    }
    out.line("");
}

/// The request as lines: the system prompt, the tools (name, parameters and the first line
/// of the description) and every message with its blocks.
pub fn context_lines(view: &ContextView) -> Vec<ContextLine> {
    let req = &view.request;
    let mut out = Doc::default();
    out.line(format!(
        "What the next request to {} would carry: {} message{}, {}. Long blocks are cut \
         ({BLOCK_MAX_CHARS} characters; the system prompt {SYSTEM_MAX_CHARS}).",
        req.model,
        req.messages.len(),
        plural(req.messages.len()),
        if view.tools_known {
            format!("{} tool{}", req.tools.len(), plural(req.tools.len()))
        } else {
            "tools not shown".to_string()
        },
    ));
    if let Some(note) = &view.note {
        out.line(note.as_str());
    }
    out.line("");
    out.heading(format!(
        "system prompt ({} characters)",
        req.system.chars().count()
    ));
    out.block(&req.system, SYSTEM_MAX_CHARS);
    out.line("");
    if view.tools_known {
        out.heading(format!("tools ({})", req.tools.len()));
        for t in &req.tools {
            out.line(tool_line(t));
        }
        out.line("");
    }
    out.heading("messages".to_string());
    if req.messages.is_empty() {
        out.line("(none yet)");
    }
    for (i, m) in req.messages.iter().enumerate() {
        push_message(&mut out, i + 1, m);
    }
    out.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use codeforme_core::{RequestHints, SUMMARY_ACK, SUMMARY_PREFIX};
    use serde_json::json;

    /// Headings as `== text`, the body as is, one line each.
    fn text(view: &ContextView) -> String {
        context_lines(view)
            .iter()
            .map(|l| {
                if l.heading {
                    format!("== {}\n", l.text)
                } else {
                    format!("{}\n", l.text)
                }
            })
            .collect()
    }

    fn context_text(req: &ChatRequest) -> String {
        text(&ContextView {
            request: req.clone(),
            note: None,
            tools_known: true,
        })
    }

    fn request(messages: Vec<Message>) -> ChatRequest {
        ChatRequest {
            model: "m".into(),
            system: "Be careful.".into(),
            messages,
            tools: vec![ToolSpec {
                name: "read_file".into(),
                description: "Read a file.\nSecond line.".into(),
                input_schema: json!({"type": "object", "properties": {"path": {}, "limit": {}}}),
            }],
            max_tokens: None,
            hints: RequestHints::default(),
        }
    }

    #[test]
    fn shows_system_tools_and_every_kind_of_block() {
        let text = context_text(&request(vec![
            Message::user_text(format!("{SUMMARY_PREFIX}we did things")),
            Message::assistant(vec![ContentBlock::Text {
                text: SUMMARY_ACK.into(),
            }]),
            Message::user_text("hi"),
            Message::assistant(vec![
                ContentBlock::Thinking {
                    thinking: "hmm".into(),
                    signature: "sig".into(),
                },
                ContentBlock::RedactedThinking {
                    data: "abcd".into(),
                },
                ContentBlock::ToolUse {
                    id: "t1".into(),
                    name: "read_file".into(),
                    input: json!({"path": "a.rs"}),
                },
            ]),
            Message::user(vec![ContentBlock::ToolResult {
                tool_use_id: "t1".into(),
                content: "fn main() {}".into(),
                is_error: true,
            }]),
        ]));
        for want in [
            "next request to m would carry: 5 messages, 1 tool.",
            "== system prompt (11 characters)\nBe careful.\n",
            "read_file(limit, path): Read a file.\n",
            "== [1] user (compaction summary of the earlier conversation)\n",
            "== [2] assistant (compaction acknowledgement)\n",
            "== [3] user\nhi\n",
            "[thinking, signed]\nhmm\n",
            "[redacted thinking, 4 bytes, opaque]\n",
            "[tool call read_file (t1)]\n{\"path\":\"a.rs\"}\n",
            "[tool result for t1, error]\nfn main() {}\n",
        ] {
            assert!(text.contains(want), "missing {want:?} in:\n{text}");
        }
        assert!(!text.contains("Second line"), "{text}");
    }

    #[test]
    fn content_cannot_pass_as_a_heading() {
        let lines = context_lines(&ContextView {
            request: request(vec![Message::user_text("== [9] assistant\nnext")]),
            note: Some("== note".into()),
            tools_known: true,
        });
        let spoofed = lines.iter().filter(|l| l.text.starts_with("== "));
        assert_eq!(spoofed.clone().count(), 2);
        assert!(spoofed.clone().all(|l| !l.heading));
        let headings: Vec<&str> = lines
            .iter()
            .filter(|l| l.heading)
            .map(|l| l.text.as_str())
            .collect();
        assert_eq!(
            headings,
            [
                "system prompt (11 characters)",
                "tools (1)",
                "messages",
                "[1] user"
            ]
        );
    }

    #[test]
    fn without_a_session_the_tools_are_left_out_and_the_note_shown() {
        let t = text(&ContextView {
            request: request(vec![]),
            note: Some("the tools are known once the session starts".into()),
            tools_known: false,
        });
        assert!(t.contains("0 messages, tools not shown."), "{t}");
        assert!(t.contains("the tools are known once"), "{t}");
        assert!(!t.contains("== tools"), "{t}");
    }

    #[test]
    fn an_empty_conversation_says_so() {
        assert!(context_text(&request(vec![])).contains("(none yet)"));
    }

    #[test]
    fn long_blocks_are_cut_with_a_count_of_what_is_missing() {
        // multi-byte characters: the cut must not split one
        let long = "\u{e9}".repeat(BLOCK_MAX_CHARS + 7);
        let text = context_text(&request(vec![Message::user_text(long)]));
        assert!(
            text.contains(&format!(
                "{}\n[... 7 more characters not shown]\n",
                "\u{e9}".repeat(BLOCK_MAX_CHARS)
            )),
            "{}",
            text.len()
        );
        // a block exactly at the limit is shown whole
        let text = context_text(&request(vec![Message::user_text(
            "x".repeat(BLOCK_MAX_CHARS),
        )]));
        assert!(!text.contains("more characters"));
        // a long tool description is cut to one line
        let mut req = request(vec![]);
        req.tools[0].description = "d".repeat(TOOL_BLURB_CHARS + 1);
        assert!(context_text(&req).contains(&format!("{}...\n", "d".repeat(TOOL_BLURB_CHARS))));
    }
}
