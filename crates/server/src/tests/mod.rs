//! Tests of the server over real sockets, on in-memory schemas (no
//! database).

pub(crate) mod support;

mod http;
mod ws;
mod ws_limits;
mod ws_ops;
