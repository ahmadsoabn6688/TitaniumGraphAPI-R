//! The extension points: mutation lifecycle hooks, custom root fields and
//! computed fields on table types. `gqlgate::register` re-exports them for
//! the files in `hooks/`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use futures::future::BoxFuture;
use gqlgate_db::{Db, Tx};
use gqlgate_graphql::{Args, ExecContext, FieldDef, FieldError, Map, Row, TypeDef, TypeRef, Value};

/// A write operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MutationOp {
    Insert,
    Update,
    Delete,
}

impl MutationOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}
impl fmt::Display for MutationOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One write, as passed to lifecycle hooks. Hooks may inspect it, run side
/// effects, or abort the operation by returning an error.
pub struct MutationEvent<'a> {
    pub op: MutationOp,
    /// SQL table name.
    pub table: &'a str,
    /// The caller's resolved role.
    pub role: &'a str,
    /// The caller's verified JWT claims.
    pub claims: &'a Map,
    /// The affected data, keyed by SQL column name: for insert, the objects
    /// to be written (presets applied); for update, one map of the SET
    /// columns; for delete, empty.
    pub values: &'a [Map],
    /// Rows written. Only meaningful in "after" hooks (0 in "before" hooks).
    pub affected: u64,
    /// The transaction the mutation runs in, to read or write within the
    /// same atomic unit. The gateway commits it; return an error to roll
    /// back.
    pub tx: &'a Tx,
    /// The request context (e.g. to reach the gate).
    pub ctx: &'a ExecContext,
}

/// A lifecycle hook. Any `async fn(&MutationEvent<'_>) -> Result<(),
/// FieldError>` can be registered through [`hook_fn`].
pub trait MutationHook: Send + Sync {
    fn run<'a>(&'a self, ev: &'a MutationEvent<'a>) -> BoxFuture<'a, Result<(), FieldError>>;
}

struct FnHook<F>(F);
impl<F> MutationHook for FnHook<F>
where
    F: for<'a> Fn(&'a MutationEvent<'a>) -> BoxFuture<'a, Result<(), FieldError>> + Send + Sync,
{
    fn run<'a>(&'a self, ev: &'a MutationEvent<'a>) -> BoxFuture<'a, Result<(), FieldError>> {
        (self.0)(ev)
    }
}

/// Wraps a closure returning a boxed future: `hook_fn(|ev| Box::pin(async
/// move { .. }))`.
pub fn hook_fn<F>(f: F) -> Arc<dyn MutationHook>
where
    F: for<'a> Fn(&'a MutationEvent<'a>) -> BoxFuture<'a, Result<(), FieldError>> + Send + Sync + 'static,
{
    Arc::new(FnHook(f))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Query,
    Mutation,
}

impl Operation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Mutation => "mutation",
        }
    }
}

/// A developer-provided root field: the extension point for custom
/// signup/signin/business logic.
#[derive(Clone, Debug)]
pub struct CustomField {
    pub name: String,
    pub operation: Operation,
    /// The roles whose schema gets the field; empty = all.
    pub allowed_roles: Vec<String>,
    pub field: FieldDef,
    /// Definitions of the types the field uses that are neither built-in nor
    /// generated (an object it returns, an input object it takes).
    pub types: Vec<TypeDef>,
}

/// A computed field on a generated table type (e.g. users.avatar_url). It
/// appears wherever the type does, for every role in `allowed_roles` that
/// can read the table and every column in `requires`.
#[derive(Clone)]
pub struct ObjectField {
    /// SQL name of the table or view whose type gets the field.
    pub table: String,
    /// GraphQL field name.
    pub name: String,
    /// The roles that see the field; empty = all.
    pub allowed_roles: Vec<String>,
    /// SQL columns of the parent row the resolver reads.
    pub requires: Vec<String>,
    pub ty: TypeRef,
    pub args: Args,
    pub description: String,
    pub deprecation_reason: String,
    /// Definitions of custom types `ty`/`args` use (see [`CustomField`]).
    pub types: Vec<TypeDef>,
    pub resolver: ObjectFieldResolver,
}

pub type RowObjectFieldFn =
    Arc<dyn Fn(ObjectFieldParams) -> BoxFuture<'static, Result<Value, FieldError>> + Send + Sync>;
pub type BatchObjectFieldFn =
    Arc<dyn Fn(Vec<ObjectFieldParams>) -> BoxFuture<'static, Result<Vec<Value>, FieldError>> + Send + Sync>;

#[derive(Clone)]
pub enum ObjectFieldResolver {
    /// Runs once per parent row.
    Row(RowObjectFieldFn),
    /// Runs once per wave of parent rows and returns one result per params
    /// entry, in order. Use it whenever the field does I/O.
    Batch(BatchObjectFieldFn),
}

/// The input of an object field resolver for one parent row.
#[derive(Clone)]
pub struct ObjectFieldParams {
    /// Exactly the `requires` columns of the parent row, by SQL name.
    pub row: Row,
    pub args: Arc<Map>,
    pub role: Arc<str>,
    pub claims: Arc<Map>,
    /// The gateway's own pool: NOT subject to RBAC.
    pub db: Db,
    pub ctx: ExecContext,
}

pub(crate) fn allows(roles: &[String], role: &str) -> bool {
    roles.is_empty() || roles.iter().any(|r| r == role)
}

type HookMap = BTreeMap<(String, MutationOp), Vec<Arc<dyn MutationHook>>>;

/// The resolved extension points handed to the schema builder.
#[derive(Clone, Default)]
pub struct Hooks {
    /// Keyed by (SQL table or "*", op).
    pub before: HookMap,
    pub after: HookMap,
    pub fields: Vec<CustomField>,
    pub object_fields: Vec<ObjectField>,
}

impl Hooks {
    pub(crate) async fn run_before(&self, ev: &MutationEvent<'_>) -> Result<(), FieldError> {
        run(&self.before, ev).await
    }
    pub(crate) async fn run_after(&self, ev: &MutationEvent<'_>) -> Result<(), FieldError> {
        run(&self.after, ev).await
    }
    pub(crate) fn has_any(&self, table: &str, op: MutationOp) -> bool {
        [&self.before, &self.after]
            .iter()
            .any(|m| ["*", table].iter().any(|t| m.contains_key(&(t.to_string(), op))))
    }
    /// The names of every type the custom and object fields bring along, so
    /// generated type names can stay clear of them.
    pub(crate) fn custom_type_names(&self) -> BTreeSet<Arc<str>> {
        let fields = self.fields.iter().flat_map(|f| {
            let args = f.field.args.values().map(|a| a.ty.base());
            f.types.iter().map(TypeDef::name).chain([f.field.ty.base()]).chain(args)
        });
        let objects = self.object_fields.iter().flat_map(|f| {
            f.types.iter().map(TypeDef::name).chain([f.ty.base()]).chain(f.args.values().map(|a| a.ty.base()))
        });
        fields.chain(objects).cloned().collect()
    }
}

/// The wildcard's hooks run first, then the table's.
async fn run(set: &HookMap, ev: &MutationEvent<'_>) -> Result<(), FieldError> {
    for table in ["*", ev.table] {
        for h in set.get(&(table.to_string(), ev.op)).into_iter().flatten() {
            h.run(ev).await?;
        }
    }
    Ok(())
}
