mod line;
mod stderr;

pub use line::{Line, LineReader, CLIENT_LINE_MAX, SERVER_LINE_MAX};
pub use stderr::{drain_stderr, StderrTail};
