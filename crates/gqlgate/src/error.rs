use std::fmt::Display;

/// Why the gateway could not start, reload or serve. It displays the complete
/// user-facing message.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct GateError(String);

impl GateError {
    pub(crate) fn new(message: impl Display) -> Self {
        Self(message.to_string())
    }

    /// The gateway was told to stop before it was up.
    pub(crate) fn canceled() -> Self {
        Self("context canceled".to_owned())
    }

    /// Whether this is a transient "dependencies still coming up" condition
    /// worth retrying at startup (as opposed to a real misconfiguration). A
    /// hot reload never asks: a config naming a missing table is rejected
    /// there at once.
    pub(crate) fn is_not_ready(&self) -> bool {
        [
            "cannot reach database",             // not accepting connections
            "contains no exposable base tables", // the schema exists but is not seeded yet
            "Unknown database",                  // the schema is not created yet
            "does not exist",                    // the identity table or schema is not created yet
            // A table the config (tables:, a relationship target or a role)
            // names is not created yet: the seeder is still running.
            "is not among the exposed tables",
        ]
        .iter()
        .any(|s| self.0.contains(s))
    }
}

/// Returns a formatted [`GateError`] from the enclosing function.
macro_rules! bail {
    ($($arg:tt)*) => {
        return Err($crate::error::GateError::new(format_args!($($arg)*)))
    };
}
pub(crate) use bail;
