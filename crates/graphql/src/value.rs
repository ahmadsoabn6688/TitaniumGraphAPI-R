//! The dynamic value every layer passes around: decoded SQL columns, GraphQL
//! arguments, JWT claims, JSON documents and resolver results.

use std::any::Any;
use std::collections::BTreeMap;

use crate::fast::HashMap;
use std::fmt;
use std::sync::Arc;

use chrono::{NaiveDate, NaiveDateTime};

use crate::error::FieldError;

/// A string-keyed map with a deterministic (sorted) iteration order.
pub type Map = BTreeMap<Arc<str>, Value>;

/// A dynamic value. Cloning is cheap: everything heap-allocated is shared.
#[derive(Clone, Default)]
pub enum Value {
    #[default]
    Null,
    Bool(bool),
    /// Any integer that fits an i64.
    Int(i64),
    /// Only integers above `i64::MAX` (e.g. large BIGINT UNSIGNED values).
    UInt(u64),
    Float(f64),
    Str(Arc<str>),
    Bytes(Arc<[u8]>),
    /// DATETIME / TIMESTAMP, always UTC.
    DateTime(NaiveDateTime),
    Date(NaiveDate),
    List(Arc<Vec<Value>>),
    Map(Arc<Map>),
    /// One database row (see [`Row`]).
    Row(Row),
    /// An opaque resolver source (e.g. a connection page); never serialized.
    Any(Arc<dyn Any + Send + Sync>),
    /// A failed list element or field: completing it reports the error at its
    /// own path and nulls only that (nullable) position.
    Error(Arc<FieldError>),
}

/// The column names of a result set, shared by all of its rows.
#[derive(Debug)]
pub struct RowShape {
    names: Vec<Arc<str>>,
    index: HashMap<Arc<str>, usize>,
}

impl RowShape {
    pub fn new<I, S>(names: I) -> Arc<Self>
    where
        I: IntoIterator<Item = S>,
        S: Into<Arc<str>>,
    {
        let names: Vec<Arc<str>> = names.into_iter().map(Into::into).collect();
        let index = names.iter().enumerate().map(|(i, n)| (n.clone(), i)).collect();
        Arc::new(Self { names, index })
    }
    pub fn names(&self) -> &[Arc<str>] {
        &self.names
    }
    pub fn position(&self, name: &str) -> Option<usize> {
        self.index.get(name).copied()
    }
}

/// One row of a result set, keyed by SQL column name.
#[derive(Clone, Debug)]
pub struct Row {
    shape: Arc<RowShape>,
    vals: Arc<[Value]>,
}

impl Row {
    /// `vals` must have one value per name of `shape`.
    pub fn new(shape: Arc<RowShape>, vals: Vec<Value>) -> Self {
        debug_assert_eq!(shape.names.len(), vals.len());
        Self { shape, vals: vals.into() }
    }
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.shape.position(name).and_then(|i| self.vals.get(i))
    }
    pub fn shape(&self) -> &Arc<RowShape> {
        &self.shape
    }
    pub fn values(&self) -> &[Value] {
        &self.vals
    }
    pub fn iter(&self) -> impl Iterator<Item = (&Arc<str>, &Value)> {
        self.shape.names.iter().zip(self.vals.iter())
    }
}

static NULL: Value = Value::Null;

impl Value {
    pub fn str(s: impl Into<Arc<str>>) -> Self {
        Value::Str(s.into())
    }
    pub fn list(v: Vec<Value>) -> Self {
        Value::List(Arc::new(v))
    }
    pub fn map(m: Map) -> Self {
        Value::Map(Arc::new(m))
    }
    pub fn any<T: Any + Send + Sync>(v: T) -> Self {
        Value::Any(Arc::new(v))
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Value::List(l) => Some(l),
            _ => None,
        }
    }
    pub fn as_map(&self) -> Option<&Map> {
        match self {
            Value::Map(m) => Some(m),
            _ => None,
        }
    }
    pub fn as_row(&self) -> Option<&Row> {
        match self {
            Value::Row(r) => Some(r),
            _ => None,
        }
    }
    /// The typed resolver source stored by [`Value::any`].
    pub fn downcast<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        match self {
            Value::Any(a) => a.clone().downcast::<T>().ok(),
            _ => None,
        }
    }
    /// Like [`Value::downcast`], borrowed.
    pub fn downcast_ref<T: Any + Send + Sync>(&self) -> Option<&T> {
        match self {
            Value::Any(a) => a.downcast_ref::<T>(),
            _ => None,
        }
    }
    /// The value under `key` of a map or row; `Null` when absent.
    pub fn key(&self, key: &str) -> &Value {
        match self {
            Value::Map(m) => m.get(key).unwrap_or(&NULL),
            Value::Row(r) => r.get(key).unwrap_or(&NULL),
            _ => &NULL,
        }
    }
}

impl fmt::Debug for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("null"),
            Value::Bool(v) => v.fmt(f),
            Value::Int(v) => v.fmt(f),
            Value::UInt(v) => v.fmt(f),
            Value::Float(v) => v.fmt(f),
            Value::Str(v) => v.fmt(f),
            Value::Bytes(v) => write!(f, "bytes[{}]", v.len()),
            Value::DateTime(v) => v.fmt(f),
            Value::Date(v) => v.fmt(f),
            Value::List(v) => v.fmt(f),
            Value::Map(v) => v.fmt(f),
            Value::Row(v) => f.debug_map().entries(v.iter()).finish(),
            Value::Any(_) => f.write_str("<opaque>"),
            Value::Error(e) => write!(f, "<error: {}>", e.message),
        }
    }
}

/// Structural equality; opaque and error values are never equal.
impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        use Value::*;
        match (self, other) {
            (Null, Null) => true,
            (Bool(a), Bool(b)) => a == b,
            (Int(a), Int(b)) => a == b,
            (UInt(a), UInt(b)) => a == b,
            (Float(a), Float(b)) => a == b,
            (Str(a), Str(b)) => a == b,
            (Bytes(a), Bytes(b)) => a == b,
            (DateTime(a), DateTime(b)) => a == b,
            (Date(a), Date(b)) => a == b,
            (List(a), List(b)) => a == b,
            (Map(a), Map(b)) => a == b,
            (Row(a), Row(b)) => a.iter().eq(b.iter()),
            _ => false,
        }
    }
}

macro_rules! from {
    ($($t:ty => |$v:ident| $e:expr),* $(,)?) => {
        $(impl From<$t> for Value { fn from($v: $t) -> Self { $e } })*
    };
}
from! {
    bool => |v| Value::Bool(v),
    i32 => |v| Value::Int(v as i64),
    i64 => |v| Value::Int(v),
    u32 => |v| Value::Int(v as i64),
    u64 => |v| i64::try_from(v).map(Value::Int).unwrap_or(Value::UInt(v)),
    usize => |v| Value::from(v as u64),
    f64 => |v| Value::Float(v),
    &str => |v| Value::Str(v.into()),
    String => |v| Value::Str(v.into()),
    Arc<str> => |v| Value::Str(v),
    NaiveDateTime => |v| Value::DateTime(v),
    NaiveDate => |v| Value::Date(v),
    Vec<Value> => |v| Value::list(v),
    Map => |v| Value::map(v),
    Row => |v| Value::Row(v),
    FieldError => |v| Value::Error(Arc::new(v)),
}
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Self {
        v.map(Into::into).unwrap_or(Value::Null)
    }
}
