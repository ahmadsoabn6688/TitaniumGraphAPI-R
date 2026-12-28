//! Execution: the resolver API and the executor.
//!
//! The executor is breadth-first and runs in *waves*, which is what makes
//! relationship batching deterministic: it calls the resolver of every field
//! that is ready, collecting the futures of the deferred ones; only when no
//! resolver is left to call does it await that wave (all of its futures
//! concurrently), complete their values, and start over with the fields
//! below them. A resolver that registers its parent key with a loader before
//! returning its future therefore always shares one batch with every sibling.

mod cache;
mod context;
mod executor;
mod json;

pub use cache::DocumentCache;
pub use context::{ExecContext, ExecContextBuilder};
pub use executor::{ExecParams, Response, ResponseData, execute};
pub use json::{MAX_JSON_DEPTH, parse_json, to_json_string, write_errors, write_json, write_json_f64, write_json_str};

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use futures::future::BoxFuture;

use crate::ast;
use crate::error::FieldError;
use crate::schema::Schema;
use crate::types::TypeRef;
use crate::value::{Map, Value};

pub type FieldResult = Result<Value, FieldError>;

/// What a resolver hands back.
pub enum Resolved {
    Ready(FieldResult),
    /// Awaited after every resolver of the current wave was called.
    Deferred(BoxFuture<'static, FieldResult>),
}

impl Resolved {
    pub fn ok(v: impl Into<Value>) -> Self {
        Self::Ready(Ok(v.into()))
    }
    pub fn err(e: impl Into<FieldError>) -> Self {
        Self::Ready(Err(e.into()))
    }
    pub fn defer(f: impl Future<Output = FieldResult> + Send + 'static) -> Self {
        Self::Deferred(Box::pin(f))
    }
}

impl From<FieldResult> for Resolved {
    fn from(r: FieldResult) -> Self {
        Self::Ready(r)
    }
}

pub type ResolveFn = Arc<dyn Fn(ResolveParams<'_>) -> Resolved + Send + Sync>;

#[derive(Clone, Default)]
pub enum Resolver {
    /// Reads the field's own name from the parent map or row.
    #[default]
    Default,
    /// Reads this key from the parent map or row (no call, no clone of the
    /// parent): the fast path for columns.
    Key(Arc<str>),
    Fn(ResolveFn),
}

impl Resolver {
    pub fn new(f: impl Fn(ResolveParams<'_>) -> Resolved + Send + Sync + 'static) -> Self {
        Self::Fn(Arc::new(f))
    }
}

impl fmt::Debug for Resolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Default => f.write_str("Default"),
            Self::Key(k) => write!(f, "Key({k})"),
            Self::Fn(_) => f.write_str("Fn"),
        }
    }
}

pub struct ResolveParams<'a> {
    pub source: &'a Value,
    /// Coerced arguments. An argument that was not supplied (and has no
    /// default) is absent; an explicit null counts as not supplied, like in
    /// graphql-go. Shared between all parents of the same field.
    pub args: &'a Arc<Map>,
    pub ctx: &'a ExecContext,
    pub info: ResolveInfo<'a>,
}

/// Where in the request a resolver runs.
#[derive(Clone, Copy)]
pub struct ResolveInfo<'a> {
    pub field_name: &'a Arc<str>,
    pub parent_type: &'a Arc<str>,
    pub return_type: &'a TypeRef,
    /// Every occurrence of the field merged into this response key.
    pub field_nodes: &'a [Arc<ast::Field>],
    pub operation: &'a Arc<ast::OperationDefinition>,
    pub document: &'a Arc<ast::Document>,
    pub variables: &'a Arc<Map>,
    pub schema: &'a Schema,
    /// Builds the response path on demand; see [`ResolveInfo::path`].
    pub(crate) path: &'a (dyn Fn() -> Vec<crate::PathSegment> + Sync),
}

impl ResolveInfo<'_> {
    /// Where in the response this field's value goes, e.g. `posts_connection`,
    /// `nodes`, `3`, `author` (graphql-go's `ResolveInfo.Path`). Built when
    /// asked for, so resolvers that never look pay nothing.
    pub fn path(&self) -> Vec<crate::PathSegment> {
        (self.path)()
    }

    pub fn fragment(&self, name: &str) -> Option<&Arc<ast::FragmentDefinition>> {
        self.document.definitions.iter().find_map(|d| match d {
            ast::Definition::Fragment(f) if &*f.name.value == name => Some(f),
            _ => None,
        })
    }

    /// The fields of a selection set, following inline fragments and
    /// fragment spreads. @skip/@include are not applied (a skipped field is
    /// only over-fetched, never wrong).
    /// Every fragment is followed once, and without recursion: a document may
    /// chain any number of them, or spread the next one twice at each step.
    pub fn flatten<'s>(&'s self, set: Option<&'s ast::SelectionSet>) -> Vec<&'s Arc<ast::Field>> {
        let mut out = Vec::new();
        // Indexed at the first spread: a search per spread would make a long
        // chain quadratic.
        let mut fragments: Option<HashMap<&str, &Arc<ast::FragmentDefinition>>> = None;
        let mut stack: Vec<_> = set.iter().map(|s| s.selections.iter()).collect();
        while let Some(selections) = stack.last_mut() {
            match selections.next() {
                None => {
                    stack.pop();
                }
                Some(ast::Selection::Field(f)) => out.push(f),
                Some(ast::Selection::InlineFragment(i)) => stack.push(i.selection_set.selections.iter()),
                Some(ast::Selection::FragmentSpread(s)) => {
                    let unfollowed = fragments.get_or_insert_with(|| {
                        let definitions = self.document.definitions.iter().filter_map(|d| match d {
                            ast::Definition::Fragment(f) => Some((&*f.name.value, f)),
                            _ => None,
                        });
                        definitions.collect()
                    });
                    if let Some(f) = unfollowed.remove(&*s.name.value) {
                        stack.push(f.selection_set.selections.iter());
                    }
                }
            }
        }
        out
    }

    /// The fields selected directly below this field.
    pub fn selected(&self) -> Vec<&Arc<ast::Field>> {
        self.field_nodes.iter().flat_map(|n| self.flatten(n.selection_set.as_deref())).collect()
    }
}
