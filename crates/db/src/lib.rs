//! The TiDB/MySQL access layer: a connection pool with prepared statement
//! caching, transactions, and decoding of every column type into
//! [`Value`](gqlgate_graphql::value::Value). The driver underneath is never
//! exposed.
//!
//! Cancellation is by dropping: a future that is dropped (or timed out by the
//! caller) while its statement is running closes that connection, frees its
//! pool slot at once, and has the server stop the statement.

mod conn;
mod db;
mod decode;
mod encode;
mod error;
mod options;
mod pool;

pub use db::{Db, ExecResult, Isolation, Queryer, Rows, Tx};
pub use decode::ColumnMeta;
pub use error::DbError;
pub use options::{DbOptions, TimeZone, TlsMode};
pub use pool::Stats;
