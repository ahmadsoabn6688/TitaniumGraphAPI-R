//! gqlgate's end-to-end suite: it runs the real gateway in-process against a
//! live TiDB and drives it over HTTP and WebSocket, exactly as a client would.
//!
//! The suite is opt-in. It runs only when GQLGATE_E2E_DSN points at a TiDB
//! server, e.g.
//!
//!     GQLGATE_E2E_DSN='root@tcp(127.0.0.1:4000)/' cargo test -p gqlgate --test e2e
//!
//! Without it every test returns at once, so a plain `cargo test` stays
//! database-free.

mod harness;
mod helpers;
mod wsclient;

mod aggregate;
mod filter;
mod filter_joincols;
mod hardening;
mod harness_unit;
mod integrity;
mod relkeys;
mod smoke;

mod modeling;
mod modeling_keys;
mod mutations;
mod mutations_keys;
mod native;
mod nulls;
mod runtime;
mod subscriptions;
