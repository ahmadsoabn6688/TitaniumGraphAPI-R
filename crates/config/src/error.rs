use std::fmt;

/// A configuration error. It displays the complete user-facing message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError(String);

impl ConfigError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        ConfigError(message.into())
    }

    pub fn message(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

/// Returns a formatted [`ConfigError`] from the enclosing function.
macro_rules! bail {
    ($($arg:tt)*) => {
        return Err($crate::error::ConfigError::new(format!($($arg)*)))
    };
}
pub(crate) use bail;
