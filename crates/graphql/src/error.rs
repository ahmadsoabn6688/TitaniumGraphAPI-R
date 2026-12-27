//! Errors: what resolvers return, and what a response reports.

use std::fmt;
use std::sync::Arc;

use crate::value::Map;

/// An error returned by a resolver. The executor adds the response path and
/// source locations. `extensions` appear in the response error (e.g. `code`).
#[derive(Clone, Debug)]
pub struct FieldError {
    pub message: String,
    pub extensions: Option<Arc<Map>>,
}

impl FieldError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), extensions: None }
    }
    /// An error with an `extensions.code`.
    pub fn coded(code: &str, message: impl Into<String>) -> Self {
        let mut ext = Map::new();
        ext.insert("code".into(), code.into());
        Self { message: message.into(), extensions: Some(Arc::new(ext)) }
    }
    pub fn code(&self) -> Option<&str> {
        self.extensions.as_ref()?.get("code")?.as_str()
    }
}

impl fmt::Display for FieldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for FieldError {}

impl From<String> for FieldError {
    fn from(m: String) -> Self {
        Self::new(m)
    }
}
impl From<&str> for FieldError {
    fn from(m: &str) -> Self {
        Self::new(m)
    }
}

/// A 1-based source position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    pub line: u32,
    pub column: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathSegment {
    Key(Arc<str>),
    Index(usize),
}

/// One entry of a response's `errors`.
#[derive(Clone, Debug)]
pub struct GqlError {
    pub message: String,
    pub locations: Vec<Location>,
    pub path: Option<Vec<PathSegment>>,
    pub extensions: Option<Arc<Map>>,
}

impl GqlError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), locations: Vec::new(), path: None, extensions: None }
    }
    pub fn at(message: impl Into<String>, locations: Vec<Location>) -> Self {
        Self { locations, ..Self::new(message) }
    }
    pub fn code(&self) -> Option<&str> {
        self.extensions.as_ref()?.get("code")?.as_str()
    }
}

impl fmt::Display for GqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for GqlError {}
