//! Loads and validates the gqlgate YAML configuration.
//!
//! The YAML file defines four things:
//!   - `database`: how to reach TiDB/MySQL and which schema to expose
//!   - `server`:   HTTP listener + GraphiQL toggle (dev)
//!   - `jwt`:      how to *verify* tokens (issuance/signup is out of scope)
//!   - `roles`:    RBAC rules per role -> table -> operation
//!
//! plus the optional `tables:` section that shapes individual tables and views
//! (logical keys, declared relationships, GraphQL names, docs), `json_types:`
//! for typed JSON columns and `native_queries:` for parameterized SQL queries.

#![forbid(unsafe_code)]

mod config;
mod error;
mod filtering;
mod gofmt;
mod json_types;
mod native;
mod printable;
mod subscriptions;
mod tables;
mod yaml;

/// The YAML reader on its own, for the benchmarks in `bench/` only (opt-in
/// feature `bench-internals`); see `yaml/bench.rs`.
#[cfg(feature = "bench-internals")]
#[doc(hidden)]
pub use yaml::bench as bench_internals;

#[cfg(test)]
mod parity_tests;
#[cfg(test)]
mod tests;

pub use config::*;
pub use error::ConfigError;
pub use filtering::*;
pub use gofmt::{format_duration, quote};
pub use json_types::*;
pub use native::*;
pub use subscriptions::*;
pub use tables::*;
