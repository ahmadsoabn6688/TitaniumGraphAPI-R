//! The executable-document AST (queries, mutations, subscriptions and
//! fragments). Selection sets and fields are shared (`Arc`) so execution
//! plans can hold on to them without copying.

use std::sync::Arc;

/// A byte offset range into the source, plus the 1-based line/column of its
/// start (computed by the parser, so errors never need the source again).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Loc {
    pub start: u32,
    pub end: u32,
    pub line: u32,
    pub column: u32,
}

#[derive(Clone, Debug)]
pub struct Name {
    pub value: Arc<str>,
    pub loc: Loc,
}

#[derive(Clone, Debug)]
pub struct Document {
    pub definitions: Vec<Definition>,
}

#[derive(Clone, Debug)]
pub enum Definition {
    Operation(Arc<OperationDefinition>),
    Fragment(Arc<FragmentDefinition>),
    /// A type-system definition (SDL): parsed far enough to be reported as
    /// not executable. `kind` is graphql-go's node kind, e.g. "ObjectDefinition".
    TypeSystem {
        kind: &'static str,
        name: Option<Name>,
        loc: Loc,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationType {
    Query,
    Mutation,
    Subscription,
}

impl OperationType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Mutation => "mutation",
            Self::Subscription => "subscription",
        }
    }
}

#[derive(Clone, Debug)]
pub struct OperationDefinition {
    pub operation: OperationType,
    pub name: Option<Name>,
    pub variable_definitions: Vec<VariableDefinition>,
    pub directives: Vec<Directive>,
    pub selection_set: Arc<SelectionSet>,
    pub loc: Loc,
}

#[derive(Clone, Debug)]
pub struct FragmentDefinition {
    pub name: Name,
    pub type_condition: NamedType,
    pub directives: Vec<Directive>,
    pub selection_set: Arc<SelectionSet>,
    pub loc: Loc,
}

#[derive(Clone, Debug)]
pub struct VariableDefinition {
    pub variable: Name,
    pub ty: Type,
    pub default_value: Option<ValueNode>,
    pub loc: Loc,
}

#[derive(Clone, Debug)]
pub struct SelectionSet {
    pub selections: Vec<Selection>,
    pub loc: Loc,
}

#[derive(Clone, Debug)]
pub enum Selection {
    Field(Arc<Field>),
    FragmentSpread(Arc<FragmentSpread>),
    InlineFragment(Arc<InlineFragment>),
}

#[derive(Clone, Debug)]
pub struct Field {
    pub alias: Option<Name>,
    pub name: Name,
    pub arguments: Vec<Argument>,
    pub directives: Vec<Directive>,
    pub selection_set: Option<Arc<SelectionSet>>,
    pub loc: Loc,
}

impl Field {
    pub fn response_key(&self) -> &Arc<str> {
        &self.alias.as_ref().unwrap_or(&self.name).value
    }
}

#[derive(Clone, Debug)]
pub struct FragmentSpread {
    pub name: Name,
    pub directives: Vec<Directive>,
    pub loc: Loc,
}

#[derive(Clone, Debug)]
pub struct InlineFragment {
    pub type_condition: Option<NamedType>,
    pub directives: Vec<Directive>,
    pub selection_set: Arc<SelectionSet>,
    pub loc: Loc,
}

#[derive(Clone, Debug)]
pub struct Argument {
    pub name: Name,
    pub value: ValueNode,
    pub loc: Loc,
}

#[derive(Clone, Debug)]
pub struct Directive {
    pub name: Name,
    pub arguments: Vec<Argument>,
    pub loc: Loc,
}

#[derive(Clone, Debug)]
pub struct NamedType {
    pub name: Name,
    pub loc: Loc,
}

#[derive(Clone, Debug)]
pub enum Type {
    Named(NamedType),
    List(Box<Type>, Loc),
    NonNull(Box<Type>, Loc),
}

#[derive(Clone, Debug)]
pub struct ValueNode {
    pub kind: ValueKind,
    pub loc: Loc,
}

#[derive(Clone, Debug)]
pub enum ValueKind {
    Variable(Name),
    /// The literal text, unparsed (graphql-go keeps it as a string too).
    Int(Arc<str>),
    Float(Arc<str>),
    String(Arc<str>),
    Boolean(bool),
    /// graphql-go v0.8.1 has no null literal; the GraphQL spec does.
    Null,
    Enum(Arc<str>),
    List(Vec<ValueNode>),
    Object(Vec<ObjectField>),
}

#[derive(Clone, Debug)]
pub struct ObjectField {
    pub name: Name,
    pub value: ValueNode,
    pub loc: Loc,
}
