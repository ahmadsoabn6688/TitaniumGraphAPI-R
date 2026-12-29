//! The type system. Types refer to each other by name ([`TypeRef`]), so
//! recursive types need no late binding: a [`SchemaDef`] collects definitions
//! and [`crate::Schema::new`] checks and freezes them.

use std::sync::Arc;

use indexmap::IndexMap;

use crate::ast::ValueNode;
use crate::exec::Resolver;
use crate::value::Value;

/// A reference to a type, possibly wrapped in lists and non-nulls.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TypeRef {
    Named(Arc<str>),
    List(Box<TypeRef>),
    NonNull(Box<TypeRef>),
}

impl TypeRef {
    pub fn named(name: impl Into<Arc<str>>) -> Self {
        Self::Named(name.into())
    }
    pub fn list(self) -> Self {
        Self::List(Box::new(self))
    }
    /// Non-null; already non-null references are returned unchanged.
    pub fn non_null(self) -> Self {
        match self {
            Self::NonNull(_) => self,
            t => Self::NonNull(Box::new(t)),
        }
    }
    /// The innermost named type.
    pub fn base(&self) -> &Arc<str> {
        match self {
            Self::Named(n) => n,
            Self::List(t) | Self::NonNull(t) => t.base(),
        }
    }
    pub fn is_non_null(&self) -> bool {
        matches!(self, Self::NonNull(_))
    }
}

/// GraphQL notation: `[posts!]!`.
impl std::fmt::Display for TypeRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Named(n) => f.write_str(n),
            Self::List(t) => write!(f, "[{t}]"),
            Self::NonNull(t) => write!(f, "{t}!"),
        }
    }
}

#[derive(Clone, Debug)]
pub enum TypeDef {
    Scalar(Arc<ScalarDef>),
    Object(ObjectDef),
    Interface(InterfaceDef),
    Union(UnionDef),
    Enum(EnumDef),
    InputObject(InputObjectDef),
}

impl TypeDef {
    pub fn name(&self) -> &Arc<str> {
        match self {
            Self::Scalar(t) => &t.name,
            Self::Object(t) => &t.name,
            Self::Interface(t) => &t.name,
            Self::Union(t) => &t.name,
            Self::Enum(t) => &t.name,
            Self::InputObject(t) => &t.name,
        }
    }
}

/// Returning `None` from any of these means "cannot be represented": null on
/// output, a coercion error on input (graphql-go's nil return).
pub type SerializeFn = fn(&Value) -> Option<Value>;
pub type ParseValueFn = fn(&Value) -> Option<Value>;
pub type ParseLiteralFn = fn(&ValueNode) -> Option<Value>;

#[derive(Clone)]
pub struct ScalarDef {
    pub name: Arc<str>,
    pub description: Option<String>,
    /// Resolver result -> a JSON-representable value.
    pub serialize: SerializeFn,
    /// A JSON variable value -> the internal input value.
    pub parse_value: ParseValueFn,
    /// A literal in the document -> the internal input value.
    pub parse_literal: ParseLiteralFn,
}

impl std::fmt::Debug for ScalarDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "scalar {}", self.name)
    }
}

pub type Fields = IndexMap<Arc<str>, FieldDef>;
pub type Args = IndexMap<Arc<str>, InputValueDef>;

#[derive(Clone, Debug, Default)]
pub struct ObjectDef {
    pub name: Arc<str>,
    pub description: Option<String>,
    /// Names of the implemented interfaces.
    pub interfaces: Vec<Arc<str>>,
    pub fields: Fields,
    /// Whether a value of an interface or union is of this type; asked when
    /// the abstract type has no `resolve_type` (graphql-go's `IsTypeOf`).
    pub is_type_of: Option<IsTypeOfFn>,
}

/// See [`ObjectDef::is_type_of`].
pub type IsTypeOfFn = fn(&Value) -> bool;

#[derive(Clone, Debug)]
pub struct FieldDef {
    pub ty: TypeRef,
    pub description: Option<String>,
    /// `Some` marks the field deprecated.
    pub deprecation_reason: Option<String>,
    pub args: Args,
    pub resolver: Resolver,
    /// What resolving it costs, for a server that bounds the cost of a
    /// request before running it.
    pub cost: Cost,
}

/// What a field costs per object it is resolved on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cost {
    /// Computed from what its parent already holds.
    #[default]
    Free,
    /// One database read, of at most one row (or one aggregate).
    Read,
    /// One database read of up to a page of rows, whose size the named
    /// argument sets: it multiplies the cost of the field's selections.
    Page(&'static str),
}

impl FieldDef {
    pub fn new(ty: TypeRef, resolver: Resolver) -> Self {
        Self { ty, description: None, deprecation_reason: None, args: Args::new(), resolver, cost: Cost::Free }
    }
    /// A field reading `key` from its parent map or row.
    pub fn key(ty: TypeRef, key: impl Into<Arc<str>>) -> Self {
        Self::new(ty, Resolver::Key(key.into()))
    }
    pub fn describe(mut self, d: impl Into<String>) -> Self {
        self.description = Some(d.into()).filter(|d| !d.is_empty());
        self
    }
    /// An empty reason means "not deprecated".
    pub fn deprecate(mut self, reason: impl Into<String>) -> Self {
        self.deprecation_reason = Some(reason.into()).filter(|d| !d.is_empty());
        self
    }
    pub fn arg(mut self, name: impl Into<Arc<str>>, def: InputValueDef) -> Self {
        self.args.insert(name.into(), def);
        self
    }
    pub fn costs(mut self, cost: Cost) -> Self {
        self.cost = cost;
        self
    }
}

/// An argument or an input object field.
#[derive(Clone, Debug)]
pub struct InputValueDef {
    pub ty: TypeRef,
    pub description: Option<String>,
    /// The default, as an internal (already coerced) value.
    pub default_value: Option<Value>,
}

impl InputValueDef {
    pub fn new(ty: TypeRef) -> Self {
        Self { ty, description: None, default_value: None }
    }
    pub fn describe(mut self, d: impl Into<String>) -> Self {
        self.description = Some(d.into()).filter(|d| !d.is_empty());
        self
    }
    pub fn default(mut self, v: impl Into<Value>) -> Self {
        self.default_value = Some(v.into());
        self
    }
}

/// Picks the runtime object type name of an abstract value.
pub type ResolveTypeFn = Arc<dyn Fn(&Value) -> Option<Arc<str>> + Send + Sync>;

#[derive(Clone)]
pub struct InterfaceDef {
    pub name: Arc<str>,
    pub description: Option<String>,
    pub fields: Fields,
    pub resolve_type: Option<ResolveTypeFn>,
}

#[derive(Clone)]
pub struct UnionDef {
    pub name: Arc<str>,
    pub description: Option<String>,
    pub types: Vec<Arc<str>>,
    pub resolve_type: Option<ResolveTypeFn>,
}

impl std::fmt::Debug for InterfaceDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "interface {}", self.name)
    }
}
impl std::fmt::Debug for UnionDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "union {}", self.name)
    }
}

#[derive(Clone, Debug)]
pub struct EnumDef {
    pub name: Arc<str>,
    pub description: Option<String>,
    pub values: IndexMap<Arc<str>, EnumValueDef>,
}

#[derive(Clone, Debug)]
pub struct EnumValueDef {
    /// The internal value (e.g. `asc` -> "ASC").
    pub value: Value,
    pub description: Option<String>,
    pub deprecation_reason: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct InputObjectDef {
    pub name: Arc<str>,
    pub description: Option<String>,
    pub fields: IndexMap<Arc<str>, InputValueDef>,
    /// A filter (a `where`): a field given a variable that was not sent is
    /// not left out, which would widen the filter, but is coerced to a
    /// [`Value::Error`] for the resolver to report.
    pub filter: bool,
}

/// The input of [`crate::Schema::new`]. The built-in scalars (String, Int,
/// Float, Boolean, ID) and introspection types are added automatically.
/// Definitions that no root reaches are dropped, like graphql-go does.
#[derive(Clone, Debug, Default)]
pub struct SchemaDef {
    pub query: Arc<str>,
    pub mutation: Option<Arc<str>>,
    pub subscription: Option<Arc<str>>,
    pub types: IndexMap<Arc<str>, TypeDef>,
}

impl SchemaDef {
    pub fn add(&mut self, t: TypeDef) {
        self.types.insert(t.name().clone(), t);
    }
}
