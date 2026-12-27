//! Error codes and the classification of database errors.

use gqlgate_db::DbError;
use gqlgate_graphql::{FieldError, Value};

use crate::runtime::RoleView;

// `extensions.code` values. They classify what went wrong so clients can
// react (show a "name taken" message, retry a conflict) without parsing
// messages.
/// Duplicate value for a unique key.
pub const CODE_CONSTRAINT_VIOLATION: &str = "constraint_violation";
/// Missing parent, or the row is still referenced.
pub const CODE_FOREIGN_KEY_VIOLATION: &str = "foreign_key_violation";
/// Required column left null.
pub const CODE_NOT_NULL_VIOLATION: &str = "not_null_violation";
/// Value longer than the column.
pub const CODE_DATA_TOO_LONG: &str = "data_too_long";
/// Value out of range / invalid for the column.
pub const CODE_DATA_EXCEPTION: &str = "data_exception";
/// A table CHECK constraint failed.
pub const CODE_CHECK_VIOLATION: &str = "check_violation";
/// Lock wait, deadlock or write conflict: retry.
pub const CODE_CONFLICT: &str = "conflict";
/// The request ran out of time.
pub const CODE_TIMEOUT: &str = "timeout";
/// Anything else the database reported.
pub const CODE_DATABASE_ERROR: &str = "database_error";
/// A role's insert/update check failed.
pub const CODE_PERMISSION_ERROR: &str = "permission_error";
/// server.max_response_rows / max_response_bytes exceeded.
pub const CODE_RESPONSE_TOO_LARGE: &str = "response_too_large";
/// Stored JSON does not fit its declared json_type.
pub const CODE_JSON_SHAPE_MISMATCH: &str = "json_shape_mismatch";

const GENERIC: &str = "database error (enable server.debug to see details)";

/// The code and client-safe message of a MySQL/TiDB error number. The raw
/// database message is never used here: it can carry SQL, key names and
/// values of columns the role cannot read (a duplicate-key message quotes
/// the conflicting value).
fn classify(number: u16) -> (&'static str, &'static str) {
    match number {
        1062 | 1586 => {
            (CODE_CONSTRAINT_VIOLATION, "unique constraint violated: a row with the same key already exists")
        }
        1451 => (CODE_FOREIGN_KEY_VIOLATION, "foreign key violation: the row is still referenced by other rows"),
        1452 => (CODE_FOREIGN_KEY_VIOLATION, "foreign key violation: the referenced row does not exist"),
        1048 => (CODE_NOT_NULL_VIOLATION, "not-null violation: a required column was set to null"),
        1364 => (CODE_NOT_NULL_VIOLATION, "not-null violation: a required column has no value and no default"),
        1406 => (CODE_DATA_TOO_LONG, "value too long for its column"),
        1264 => (CODE_DATA_EXCEPTION, "value out of range for its column"),
        1690 => (CODE_DATA_EXCEPTION, "value out of range"),
        1265 => (CODE_DATA_EXCEPTION, "value truncated for its column"),
        1292 | 1366 => (CODE_DATA_EXCEPTION, "invalid value for its column"),
        3819 => (CODE_CHECK_VIOLATION, "check constraint violated"),
        1205 => (CODE_CONFLICT, "lock wait timeout: the rows are locked by another transaction; retry the request"),
        1213 => (CODE_CONFLICT, "deadlock with a concurrent transaction; retry the request"),
        8002 | 8022 | 9007 => {
            (CODE_CONFLICT, "write conflict with a concurrent transaction; retry the request")
        }
        8028 => (CODE_CONFLICT, "the table definition changed during the transaction; retry the request"),
        _ => (CODE_DATABASE_ERROR, GENERIC),
    }
}

/// The code and client-safe message for a database error, plus the server's
/// error number when there is one.
pub(crate) fn classify_db_error(err: &DbError) -> (&'static str, &'static str, Option<u16>) {
    match err {
        DbError::Server { code, .. } => {
            let (c, m) = classify(*code);
            (c, m, Some(*code))
        }
        _ => (CODE_DATABASE_ERROR, GENERIC, None),
    }
}

impl RoleView {
    /// Turns a database error into a client-facing coded error. Expected,
    /// user-caused errors get their code and a safe message; anything else is
    /// masked. With server.debug the database's own message is passed on.
    pub(crate) fn db_err(&self, err: DbError) -> FieldError {
        let (code, msg, number) = classify_db_error(&err);
        let role = &*self.role;
        if self.shared.cfg.server.debug {
            let mut e = FieldError::coded(code, err.to_string());
            if let (Some(n), Some(ext)) = (number, e.extensions.as_mut()) {
                std::sync::Arc::make_mut(ext).insert("db_error_number".into(), Value::Int(n.into()));
            }
            return e;
        }
        if code == CODE_DATABASE_ERROR {
            tracing::error!(role, err = %err, "database error");
        } else {
            tracing::info!(role, code, err = %err, "database rejected the request");
        }
        FieldError::coded(code, msg)
    }
}

pub(crate) fn response_too_large(max_rows: u64) -> FieldError {
    FieldError::coded(
        CODE_RESPONSE_TOO_LARGE,
        format!(
            "response row limit exceeded: the request reads more than {max_rows} rows (server.max_response_rows); \
             ask for fewer rows with first/limit/where or split the request"
        ),
    )
}

/// A write whose rows do not satisfy the role's insert/update check. The
/// mutation has been rolled back.
pub(crate) fn check_failed(op: &str, table: &str) -> FieldError {
    FieldError::coded(
        CODE_PERMISSION_ERROR,
        format!(
            "permission check failed: a row written by this {op} on {table:?} does not satisfy the role's {op} check; \
             nothing was written"
        ),
    )
}

/// A write whose rows could not all be found again by their key, so the
/// role's check cannot be verified. It fails closed: rolled back.
pub(crate) fn check_unverifiable(op: &str, table: &str) -> FieldError {
    FieldError::coded(
        CODE_PERMISSION_ERROR,
        format!(
            "permission check failed: the rows written by this {op} on {table:?} could not be found again by their key \
             to verify the role's {op} check; nothing was written (send key values in the form the column stores them)"
        ),
    )
}
