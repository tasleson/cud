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
use std::sync::atomic::{AtomicBool, Ordering};

/// The terminal is in TUI mode (raw, alternate screen) and must be restored.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// The keyboard enhancement flags were pushed and must be popped.
static ENHANCED: AtomicBool = AtomicBool::new(false);

pub type Terminal =
    codeforme_tui::ratatui::Terminal<codeforme_tui::ratatui::backend::CrosstermBackend<Stdout>>;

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
        std::panic::set_hook(Box::new(move |info| {
            restore();
            previous(info);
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
