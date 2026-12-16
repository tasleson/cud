//! Copying text from the TUI to the system clipboard.
//!
//! The primary path is the OSC 52 escape sequence, which the terminal turns into a
//! clipboard write; it works over ssh and inside a confined agent. Where a native clipboard
//! tool is reachable it is used as well, for terminals that ignore OSC 52.

use std::io::Write;
use std::process::{Command, Stdio};

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(
                    BASE64_ALPHABET[(n >> (18 - 6 * i)) as usize & 63],
                ));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The most base64 text sent in one OSC 52 sequence; terminals (xterm's limit is about
/// this) drop or truncate larger ones.
pub const OSC52_MAX_BYTES: usize = 100_000;

/// The escape sequence that sets the clipboard to `text`, or `None` when it is too large
/// for terminals to accept. Under tmux it is wrapped in a DCS passthrough (with the escapes
/// inside doubled) so that tmux hands it on to the terminal.
fn osc52(text: &str, in_tmux: bool) -> Option<String> {
    let encoded = base64_encode(text.as_bytes());
    if encoded.len() > OSC52_MAX_BYTES {
        return None;
    }
    let osc = format!("\x1b]52;c;{encoded}\x07");
    Some(if in_tmux {
        format!("\x1bPtmux;{}\x1b\\", osc.replace('\x1b', "\x1b\x1b"))
    } else {
        osc
    })
}

type NativeCommand = (&'static str, &'static [&'static str]);

const TMUX_COMMAND: NativeCommand = ("tmux", &["load-buffer", "-w", "-"]);

/// Native clipboard programs, as (program, arguments), for the session kind described by
/// the environment checks. Inside tmux its buffer is loaded too (`-w` also sets the
/// clipboard through the outer terminal). Of the display tools, the first that works is
/// enough: Wayland's first, then X11's, which also serve XWayland.
fn native_commands(tmux: bool, wayland: bool, x11: bool) -> Vec<NativeCommand> {
    let mut cmds: Vec<NativeCommand> = Vec::new();
    if tmux {
        cmds.push(TMUX_COMMAND);
    }
    if wayland {
        cmds.push(("wl-copy", &[]));
    }
    if x11 {
        cmds.push(("xclip", &["-selection", "clipboard"]));
        cmds.push(("xsel", &["--clipboard", "--input"]));
    }
    cmds
}

/// Put `text` on the clipboard, best effort. Returns `false` when it is too large for an
/// OSC 52 sequence (the native tools are still tried). The escape sequence is written
/// before this returns; the native tools run on a detached thread so that the UI never
/// waits for them.
///
/// Under tmux, OSC 52 only gets through with `set -g set-clipboard on` and
/// `set -g allow-passthrough on` (tmux 3.3+).
pub fn copy(text: &str) -> bool {
    let in_tmux = std::env::var_os("TMUX").is_some();
    let sequence = osc52(text, in_tmux);
    if let Some(seq) = &sequence {
        let mut out = std::io::stdout().lock();
        if let Err(e) = out.write_all(seq.as_bytes()).and_then(|()| out.flush()) {
            tracing::warn!("cannot write the clipboard escape sequence: {e}");
        }
    }
    let cmds = native_commands(
        in_tmux,
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        std::env::var_os("DISPLAY").is_some(),
    );
    if !cmds.is_empty() {
        let text = text.to_string();
        std::thread::spawn(move || {
            for cmd @ (program, args) in cmds {
                match pipe_to(program, args, &text) {
                    // tmux's buffer is in addition to the display tools
                    Ok(()) if cmd != TMUX_COMMAND => return,
                    Ok(()) => {}
                    // a confined agent may not see the display server: OSC 52 is the main path
                    Err(e) => tracing::debug!("native clipboard via {program} failed: {e}"),
                }
            }
        });
    }
    sequence.is_some()
}

fn pipe_to(program: &str, args: &[&str], text: &str) -> std::io::Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // close stdin and reap the child even when writing failed, then report the first error
    let written = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(text.as_bytes()),
        None => Ok(()),
    };
    let status = child.wait();
    written?;
    let status = status?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("exited with {status}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_rfc_4648_vectors() {
        let cases = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
            ("\u{4e16}\u{754c}", "5LiW55WM"),
        ];
        for (input, want) in cases {
            assert_eq!(base64_encode(input.as_bytes()), want, "{input:?}");
        }
        assert_eq!(base64_encode(&[0xfb, 0xff, 0xfe]), "+//+");
    }

    #[test]
    fn osc52_is_wrapped_for_tmux() {
        assert_eq!(osc52("foo", false).unwrap(), "\x1b]52;c;Zm9v\x07");
        assert_eq!(
            osc52("foo", true).unwrap(),
            "\x1bPtmux;\x1b\x1b]52;c;Zm9v\x07\x1b\\"
        );
    }

    #[test]
    fn osc52_refuses_text_too_large_for_terminals() {
        let fits = "a".repeat(OSC52_MAX_BYTES / 4 * 3);
        assert!(osc52(&fits, false).is_some());
        assert!(osc52(&format!("{fits}abc"), false).is_none());
    }

    #[test]
    fn native_tools_follow_the_session_kind() {
        let names =
            |t, w, x| -> Vec<&str> { native_commands(t, w, x).iter().map(|c| c.0).collect() };
        assert_eq!(names(false, true, true), ["wl-copy", "xclip", "xsel"]);
        assert_eq!(names(false, true, false), ["wl-copy"]);
        assert_eq!(names(false, false, true), ["xclip", "xsel"]);
        assert_eq!(names(true, false, true), ["tmux", "xclip", "xsel"]);
        assert!(names(false, false, false).is_empty());
    }
}
