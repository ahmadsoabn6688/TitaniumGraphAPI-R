//! Object fields: computed fields hooks attach to generated table object
//! types (e.g. users.avatar_url). One appears wherever the type does
//! (connection nodes, _by_pk, relationships, mutation `returning`) for every
//! role that may see it. Its resolver gets the columns it requires, its own
//! arguments, the caller's role and claims and the database handle.

use std::collections::{BTreeMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::FutureExt;
use gqlgate_config::{Config, quote, valid_graphql_name};
use gqlgate_db::Db;
use gqlgate_graphql::{
    ExecContext, FieldDef, FieldError, Map, ResolveParams, Resolved, Resolver, Row, RowShape, Value,
};
use gqlgate_rbac::Identity;

use crate::errors::{hook_error, internal_error};
use crate::hooks::{ObjectField, ObjectFieldParams, ObjectFieldResolver, allows};
use crate::loader::{FieldBatcher, LoaderSet, args_signature, loader_key};
use crate::relations::Tables;
use crate::runtime::{RoleView, Shared, identity};

fn label(f: &ObjectField) -> String {
    format!("object field {}.{}", f.table, f.name)
}

/// Checks object field registrations that need no database: names, types,
/// roles and duplicates. Tables and columns are checked when the schema is
/// built.
pub fn validate_object_fields(cfg: &Config, defs: &[ObjectField]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for f in defs {
        let at = label(f);
        if f.table.is_empty() || !valid_graphql_name(&f.name) {
            return Err(format!("{at}: needs a Table and a valid GraphQL Name"));
        }
        if f.ty.base().is_empty() {
            return Err(format!("{at}: Type is required"));
        }
        if !seen.insert((&f.table, &f.name)) {
            return Err(format!("{at}: registered twice"));
        }
        if let Some(r) = f.allowed_roles.iter().find(|r| !cfg.roles.contains_key(*r)) {
            return Err(format!("{at} allows role {}, which is not defined under roles:", quote(r)));
        }
    }
    Ok(())
}

/// Picks, per select-able table, the object fields the role sees, and rejects
/// ones whose columns don't exist or whose name collides with a generated
/// field of the type.
pub(crate) fn resolve_object_fields(
    shared: &Shared,
    role: &str,
    tables: &Tables,
) -> Result<BTreeMap<Arc<str>, Vec<Arc<ObjectField>>>, String> {
    let mut out: BTreeMap<Arc<str>, Vec<Arc<ObjectField>>> = BTreeMap::new();
    for f in &shared.hooks.object_fields {
        let Some(t) = shared.catalog.table(&f.table) else {
            // The hooks/ directory is compiled into every deployment; a field
            // for a table this schema does not expose is skipped, not fatal.
            // Said once per build, not once per role.
            if shared.cfg.roles.keys().next().is_some_and(|first| first == role) {
                tracing::warn!(table = f.table, field = f.name, "object field skipped: table is not exposed");
            }
            continue;
        };
        let at = label(f);
        if let Some(c) = f.requires.iter().find(|c| !t.has_column(c)) {
            return Err(format!("{at} requires column {}, which table {} does not have", quote(c), quote(&f.table)));
        }
        let view = tables.get(&t.name).filter(|ti| ti.access.select.is_some() && allows(&f.allowed_roles, role));
        let Some(ti) = view else { continue };
        if !ti.readable(&f.requires) {
            if !f.allowed_roles.is_empty() {
                tracing::warn!(
                    role,
                    table = f.table,
                    field = f.name,
                    "object field left out for a role that cannot read the columns it requires"
                );
            }
            continue;
        }
        if let Some(c) = ti.field_to_col.get(f.name.as_str()) {
            return Err(format!("{at} collides with the field of column {}", quote(&c.name)));
        }
        for rel in &ti.rels {
            let what = if *rel.name == *f.name {
                "relationship"
            } else if !rel.outgoing && *rel.agg_name == *f.name {
                "nested aggregate"
            } else {
                continue;
            };
            return Err(format!("{at} collides with the {what} field of the same name for role {}", quote(role)));
        }
        out.entry(t.name.clone()).or_default().push(Arc::new(f.clone()));
    }
    Ok(out)
}

/// The GraphQL field of one object field.
pub(crate) fn object_hook_field(rv: &Arc<RoleView>, f: &Arc<ObjectField>) -> FieldDef {
    let hook = Arc::new(Hook {
        rv: rv.clone(),
        field: f.clone(),
        shape: RowShape::new(f.requires.iter().map(String::as_str)),
    });
    let resolver = Resolver::new(move |p| hook.resolve(&p).unwrap_or_else(Resolved::err));
    FieldDef { args: f.args.clone(), ..FieldDef::new(f.ty.clone(), resolver) }
        .describe(f.description.clone())
        .deprecate(f.deprecation_reason.clone())
}

struct Hook {
    rv: Arc<RoleView>,
    field: Arc<ObjectField>,
    /// The `requires` columns.
    shape: Arc<RowShape>,
}

impl Hook {
    fn resolve(self: &Arc<Self>, p: &ResolveParams<'_>) -> Result<Resolved, FieldError> {
        let id = identity(p.ctx)?;
        let row = self.row(p.source)?;
        let (hook, ctx, args) = (self.clone(), p.ctx.clone(), p.args.clone());
        Ok(match &self.field.resolver {
            ObjectFieldResolver::Row(run) => {
                let run = run.clone();
                Resolved::defer(async move {
                    let db = hook.rv.db()?.clone();
                    // Bounded like every other read of the request.
                    let _permit = ctx.io_permit().await;
                    let params = params(row, &args, &id, &db, &ctx);
                    hook.guard(async move { run(params).await }).await
                })
            }
            ObjectFieldResolver::Batch(run) => {
                let run = run.clone();
                let key =
                    loader_key("field", &format!("{}.{}", self.field.table, self.field.name), &args_signature(&args));
                let batcher = ctx.scoped::<LoaderSet>().get_or_create(key, || FieldBatcher::new(label(&self.field)));
                let ticket = batcher.add(row);
                Resolved::defer(async move {
                    let db = hook.rv.db()?.clone();
                    let batch = |rows: Vec<Row>| {
                        let ps = rows.into_iter().map(|row| params(row, &args, &id, &db, &ctx)).collect();
                        hook.guard(async move { run(ps).await })
                    };
                    batcher.get(&ctx, ticket, batch).await
                })
            }
        })
    }

    /// The `requires` columns of the parent row.
    fn row(&self, source: &Value) -> Result<Row, FieldError> {
        let col = |c: &Arc<str>| match source {
            Value::Row(row) => row
                .get(c)
                .cloned()
                .ok_or_else(|| internal_error(format!("internal error: column {} was not read", quote(c)))),
            source => Ok(source.key(c).clone()),
        };
        Ok(Row::new(self.shape.clone(), self.shape.names().iter().map(col).collect::<Result<_, _>>()?))
    }

    /// Runs hook code, turning a panic into a field error (its text goes to
    /// the log only).
    async fn guard<T>(&self, run: impl Future<Output = Result<T, FieldError>>) -> Result<T, FieldError> {
        let done = AssertUnwindSafe(run).catch_unwind().await;
        done.map(|result| result.map_err(hook_error)).unwrap_or_else(|panic| {
            let text = panic
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            let at = label(&self.field);
            tracing::error!(field = at, panic = text, "object field resolver panicked");
            Err(internal_error(format!("{at}: internal error")))
        })
    }
}

fn params(row: Row, args: &Arc<Map>, id: &Identity, db: &Db, ctx: &ExecContext) -> ObjectFieldParams {
    ObjectFieldParams {
        row,
        args: args.clone(),
        role: id.role.clone(),
        claims: id.claims.clone(),
        db: db.clone(),
        ctx: ctx.clone(),
    }
}
