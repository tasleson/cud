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

/// The escape sequence that sets the clipboard to `text`. Under tmux it is wrapped in a DCS
/// passthrough (with the escapes inside doubled) so that tmux hands it on to the terminal.
fn osc52(text: &str, in_tmux: bool) -> String {
    let osc = format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()));
    if in_tmux {
        format!("\x1bPtmux;{}\x1b\\", osc.replace('\x1b', "\x1b\x1b"))
    } else {
        osc
    }
}

/// Native clipboard programs to try, in order, as (program, arguments), for the session
/// kind described by the two environment checks.
fn native_commands(wayland: bool, x11: bool) -> Vec<(&'static str, &'static [&'static str])> {
    let mut cmds: Vec<(&'static str, &'static [&'static str])> = Vec::new();
    if wayland {
        cmds.push(("wl-copy", &[]));
    } else if x11 {
        cmds.push(("xclip", &["-selection", "clipboard"]));
        cmds.push(("xsel", &["--clipboard", "--input"]));
    }
    cmds
}

/// Put `text` on the clipboard. Returns once the escape sequence is written; the native
/// tool runs on a detached thread so that the UI never waits for it.
pub fn copy(text: &str) {
    let mut out = std::io::stdout().lock();
    let in_tmux = std::env::var_os("TMUX").is_some();
    if let Err(e) = out
        .write_all(osc52(text, in_tmux).as_bytes())
        .and_then(|()| out.flush())
    {
        tracing::warn!("cannot write the clipboard escape sequence: {e}");
    }
    drop(out);
    let cmds = native_commands(
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        std::env::var_os("DISPLAY").is_some(),
    );
    if cmds.is_empty() {
        return;
    }
    let text = text.to_string();
    std::thread::spawn(move || {
        for (program, args) in cmds {
            match pipe_to(program, args, &text) {
                Ok(()) => return,
                // a confined agent may not see the display server: OSC 52 is the main path
                Err(e) => tracing::debug!("native clipboard via {program} failed: {e}"),
            }
        }
    });
}

fn pipe_to(program: &str, args: &[&str], text: &str) -> std::io::Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    let status = child.wait()?;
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
        assert_eq!(osc52("foo", false), "\x1b]52;c;Zm9v\x07");
        assert_eq!(osc52("foo", true), "\x1bPtmux;\x1b\x1b]52;c;Zm9v\x07\x1b\\");
    }

    #[test]
    fn native_tools_follow_the_session_kind() {
        let names = |w, x| -> Vec<&str> { native_commands(w, x).iter().map(|c| c.0).collect() };
        assert_eq!(names(true, true), ["wl-copy"]);
        assert_eq!(names(false, true), ["xclip", "xsel"]);
        assert!(names(false, false).is_empty());
    }
}
