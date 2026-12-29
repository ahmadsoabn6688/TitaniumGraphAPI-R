//! Builds one executable GraphQL schema per role.
//!
//! Phase 1 computes the role's immutable [`RoleView`] (table views, filter
//! surface, relationships, native queries, object fields) and runs every
//! startup check against the database. Phase 2 creates the GraphQL types and
//! root fields, whose resolvers capture that view.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gqlgate_catalog::{Catalog, Table};
use gqlgate_config::{self as config, Config, MUTATION_RESPONSE_SHARED, ROOT_FIELD_KINDS, quote};
use gqlgate_db::{Db, DbError};
use gqlgate_graphql::{
    Cost, EnumDef, EnumValueDef, FieldDef, Fields, InputObjectDef, InputValueDef, InterfaceDef, ObjectDef, Resolved,
    Resolver, Schema, SchemaDef, TypeDef, TypeRef, Value,
};
use gqlgate_rbac::{Access, Filter, OpAccess, TableAccess};

use crate::aggregate::{aggregate_field, aggregate_types, count_scalar, rel_aggregate_field};
use crate::errors::hook_error;
use crate::filter::{
    FilterChecks, bool_exp_types, check_query, compile_custom_ops, resolve_filter_ops, validate_custom_ops,
    validate_role_filter,
};
use crate::hooks::{Hooks, Operation, allows};
use crate::model::{CatalogModel, MUTATION_ROOT_KINDS, TableModel, build_model};
use crate::mutation_fields::{MUTATION_RESPONSE, affected_rows_field, mutation_fields, shared_response};
use crate::names::{UniqueNames, reserve_names};
use crate::objectfield::{object_hook_field, resolve_object_fields};
use crate::relations::{Tables, always_columns, incoming_join_columns, resolve_relations};
use crate::runtime::{NativeInfo, Projection, RoleView, Shared, TableInfo, identity};
use crate::scalars::{custom_scalars, scalar_for, type_of};
use crate::sql::quote_ident;
use crate::subscription::subscription_fields;
use crate::{jsontyped, loader, native, read, vector};

/// Everything needed to build the per-role schemas.
#[derive(Clone)]
pub struct Options {
    /// None skips every check that needs a database, and the built schemas
    /// can only be inspected (tests).
    pub db: Option<Db>,
    pub catalog: Arc<Catalog>,
    pub config: Arc<Config>,
    pub hooks: Arc<Hooks>,
}

/// The result of building every role's schema.
#[derive(Clone, Debug, Default)]
pub struct Built {
    pub schemas: BTreeMap<Arc<str>, Schema>,
    /// Role -> subscription root field -> polling interval (only roles with a
    /// Subscription root appear).
    pub poll_intervals: BTreeMap<Arc<str>, PollIntervals>,
}

pub(crate) type PollIntervals = BTreeMap<Arc<str>, Duration>;

/// One role's schema together with the view its resolvers work on.
pub(crate) struct BuiltRole {
    /// Read by the unit tests, which inspect what each role was given.
    #[cfg_attr(not(test), expect(dead_code))]
    pub view: Arc<RoleView>,
    pub schema: Schema,
    pub poll_intervals: PollIntervals,
}

/// Builds one GraphQL schema per configured role, plus the polling intervals
/// of their subscription fields.
pub async fn build(opt: Options) -> Result<Built, String> {
    let mut out = Built::default();
    for (role, b) in build_roles(opt).await? {
        out.schemas.insert(role.clone(), b.schema);
        if !b.poll_intervals.is_empty() {
            out.poll_intervals.insert(role, b.poll_intervals);
        }
    }
    Ok(out)
}

/// [`build`], keeping the role views.
pub(crate) async fn build_roles(opt: Options) -> Result<BTreeMap<Arc<str>, BuiltRole>, String> {
    let shared = Arc::new(build_shared(opt).await?);
    let mut checks = FilterChecks::default();
    let mut out = BTreeMap::new();
    for (name, role) in &shared.cfg.roles {
        let role = role.clone().unwrap_or_default();
        let access = gqlgate_rbac::resolve(name, &role, &shared.catalog)?;
        let built = build_role(&shared, name, &access, &mut checks)
            .await
            .map_err(|e| format!("building schema for role {}: {e}", quote(name)))?;
        out.insert(name.as_str().into(), built);
    }
    Ok(out)
}

/// Runs the role-independent checks (name collisions, custom operator
/// compilation and database dry run) and returns the state every role shares.
async fn build_shared(opt: Options) -> Result<Shared, String> {
    let Options { db, catalog, config, hooks } = opt;
    let mut model = build_model(&catalog, Some(&config))?;
    native::build_natives(db.as_ref(), &config, &mut model).await?;
    let mut names = reserve_names(&catalog, &model)?;
    let custom_types = hooks.custom_type_names();
    check_custom_types(&model, &custom_types)?;
    let renamed = names.avoid_types(&catalog, &model, &custom_types);
    for field in &names.skipped {
        tracing::warn!(field, "generated field left out: name collision");
    }
    for ty in &renamed {
        tracing::warn!("type" = ty, "mutation response type renamed: a custom field's type already has the name");
    }

    let timeout = match u64::try_from(config.database.query_timeout_seconds) {
        Ok(secs) if secs > 0 => Duration::from_secs(secs),
        _ => Duration::from_secs(30),
    };
    let custom_ops = compile_custom_ops(&config.schema_gen.custom_operators)?;
    let ci_collations = match &db {
        Some(db) => {
            validate_custom_ops(db, &custom_ops, timeout).await?;
            probe_ci_collations(db, timeout).await?
        }
        None => true, // assume the default (new) framework
    };
    let (custom_ops, custom_order) = custom_ops;
    Ok(Shared { db, cfg: config, catalog, hooks, model, names, custom_ops, custom_order, timeout, ci_collations })
}

/// Rejects a declared JSON shape or native query whose type name the custom
/// or object fields of the hooks bring along.
fn check_custom_types(model: &CatalogModel, custom: &BTreeSet<Arc<str>>) -> Result<(), String> {
    const TAKEN: &str = "a custom or object field registered in hooks/ already uses the type name";
    if let Some(n) = model.json_types.keys().find(|n| custom.contains(*n)) {
        return Err(format!("json_types.{n}: {TAKEN} {}", quote(n)));
    }
    for n in &model.native_order {
        let Some(nm) = model.natives.get(n) else { continue };
        let ty = &nm.tm.type_name;
        let names = [ty.to_string(), format!("{ty}_bool_exp"), nm.args_type.to_string(), nm.conn_type.to_string()];
        if let Some(taken) = names.iter().find(|t| custom.contains(t.as_str())) {
            return Err(format!("native_queries.{n}: {TAKEN} {}", quote(taken)));
        }
    }
    Ok(())
}

/// Reports whether *_ci collations are case-insensitive on this cluster,
/// which decides how the case-insensitive string operators are rendered. TiDB
/// clusters bootstrapped with new_collations_enabled_on_first_bootstrap =
/// false (e.g. upgraded from before v4.0) compare every collation as binary.
/// The behavioural check needs no privileges, unlike reading mysql.tidb.
async fn probe_ci_collations(db: &Db, timeout: Duration) -> Result<bool, String> {
    const PROBE: &str = "SELECT _utf8mb4'A' COLLATE utf8mb4_general_ci LIKE _utf8mb4'a'";
    let rows = tokio::time::timeout(timeout, db.query(PROBE, &[]))
        .await
        .unwrap_or_else(|_| Err(DbError::Other("context deadline exceeded".into())))
        .map_err(|e| format!("checking collation support: {e}"))?;
    Ok(rows.rows.first().and_then(|r| r.first()) == Some(&Value::Int(1)))
}

impl TableInfo {
    /// The view of a table (or a native query's result) under `access`, before
    /// its filter surface and relationships are resolved.
    pub fn new(model: Arc<TableModel>, access: TableAccess) -> Self {
        let table = model.table.clone();
        let fields = || table.columns.iter().map(|c| (model.field_of(&c.name), c));
        Self {
            type_name: model.type_name.clone(),
            field_to_col: fields().map(|(f, c)| (f, c.clone())).collect(),
            col_to_field: fields().map(|(f, c)| (c.name.clone(), f)).collect(),
            filter_ops: BTreeMap::new(),
            rels: Vec::new(),
            filter_rels: BTreeMap::new(),
            select_filter_ok: false,
            native: model.native,
            all: Projection::new(access.select.as_ref().map(|s| s.columns.clone()).unwrap_or_default()),
            always: BTreeSet::new(),
            table,
            model,
            access,
        }
    }
}

/// Phase 1: the role's view of the catalog.
async fn role_view(
    shared: &Arc<Shared>,
    role: &str,
    access: &Access,
    checks: &mut FilterChecks,
) -> Result<RoleView, String> {
    let model = &shared.model;
    // Every table the role can touch at all.
    let mut tables = Tables::new();
    for tn in &shared.catalog.table_order {
        let (Some(ta), Some(tm)) = (access.table(tn), model.tables.get(tn)) else { continue };
        let mut ti = TableInfo::new(tm.clone(), ta.clone());
        validate_write_checks(shared, role, &mut ti, checks).await?;
        tables.insert(tn.clone(), Arc::new(ti));
    }
    // Filter surface: per-column operator sets, verified row filters, then
    // the relationships (which look at the surface of their target).
    let selectable: Vec<Arc<str>> = shared
        .catalog
        .table_order
        .iter()
        .filter(|tn| tables.get(*tn).is_some_and(|t| t.access.select.is_some()))
        .cloned()
        .collect();
    for tn in &selectable {
        let Some(ti) = tables.get_mut(tn).map(Arc::make_mut) else { continue };
        resolve_filter_ops(shared, ti)?;
        if model.related.contains(tn) {
            ti.select_filter_ok = validate_role_filter(shared, role, ti, checks).await?;
        }
    }
    for tn in &selectable {
        let Some(mut ti) = tables.get(tn).map(|t| (**t).clone()) else { continue };
        resolve_relations(role, &tables, &mut ti)?;
        tables.insert(tn.clone(), Arc::new(ti));
    }
    let mut natives = native::resolve_natives(shared, role, &tables, checks).await?;
    let object_fields = resolve_object_fields(shared, role, &tables)?;

    // What every read must fetch is known once all relationships are.
    let views = tables.values().map(|t| &**t).chain(natives.values().map(|n| &*n.ti));
    let incoming = incoming_join_columns(views);
    for (tn, ti) in &mut tables {
        let always = always_columns(ti, incoming.get(tn));
        Arc::make_mut(ti).always = always;
    }
    for ni in natives.values_mut() {
        let always = always_columns(&ni.ti, None);
        Arc::make_mut(&mut ni.ti).always = always;
    }
    Ok(RoleView {
        shared: shared.clone(),
        role: role.into(),
        tables,
        natives: natives.into_iter().map(|(n, ni): (_, NativeInfo)| (n, Arc::new(ni))).collect(),
        object_fields,
        projections: Default::default(),
    })
}

// --- write checks ----------------------------------------------------------

/// Verifies a table's insert/update checks for the role at build time: the
/// table needs a primary key (the written rows are found again by it), and
/// with a database the check is dry-run against the table, so a typo fails
/// startup (or a hot reload) instead of every write.
///
/// An insert check that comes from a legacy insert.filter is the exception:
/// earlier versions accepted and ignored it, so a config that booted then
/// must still boot. Where it cannot be enforced (no primary key, or the dry
/// run fails, e.g. a "*" rule naming a column this table lacks) it is skipped
/// for this table with a warning, as it was before.
async fn validate_write_checks(
    shared: &Shared,
    role: &str,
    ti: &mut TableInfo,
    checks: &mut FilterChecks,
) -> Result<(), String> {
    let table = ti.table.clone();
    for (op, access) in [("insert", ti.access.insert.clone()), ("update", ti.access.update.clone())] {
        let Some(oa) = access else { continue };
        let Some(check) = &oa.check else { continue };
        let verified = verify_write_check(shared, &table, op, check, checks).await;
        if !oa.check_from_filter {
            verified?;
            continue;
        }
        match verified.and_then(|()| legacy_insert_key_known(&table, &oa)) {
            Ok(()) => tracing::warn!(
                role,
                table = &*table.name,
                "insert.filter is enforced as the insert check; rename it to check"
            ),
            Err(reason) => {
                tracing::warn!(
                    role,
                    table = &*table.name,
                    reason,
                    "insert.filter cannot be enforced on this table and is ignored, as before; replace it with a \
                     check that fits the table"
                );
                let unchecked = OpAccess { check: None, check_from_filter: false, ..(*oa).clone() };
                ti.access.insert = Some(Arc::new(unchecked));
            }
        }
    }
    Ok(())
}

/// Checks that one write check can be enforced on its table: the table has a
/// primary key and (with a database) the check runs.
async fn verify_write_check(
    shared: &Shared,
    table: &Table,
    op: &str,
    check: &Filter,
    checks: &mut FilterChecks,
) -> Result<(), String> {
    let name = quote(&table.name);
    if table.primary_key.is_empty() {
        return Err(format!("table {name}: the {op} check needs a primary key to find the written rows"));
    }
    let Some(db) = &shared.db else { return Ok(()) };
    let sql = check.validation_sql();
    let key = format!("check\0{}\0{sql}", table.name);
    if let Some(done) = checks.0.get(&key) {
        return done.clone();
    }
    let q = format!(
        "SELECT 1 FROM {}.{} WHERE ({sql}) IS NOT TRUE LIMIT 0",
        quote_ident(&shared.catalog.schema_name),
        quote_ident(&table.name)
    );
    let result = check_query(db, shared.timeout, &q, &[])
        .await
        .map_err(|e| format!("table {name}: verifying the {op} check: {e}"));
    checks.0.insert(key, result.clone());
    result
}

/// Reports why a legacy insert.filter (enforced as the insert check) could
/// block inserts that worked before it was enforced: the check finds each
/// inserted row again by its primary key, so that key must always be known
/// after the INSERT. It is when every key column is AUTO_INCREMENT /
/// AUTO_RANDOM (LAST_INSERT_ID), preset, or writable by the role with no
/// column default (so every insert must supply it). A key column a default or
/// generation fills, or that the role cannot write, may be unknown, and the
/// check would then refuse the insert outright.
fn legacy_insert_key_known(t: &Table, oa: &OpAccess) -> Result<(), String> {
    for name in &t.primary_key {
        let q = quote(name);
        let Some(c) = t.column(name) else {
            return Err(format!("primary key column {q} is unknown"));
        };
        if c.auto_increment || c.auto_random || oa.presets.iter().any(|p| p.column.name == *name) {
            continue;
        }
        if c.generated {
            return Err(format!("primary key column {q} is generated"));
        }
        if !oa.column_set.contains(name) {
            return Err(format!(
                "primary key column {q} is not writable by the role, so an inserted row's key may be unknown"
            ));
        }
        if c.has_default {
            return Err(format!(
                "primary key column {q} is filled by a column default, so an inserted row's key may be unknown"
            ));
        }
    }
    Ok(())
}

// --- schema ----------------------------------------------------------------

/// Generated root fields a custom field of the same name may replace, with
/// their operation: the unique-key and default list fields, which are newer
/// than any custom field that might use the name.
pub(crate) type OptionalFields = HashSet<(&'static str, Arc<str>)>;

async fn build_role(
    shared: &Arc<Shared>,
    role: &str,
    access: &Access,
    checks: &mut FilterChecks,
) -> Result<BuiltRole, String> {
    let rv = Arc::new(role_view(shared, role, access, checks).await?);
    let mut def = SchemaDef { query: "Query".into(), ..Default::default() };
    add_types(&rv, &mut def)?;

    let mut optional = OptionalFields::new();
    let mut query = Fields::new();
    let mut mutation = Fields::new();
    let role_field = Resolver::new(|p| identity(p.ctx).map(|id| Value::Str(id.role.clone())).into());
    query.insert(
        "_role".into(),
        FieldDef::new(TypeRef::named("String").non_null(), role_field)
            .describe("The role this request was authorized as."),
    );
    for ti in rv.tables_in_order() {
        if ti.access.select.is_some() {
            add_query_fields(&rv, ti, &mut query, &mut optional);
        }
        mutation_fields(&rv, ti, &mut def, &mut mutation, &mut optional);
    }
    // Each generated mutation is a statement of its own, whatever it returns.
    for field in mutation.values_mut() {
        field.cost = Cost::Read;
    }
    query.extend(native::native_fields(&rv));
    apply_root_docs(&rv, &mut query, &mut mutation);
    // Live-query copies of the subscribable read fields, taken before a
    // custom field can replace a generated one of the same name.
    let (subscription, poll_intervals) = subscription_fields(&rv, &query);

    // Developer-provided custom fields (e.g. a signup mutation) visible to
    // this role.
    add_custom_fields(&rv, &mut query, Operation::Query, &optional)?;
    add_custom_fields(&rv, &mut mutation, Operation::Mutation, &optional)?;

    let mut roots = vec![("Query", query)];
    if !mutation.is_empty() {
        def.mutation = Some("Mutation".into());
        roots.push(("Mutation", mutation));
    }
    if !subscription.is_empty() {
        // Subscription is not a reserved type name (configs from before
        // subscriptions may use it), so a clash only fails the roles that
        // actually subscribe.
        if let Some(owner) = shared.names.types.get("Subscription") {
            return Err(format!(
                "the type name Subscription (the subscription root) is taken by {owner}; rename it with \
                 tables.<table>.type_name"
            ));
        }
        def.subscription = Some("Subscription".into());
        roots.push(("Subscription", subscription));
    }
    for (name, fields) in roots {
        def.add(TypeDef::Object(ObjectDef { name: name.into(), fields, ..Default::default() }));
    }
    add_custom_types(&rv, &mut def)?;
    Ok(BuiltRole { schema: Schema::new(def)?, view: rv, poll_intervals })
}

impl RoleView {
    /// The role's table views in catalog order.
    pub fn tables_in_order(&self) -> impl Iterator<Item = &Arc<TableInfo>> {
        self.shared.catalog.table_order.iter().filter_map(|tn| self.tables.get(tn))
    }
    /// The role's native query views in name order.
    pub fn natives_in_order(&self) -> impl Iterator<Item = &Arc<NativeInfo>> {
        self.shared.model.native_order.iter().filter_map(|n| self.natives.get(n))
    }
}

/// Adds every generated type but the roots and the mutation types. The ones
/// no field ends up using are dropped by `Schema::new`.
fn add_types(rv: &Arc<RoleView>, def: &mut SchemaDef) -> Result<(), String> {
    let count = count_scalar(&rv.shared.cfg);
    custom_scalars().for_each(|t| def.add(t));
    def.add(TypeDef::Object(read::page_info_type()));
    def.add(order_by_enum());
    vector::types(rv).into_iter().for_each(|t| def.add(t));
    jsontyped::types(rv).into_iter().for_each(|t| def.add(t));
    def.add(if rv.shared.cfg.schema_gen.mutation_response == MUTATION_RESPONSE_SHARED {
        shared_response(count.clone())
    } else {
        TypeDef::Interface(InterfaceDef {
            name: MUTATION_RESPONSE.into(),
            description: Some(
                "The result of a bulk insert/update/delete; implemented by each <table>_mutation_response.".into(),
            ),
            fields: Fields::from_iter([affected_rows_field(count.clone(), "")]),
            // No field returns the interface itself; resolution is never needed.
            resolve_type: Some(Arc::new(|_| None)),
        })
    });

    // Types for select-able tables (mutation-only tables get none).
    for ti in rv.tables_in_order().filter(|ti| ti.access.select.is_some()) {
        def.add(TypeDef::Object(object_type(rv, ti)?));
        bool_exp_types(rv, ti)?.into_iter().for_each(|t| def.add(t));
        def.add(order_by_type(ti));
        aggregate_types(rv, ti).into_iter().for_each(|t| def.add(t));
        // Cursor pagination needs a readable key (the PK, or a declared
        // logical key): it gives the pages a stable total order and the
        // cursor a resume point.
        if ti.read_key_exposable() {
            let conn = read::connection_type(ti.connection_name(), &ti.table.name, ti.object_type(), count.clone());
            def.add(TypeDef::Object(conn));
        }
    }
    for ni in rv.natives_in_order() {
        def.add(TypeDef::Object(object_type(rv, &ni.ti)?));
        for t in bool_exp_types(rv, &ni.ti).map_err(|e| format!("native query {}: {e}", quote(&ni.ti.table.name)))? {
            def.add(t);
        }
    }
    native::native_types(rv).into_iter().for_each(|t| def.add(t));
    Ok(())
}

fn order_by_enum() -> TypeDef {
    let value = |name: &str, sql: &str| {
        (Arc::from(name), EnumValueDef { value: sql.into(), description: None, deprecation_reason: None })
    };
    TypeDef::Enum(EnumDef {
        name: "order_by".into(),
        description: Some("Sort direction.".into()),
        values: [value("asc", "ASC"), value("desc", "DESC")].into_iter().collect(),
    })
}

fn order_by_type(ti: &TableInfo) -> TypeDef {
    let direction = || InputValueDef::new(TypeRef::named("order_by"));
    let columns = ti.access.select.iter().flat_map(|s| &s.columns);
    TypeDef::InputObject(InputObjectDef {
        name: ti.order_by_name(),
        description: Some("Sort spec; use one column per entry for multi-key ordering.".into()),
        fields: columns.map(|c| (ti.field_of(&c.name), direction())).collect(),
        ..Default::default()
    })
}

/// The output type of one table or native query: its readable columns, the
/// relationships of the role and the hook-provided object fields.
fn object_type(rv: &Arc<RoleView>, ti: &Arc<TableInfo>) -> Result<ObjectDef, String> {
    let model = &rv.shared.model;
    let mut fields = Fields::new();
    for col in ti.access.select.iter().flat_map(|s| &s.columns) {
        let field = ti.field_of(&col.name);
        let def = match ti.model.col_json_type.get(&col.name) {
            Some(shape) => jsontyped::column_field(ti, col, shape),
            None => {
                let scalar = scalar_for(col);
                let ty = type_of(scalar);
                // A `json NOT NULL` column can still hold the JSON literal
                // `null` (a valid document, distinct from SQL NULL). GraphQL
                // cannot return null for a non-null field, and the null would
                // propagate up through the non-null list and blank the whole
                // response, so JSON fields are always nullable.
                let nullable = col.nullable || &*scalar.name == "JSON";
                FieldDef::key(if nullable { ty } else { ty.non_null() }, col.name.clone())
            }
        };
        let deprecated = ti.model.col_deprecated.get(&col.name).cloned().unwrap_or_default();
        fields.insert(field, def.describe(model.column_description(&ti.model, col)).deprecate(deprecated));
    }
    for rel in &ti.rels {
        if rel.outgoing {
            fields.insert(rel.name.clone(), loader::object_rel_field(rv, rel));
        } else {
            fields.insert(rel.name.clone(), loader::array_rel_field(rv, rel));
            fields.insert(rel.agg_name.clone(), rel_aggregate_field(rv, ti, rel));
        }
    }
    if !ti.native {
        for f in rv.object_fields.get(&ti.table.name).into_iter().flatten() {
            // resolve_object_fields already rejected the names of generated
            // fields; a field is never replaced silently.
            if fields.contains_key(f.name.as_str()) {
                return Err(format!(
                    "object field {}.{} collides with a generated field of the same name for role {}",
                    f.table,
                    f.name,
                    quote(&rv.role)
                ));
            }
            fields.insert(f.name.as_str().into(), object_hook_field(rv, f));
        }
    }
    Ok(ObjectDef {
        name: ti.type_name.clone(),
        description: Some(model.table_description(&ti.model, &rv.shared.catalog.schema_name)),
        fields,
        ..Default::default()
    })
}

/// Collection reads are cursor-only (keyset pagination): `<t>_connection` for
/// pages and `<t>_aggregate` for counts/sum/avg/etc. There is deliberately no
/// offset-paginated list or standalone _count: offset scans don't scale to
/// TiDB's billions-of-rows tables.
fn add_query_fields(rv: &Arc<RoleView>, ti: &Arc<TableInfo>, fields: &mut Fields, optional: &mut OptionalFields) {
    let tn = &ti.table.name;
    fields.insert(ti.model.root_name(config::ROOT_AGGREGATE), aggregate_field(rv, ti));
    fields.extend(vector::vector_fields(rv, ti)); // nearest-neighbor search per vector column
    for (uk, names) in unique_lookups(rv, ti) {
        let Some(name) = &names.query else { continue };
        let desc = format!("One row of {tn} by its unique key {} ({}).", uk.name, uk.columns.join(", "));
        fields.insert(name.clone(), read::by_key_field(rv, ti, &uk.columns).describe(desc));
        optional.insert((Operation::Query.as_str(), name.clone()));
    }
    if !ti.read_key_exposable() {
        // No key the role can page on: a bounded, unordered list instead,
        // unless its default name was taken (startup warning).
        if let Some(name) = rv.shared.names.list_name(tn) {
            fields.insert(name.clone(), read::list_field(rv, ti));
            if !ti.model.list_explicit {
                optional.insert((Operation::Query.as_str(), name.clone()));
            }
        }
        return;
    }
    let key = &ti.model.read_key;
    let desc = if ti.model.logical_key {
        format!("One row of {tn} by its declared key ({}).", key.join(", "))
    } else {
        format!("One row of {tn} by primary key.")
    };
    fields.insert(ti.model.root_name(config::ROOT_BY_PK), read::by_key_field(rv, ti, key).describe(desc));
    fields.insert(ti.model.root_name(config::ROOT_CONNECTION), read::connection_field(rv, ti));
}

/// The table's unique keys the role may address rows by, with their root
/// field names: it must read every key column and be allowed to compare it
/// with _eq in `where` (a lookup is exactly that equality filter), so a
/// lookup never probes a column the role's permissions hide.
pub(crate) fn unique_lookups<'a>(
    rv: &'a RoleView,
    ti: &'a TableInfo,
) -> impl Iterator<Item = (&'a gqlgate_catalog::UniqueKey, &'a UniqueNames)> {
    let names = rv.shared.names.unique.get(&ti.table.name);
    let usable = |cols: &[Arc<str>]| ti.readable(cols) && cols.iter().all(|c| ti.op_allowed(c, "_eq"));
    let keys = ti.table.unique_keys.iter().filter(move |uk| usable(&uk.columns));
    keys.filter_map(move |uk| Some((&**uk, names?.get(&uk.name)?)))
}

/// Gives the generated root fields of every table the description and
/// deprecation the config sets for them. It runs before the custom fields are
/// mounted, so it never touches one of those.
fn apply_root_docs(rv: &RoleView, query: &mut Fields, mutation: &mut Fields) {
    for ti in rv.tables_in_order() {
        for kind in ROOT_FIELD_KINDS {
            let Some(spec) = ti.model.roots.get(kind) else { continue };
            if spec.description.is_empty() && spec.deprecated.is_empty() {
                continue;
            }
            if kind == config::ROOT_LIST && rv.shared.names.list_name(&ti.table.name).is_none() {
                continue; // the default list name belongs to another field
            }
            let ns = if MUTATION_ROOT_KINDS.contains(&kind) { &mut *mutation } else { &mut *query };
            let Some(f) = ns.get_mut(&spec.name) else { continue };
            if !spec.description.is_empty() {
                f.description = Some(spec.description.clone());
            }
            f.deprecation_reason = Some(spec.deprecated.clone()).filter(|d| !d.is_empty());
        }
    }
}

/// Mounts the role's custom fields of one operation onto the root fields,
/// rejecting names that collide with generated fields.
fn add_custom_fields(
    rv: &RoleView,
    fields: &mut Fields,
    operation: Operation,
    optional: &OptionalFields,
) -> Result<(), String> {
    let op = operation.as_str();
    let custom = rv.shared.hooks.fields.iter();
    for cf in custom.filter(|f| f.operation == operation && allows(&f.allowed_roles, &rv.role)) {
        if cf.name.is_empty() {
            return Err(format!("custom {op} field must have a non-empty Name and Field"));
        }
        let name: Arc<str> = cf.name.as_str().into();
        if fields.contains_key(&name) {
            if !optional.contains(&(op, name.clone())) {
                return Err(format!(
                    "custom {op} field {} collides with a generated field for role {}",
                    quote(&name),
                    quote(&rv.role)
                ));
            }
            // A unique-key field is newer than any custom field that may
            // already use its name; the custom field keeps it.
            tracing::warn!(
                role = &*rv.role,
                operation = op,
                field = &*name,
                "custom field replaces the generated unique-key field of the same name"
            );
        }
        fields.insert(name, hook_field(cf.field.clone()));
    }
    Ok(())
}

/// A field from hooks/: its errors without a code of their own get
/// `hook_error`, so every error a client sees has one.
fn hook_field(mut field: FieldDef) -> FieldDef {
    let Resolver::Fn(run) = field.resolver else { return field };
    field.resolver = Resolver::new(move |p| match run(p) {
        Resolved::Ready(result) => Resolved::Ready(result.map_err(hook_error)),
        Resolved::Deferred(result) => Resolved::defer(async move { result.await.map_err(hook_error) }),
    });
    field
}

/// [`hook_field`] for every field of a type from hooks/.
fn hook_type(t: TypeDef) -> TypeDef {
    let hook_fields = |fields: Fields| fields.into_iter().map(|(n, f)| (n, hook_field(f))).collect();
    match t {
        TypeDef::Object(o) => TypeDef::Object(ObjectDef { fields: hook_fields(o.fields), ..o }),
        TypeDef::Interface(i) => TypeDef::Interface(InterfaceDef { fields: hook_fields(i.fields), ..i }),
        t => t,
    }
}

/// Adds the types the role's custom and object fields bring along. One that
/// has the name of a generated type is an error, unless nothing of the role
/// uses the generated one.
fn add_custom_types(rv: &RoleView, def: &mut SchemaDef) -> Result<(), String> {
    let hooks = &rv.shared.hooks;
    let custom = hooks.fields.iter().filter(|f| allows(&f.allowed_roles, &rv.role)).flat_map(|f| &f.types);
    let object = rv.object_fields.values().flatten().flat_map(|f| &f.types);
    let duplicate =
        |name: &str| format!("Schema must contain unique named types but contains multiple types named \"{name}\".");
    let mut seen: HashMap<&Arc<str>, String> = HashMap::new();
    let mut added: Vec<TypeDef> = Vec::new();
    let mut in_use: Option<HashSet<Arc<str>>> = None;
    for t in custom.chain(object) {
        let name = t.name();
        // Several fields may bring the same type along, but not two different
        // types under one name.
        let shape = type_shape(t);
        match seen.get(name) {
            Some(known) if *known == shape => continue,
            Some(_) => return Err(duplicate(name)),
            None => {
                seen.insert(name, shape);
            }
        }
        match (def.types.get(name), t) {
            (Some(TypeDef::Scalar(a)), TypeDef::Scalar(b)) if Arc::ptr_eq(a, b) => {}
            (Some(_), _) if in_use.get_or_insert_with(|| reachable(def)).contains(name) => {
                return Err(duplicate(name));
            }
            _ => {}
        }
        added.push(t.clone());
    }
    for t in added {
        def.add(hook_type(t));
    }
    Ok(())
}

/// What a client can see of a type, as text. Hook fields may share one type
/// (each brings its own copy along), so two definitions of one name are the
/// same type exactly when their shapes are equal; different ones fail the
/// build, as graphql-go does, instead of the second being silently dropped.
/// A scalar carries code (serialize/parse), so only the same definition is
/// the same scalar.
fn type_shape(t: &TypeDef) -> String {
    let fields = |fields: &Fields| -> String {
        let field = |(name, f): (&Arc<str>, &FieldDef)| {
            let args: Vec<String> = f.args.iter().map(|(a, v)| format!("{a}:{}", v.ty)).collect();
            format!("{name}({}):{}", args.join(","), f.ty)
        };
        fields.iter().map(field).collect::<Vec<_>>().join(" ")
    };
    match t {
        TypeDef::Scalar(s) => format!("scalar {:p}", Arc::as_ptr(s)),
        TypeDef::Object(o) => format!("object implements {} {{{}}}", o.interfaces.join(","), fields(&o.fields)),
        TypeDef::Interface(i) => format!("interface {{{}}}", fields(&i.fields)),
        TypeDef::Union(u) => format!("union {}", u.types.join("|")),
        TypeDef::Enum(e) => format!("enum {}", e.values.keys().map(|v| &**v).collect::<Vec<_>>().join(" ")),
        TypeDef::InputObject(i) => {
            let fields: Vec<String> = i.fields.iter().map(|(n, v)| format!("{n}:{}", v.ty)).collect();
            format!("input {{{}}}", fields.join(" "))
        }
    }
}

/// The names of the types the roots of an unfinished schema reach.
fn reachable(def: &SchemaDef) -> HashSet<Arc<str>> {
    let mut seen = HashSet::new();
    let roots = [Some(&def.query), def.mutation.as_ref(), def.subscription.as_ref()];
    let mut stack: Vec<Arc<str>> = roots.into_iter().flatten().cloned().collect();
    while let Some(name) = stack.pop() {
        let Some(t) = def.types.get(&name).filter(|_| !seen.contains(&name)) else { continue };
        let of_fields = |fields: &Fields| -> Vec<Arc<str>> {
            let args = fields.values().flat_map(|f| f.args.values().map(|a| a.ty.base()));
            fields.values().map(|f| f.ty.base()).chain(args).cloned().collect()
        };
        match t {
            TypeDef::Object(o) => {
                stack.extend(o.interfaces.iter().cloned());
                stack.extend(of_fields(&o.fields));
            }
            TypeDef::Interface(i) => stack.extend(of_fields(&i.fields)),
            TypeDef::Union(u) => stack.extend(u.types.iter().cloned()),
            TypeDef::InputObject(i) => stack.extend(i.fields.values().map(|f| f.ty.base().clone())),
            TypeDef::Scalar(_) | TypeDef::Enum(_) => {}
        }
        seen.insert(name);
    }
    seen
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;
    use gqlgate_catalog::Column;
    use gqlgate_rbac::Preset;

    use super::*;
    use crate::hooks::{ObjectField, ObjectFieldResolver};
    use crate::testutil::{Gate, catalog, col, pk};

    /// A legacy insert.filter is only enforced where each inserted row's key
    /// is always known afterwards; otherwise enforcing it would refuse
    /// inserts that worked while it was ignored (e.g. a DEFAULT (UUID()) key
    /// the role cannot even write).
    #[test]
    fn legacy_insert_key_known_cases() {
        const NOT_WRITABLE: &str =
            r#"primary key column "id" is not writable by the role, so an inserted row's key may be unknown"#;
        const DEFAULTED: &str =
            r#"primary key column "id" is filled by a column default, so an inserted row's key may be unknown"#;
        type Case = (&'static str, fn(&mut Column), bool, bool, Option<&'static str>);
        let cases: [Case; 8] = [
            ("auto_increment, not writable", |c| c.auto_increment = true, false, false, None),
            ("auto_random", |c| c.auto_random = true, true, false, None),
            ("writable, no default", |_| {}, true, false, None),
            ("preset over a default", |c| c.has_default = true, false, true, None),
            ("UUID default, not writable", |c| c.has_default = true, false, false, Some(NOT_WRITABLE)),
            ("UUID default, writable", |c| c.has_default = true, true, false, Some(DEFAULTED)),
            ("not writable, no default", |_| {}, false, false, Some(NOT_WRITABLE)),
            ("generated", |c| c.generated = true, false, false, Some(r#"primary key column "id" is generated"#)),
        ];
        for (name, adjust, writable, preset, want) in cases {
            let mut id = pk("id", "varchar(36)");
            adjust(&mut id);
            let t = Table::new("notes", false, vec![id, col("body", "text")]);
            let (id, body) = (t.columns[0].clone(), t.columns[1].clone());
            let mut oa = OpAccess { columns: vec![body], column_set: ["body".into()].into(), ..Default::default() };
            if writable {
                oa.columns.insert(0, id.clone());
                oa.column_set.insert("id".into());
            }
            if preset {
                oa.presets = vec![Preset { column: id, claim_path: String::new(), literal: "x".into() }];
            }
            assert_eq!(legacy_insert_key_known(&t, &oa).err().as_deref(), want, "{name}");
        }
    }

    /// The backstop behind resolve_object_fields: an object field that still
    /// has a generated field's name fails the build instead of replacing it.
    #[tokio::test]
    async fn object_fields_never_replace_generated_fields() {
        let people = Table::new("people", false, vec![pk("id", "bigint"), col("email", "varchar(50)")]);
        let g = Gate::offline(catalog(vec![people]), "roles: {r: {tables: {people: {select: true}}}}\n").await;
        let g = g.unwrap_or_else(|e| panic!("build: {e}"));
        let v = g.view("r");
        let taken = ObjectField {
            table: "people".into(),
            name: "email".into(),
            allowed_roles: vec![],
            requires: vec![],
            ty: TypeRef::named("Int"),
            args: Default::default(),
            description: String::new(),
            deprecation_reason: String::new(),
            types: vec![],
            resolver: ObjectFieldResolver::Row(Arc::new(|_| std::future::ready(Ok(Value::Null)).boxed())),
        };
        let rv = Arc::new(RoleView {
            shared: v.shared.clone(),
            role: v.role.clone(),
            tables: v.tables.clone(),
            natives: v.natives.clone(),
            object_fields: BTreeMap::from([("people".into(), vec![Arc::new(taken)])]),
            projections: Default::default(),
        });
        let err = object_type(&rv, g.table("r", "people")).err();
        assert_eq!(
            err.as_deref(),
            Some(r#"object field people.email collides with a generated field of the same name for role "r""#)
        );
        // Without it the generated field is there.
        let own = object_type(v, g.table("r", "people")).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(own.fields.get("email").map(|f| f.ty.to_string()).as_deref(), Some("String!"));
    }
}
