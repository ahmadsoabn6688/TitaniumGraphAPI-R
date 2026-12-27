use std::io;

use mysql_async::{DriverError, Error as MyError, IoError};

/// A failed database call.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DbError {
    /// The server rejected the statement (or the login).
    #[error("{}", server_text(*code, state, message))]
    Server { code: u16, state: String, message: String },
    /// The database cannot be reached, or the connection broke mid-statement.
    #[error("{0}")]
    Unavailable(String),
    /// Anything else: a caller bug, a bad option, a malformed value.
    #[error("{0}")]
    Other(String),
}

fn server_text(code: u16, state: &str, message: &str) -> String {
    if state.is_empty() { format!("Error {code}: {message}") } else { format!("Error {code} ({state}): {message}") }
}

impl DbError {
    /// The server's error number, when the server reported the error.
    pub fn code(&self) -> Option<u16> {
        match self {
            DbError::Server { code, .. } => Some(*code),
            _ => None,
        }
    }

    pub(crate) fn invalid_connection() -> Self {
        DbError::Unavailable("invalid connection".to_owned())
    }

    pub(crate) fn tx_done() -> Self {
        DbError::Other("sql: transaction has already been committed or rolled back".to_owned())
    }

    pub(crate) fn closed() -> Self {
        DbError::Other("sql: database is closed".to_owned())
    }
}

/// Maps an error of a statement on an established connection.
pub(crate) fn statement_error(err: MyError) -> DbError {
    match err {
        MyError::Server(e) => server_error(e.code, e.state, e.message),
        MyError::Io(_) | MyError::Driver(DriverError::ConnectionClosed) => {
            tracing::debug!(error = %err, "database connection lost");
            DbError::invalid_connection()
        }
        MyError::Driver(DriverError::PacketTooLarge) => packet_too_large(),
        err => DbError::Other(err.to_string()),
    }
}

pub(crate) fn packet_too_large() -> DbError {
    DbError::Other("packet for query is too large. Try adjusting the `Config.MaxAllowedPacket`".to_owned())
}

/// Maps an error of connecting and logging in to `addr`.
pub(crate) fn connect_error(addr: &str, err: MyError) -> DbError {
    match err {
        MyError::Io(IoError::Io(e)) => dial_error(addr, &e),
        MyError::Io(IoError::Tls(e)) => DbError::Unavailable(format!("tls: {e}")),
        MyError::Driver(DriverError::NoClientSslFlagFromServer) => {
            DbError::Other("TLS requested but server does not support TLS".to_owned())
        }
        MyError::Driver(DriverError::CleartextPluginDisabled) => DbError::Other(
            "this user requires clear text authentication. If you still want to use it, please add 'allowCleartextPasswords=1' to your DSN"
                .to_owned(),
        ),
        err => statement_error(err),
    }
}

fn dial_error(addr: &str, err: &io::Error) -> DbError {
    let text = match err.kind() {
        io::ErrorKind::ConnectionRefused => "connect: connection refused".to_owned(),
        // The peer accepted the connection and then hung up during the login.
        io::ErrorKind::UnexpectedEof => return DbError::invalid_connection(),
        _ => err.to_string(),
    };
    DbError::Unavailable(format!("dial tcp {addr}: {text}"))
}

/// Errors sent before the login completes (e.g. "Too many connections") reach
/// us unparsed as `#<state><message>`, or without any state.
fn server_error(code: u16, state: String, message: String) -> DbError {
    if let Some((marker, rest)) = message.split_at_checked(6)
        && let Some(real) = marker.strip_prefix('#')
        && real.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
    {
        return DbError::Server { code, state: real.to_owned(), message: rest.to_owned() };
    }
    DbError::Server { code, state, message }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display() {
        let err = server_error(1062, "23000".into(), "Duplicate entry '1' for key 'PRIMARY'".into());
        assert_eq!(err.to_string(), "Error 1062 (23000): Duplicate entry '1' for key 'PRIMARY'");
        assert_eq!(err.code(), Some(1062));
        let err = DbError::Server { code: 1040, state: String::new(), message: "Too many connections".into() };
        assert_eq!(err.to_string(), "Error 1040: Too many connections");
        let err = server_error(1040, "HY000".into(), "#08004Too many connections".into());
        assert_eq!(err.to_string(), "Error 1040 (08004): Too many connections");
        // A '#' that is no state marker stays part of the message.
        let err = server_error(1, "HY000".into(), "#é is odd".into());
        assert_eq!(err.to_string(), "Error 1 (HY000): #é is odd");
        assert_eq!(DbError::invalid_connection().to_string(), "invalid connection");
        assert_eq!(DbError::invalid_connection().code(), None);
    }
}
