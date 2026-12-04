//! Elm core for `hotl tui`: everything pure lives here — state, update, view,
//! the modal vim editor, the loop-motif animation frames, and the ACP client
//! codec. All I/O stays in the `hotl` binary's runtime (`src/tui.rs`); effects
//! leave `update` only as [`app::Cmd`] data. The TUI talks ONLY the ACP wire —
//! never the engine directly.

#![forbid(unsafe_code)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

pub mod anim;
pub mod app;
pub mod client;
pub mod complete;
pub mod focus;
pub mod frame;
#[cfg(test)]
mod frame_pins;
pub mod modal;
pub mod paste;
pub mod program_status;
pub mod scroll;
pub mod select;
pub mod view;
pub mod vim;
pub mod wrap;
