//! Errors: what resolvers return, and what a response reports.

use std::fmt;
use std::sync::Arc;

use crate::value::Map;

// The `extensions.code` of the errors the engine itself reports.
/// The document does not parse.
pub const CODE_PARSE_FAILED: &str = "parse_failed";
/// The document is not valid for the schema, names no runnable operation, or
/// its variables do not fit their declared types: nothing was executed.
pub const CODE_VALIDATION_FAILED: &str = "validation_failed";
/// A fault of the server (a panic, a resolver breaking its type's contract),
/// not of the request.
pub const CODE_INTERNAL_ERROR: &str = "internal_error";

/// `extensions` with just this code.
fn code_only(code: &str) -> Arc<Map> {
    Arc::new(Map::from([("code".into(), code.into())]))
}

/// Gives `extensions` a code unless it has one already.
fn add_code(extensions: &mut Option<Arc<Map>>, code: &str) {
    match extensions {
        None => *extensions = Some(code_only(code)),
        Some(ext) if !ext.contains_key("code") => {
            Arc::make_mut(ext).insert("code".into(), code.into());
        }
        Some(_) => {}
    }
}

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
        Self { message: message.into(), extensions: Some(code_only(code)) }
    }
    pub fn code(&self) -> Option<&str> {
        self.extensions.as_ref()?.get("code")?.as_str()
    }
    /// This error, with `code` unless it has a code already.
    pub fn or_code(mut self, code: &str) -> Self {
        add_code(&mut self.extensions, code);
        self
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
    /// This error, with `code` unless it has a code already.
    pub fn or_code(mut self, code: &str) -> Self {
        add_code(&mut self.extensions, code);
        self
    }
}

impl fmt::Display for GqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for GqlError {}
