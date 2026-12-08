//! Taking over the terminal for the TUI and giving it back, on every way out.

use anyhow::{Context, Result};
use codeforme_tui::ratatui::crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use codeforme_tui::ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use codeforme_tui::ratatui::crossterm::{cursor::Show, execute};
use std::io::{Stdout, stdout};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::ThreadId;

/// The terminal is in TUI mode (raw, alternate screen) and must be restored.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// The keyboard enhancement flags were pushed and must be popped.
static ENHANCED: AtomicBool = AtomicBool::new(false);

/// The thread that runs the UI loop and so owns the terminal.
static UI_THREAD: OnceLock<ThreadId> = OnceLock::new();

pub type Terminal =
    codeforme_tui::ratatui::Terminal<codeforme_tui::ratatui::backend::CrosstermBackend<Stdout>>;

/// What a panic hook does about the terminal.
#[derive(Debug, PartialEq, Eq)]
enum PanicAction {
    /// Give the terminal back, then report the panic as usual.
    RestoreAndReport,
    /// The UI keeps running (a worker thread died and its owner copes): only log.
    LogOnly,
}

/// Only a panic on the UI thread ends the UI. A task that panics elsewhere is caught and
/// reported by whoever awaits it (the turn task), and the screen must stay as it is. The
/// other helpers (input thread, ticker, signal handlers) report their death through a
/// `DeathNotice` in chat.rs, which makes the loop quit and restore the terminal.
fn panic_action(active: bool, ui: Option<ThreadId>, current: ThreadId) -> PanicAction {
    match ui {
        Some(ui) if active && ui != current => PanicAction::LogOnly,
        _ => PanicAction::RestoreAndReport,
    }
}

/// Undo everything [`TerminalGuard::enter`] did. Safe to call more than once and from a
/// panic hook; errors are ignored because there is nowhere left to report them.
pub fn restore() {
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut out = stdout();
    if ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        out,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        Show
    );
    let _ = disable_raw_mode();
}

/// Restores the terminal when dropped (normal exit, early return with an error, or unwinding).
pub struct TerminalGuard;

impl TerminalGuard {
    pub fn enter() -> Result<(TerminalGuard, Terminal)> {
        // From here on every path must restore, so install the hook first.
        let previous = std::panic::take_hook();
        let _ = UI_THREAD.set(std::thread::current().id());
        std::panic::set_hook(Box::new(move |info| {
            let action = panic_action(
                ACTIVE.load(Ordering::SeqCst),
                UI_THREAD.get().copied(),
                std::thread::current().id(),
            );
            match action {
                // stderr is the screen: the previous hook would draw on it
                PanicAction::LogOnly => tracing::error!("panic outside the UI thread: {info}"),
                PanicAction::RestoreAndReport => {
                    restore();
                    previous(info);
                }
            }
        }));
        enable_raw_mode().context("cannot switch the terminal to raw mode")?;
        ACTIVE.store(true, Ordering::SeqCst);
        let guard = TerminalGuard;
        let mut out = stdout();
        execute!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )
        .context("cannot set up the terminal")?;
        // With the kitty keyboard protocol Shift+Enter is distinguishable from Enter;
        // elsewhere Alt+Enter is the way to insert a newline.
        if supports_keyboard_enhancement().unwrap_or(false)
            && execute!(
                out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .is_ok()
        {
            ENHANCED.store(true, Ordering::SeqCst);
        }
        let terminal = codeforme_tui::ratatui::Terminal::new(
            codeforme_tui::ratatui::backend::CrosstermBackend::new(out),
        )
        .context("cannot create the terminal")?;
        Ok((guard, terminal))
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_panic_on_the_ui_thread_takes_the_terminal_down() {
        let ui = std::thread::current().id();
        let other = std::thread::spawn(|| std::thread::current().id())
            .join()
            .unwrap();
        // (terminal active, recorded UI thread, panicking thread) -> action
        let cases = [
            (true, Some(ui), ui, PanicAction::RestoreAndReport),
            (true, Some(ui), other, PanicAction::LogOnly),
            // the TUI is gone again: panics report normally everywhere
            (false, Some(ui), other, PanicAction::RestoreAndReport),
            (true, None, other, PanicAction::RestoreAndReport),
        ];
        for (active, recorded, current, expected) in cases {
            assert_eq!(panic_action(active, recorded, current), expected);
        }
    }
}
