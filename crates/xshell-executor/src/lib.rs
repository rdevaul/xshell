//! Per-user executors: the session host decides and records, and an executor
//! running as the person carries the command out.
//!
//! [`serve`] is the executor. It listens on a socket, serves only the
//! account the session host runs under, and runs one command per
//! connection in its own process group. [`relay`] is the session host's
//! side: a small process that connects, checks which account serves the
//! socket, sends the request and copies the streams.
//!
//! Each side identifies the other by the peer credentials the kernel
//! reports for the socket, never by anything the peer sends.
//!
//! See `docs/fabric-executor-design.md`.

pub mod cli;
mod client;
mod protocol;
mod server;

pub use client::{
    RELAY_REFUSED, RELAY_UNREACHABLE, RelayConfig, hold, open, prepare_write, relay, start,
};
pub use protocol::{
    ExitReport, Frame, OpenRequest, OpenedReport, PROTOCOL_VERSION, Request, WriteRequest,
    permitted_variable,
};
pub use server::{DEFAULT_MAX_COMMANDS, ServeConfig, Server, stop_on_termination};
