//! Terminal UI for codeforme.
//!
//! The crate separates what the screen means from how it is drawn: [`app::App`] is a plain
//! state machine (`update(event) -> effects`) that knows nothing about the terminal or the
//! agent, and [`render`] draws it. The binary owns the I/O loop between the two.

pub mod app;
pub mod context_view;
pub mod markdown;
pub mod prompter;
pub mod render;
pub mod selection;
pub mod status;

pub use ratatui;
