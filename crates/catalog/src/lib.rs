//! Reads table/column/key metadata for one schema out of
//! `information_schema` on TiDB (or any MySQL-compatible server), and
//! describes the result columns of native queries.

#![forbid(unsafe_code)]

mod load;
mod model;
mod native;

pub use load::{Options, load_with, table_columns};
pub use model::{Catalog, Column, ForeignKey, Index, Table, UniqueKey};
pub use native::{NATIVE_ALIAS, column_from_driver_type, query_columns};

use gqlgate_db::DbError;

/// Why introspection failed. It displays the complete user-facing message.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("{context}: {source}")]
    Query { context: String, source: DbError },
    /// A database error that the caller puts into context.
    #[error(transparent)]
    Db(#[from] DbError),
    /// The database answered, but the result cannot be used.
    #[error("{0}")]
    Invalid(String),
}

impl Error {
    /// The database error behind this one, if any.
    pub fn db_error(&self) -> Option<&DbError> {
        match self {
            Error::Query { source, .. } | Error::Db(source) => Some(source),
            Error::Invalid(_) => None,
        }
    }

    fn query(context: impl Into<String>) -> impl FnOnce(DbError) -> Self {
        move |source| Error::Query { context: context.into(), source }
    }
}
