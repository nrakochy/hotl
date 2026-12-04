#![forbid(unsafe_code)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

mod child;
mod line;
mod message;
mod outbox;
mod peer;
mod pending;
mod stderr;

pub use child::{ChildPipes, ChildStdio};
pub use line::{Line, LineReader, CLIENT_LINE_MAX, SERVER_LINE_MAX};
pub use message::{
    decode, decode_object, encode, ErrorObject, ErrorResponse, Id, Incoming, Malformed,
    Notification, Request, Response, JSONRPC,
};
pub use outbox::{Closed, Outbox, OutboxConfig};
pub use peer::{Inbound, Issued, Peer, PeerConfig, PeerWords, RpcError};
pub use pending::{Pending, PendingGuard};
pub use stderr::{drain_stderr, StderrTail};
