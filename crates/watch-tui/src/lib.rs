#![forbid(unsafe_code)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

pub mod app;
pub mod view;

pub use app::{decode_key, update, AppState, Cmd, Msg};
pub use view::{rows, view, Row};
