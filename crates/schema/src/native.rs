//! Native queries (`native_queries:` in the config): read-only SQL statements
//! with :name parameters, exposed as root query fields:
//!
//! ```text
//! <name>(args: <T>_arguments, where: <T>_bool_exp, limit: Int): [<T>!]!
//! <name>_connection(args, where, first, after): <T>_connection!   (with key:)
//! ```
//!
//! Each request renders the statement with "?" per parameter (values bound,
//! never spliced in) and runs it as a derived table:
//!
//! ```text
//! SELECT <readable cols> FROM (<sql>) AS `__gqlgate_nq`
//! WHERE <where> AND <role filter> [AND <key> > <cursor> ORDER BY <key>] LIMIT ?
//! ```
//!
//! so the generated where (with relationship filters into tables), the role's
//! row filter and the keyset cursor all apply over the result columns. The
//! result columns are read from the database at build time (startup and every
//! hot reload), which also proves the statement runs.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{Datelike, Timelike};
use gqlgate_catalog::{Column, NATIVE_ALIAS, Table, query_columns};
use gqlgate_config::{
    Config, NATIVE_ARG_SCALARS, NativeQuery, NativeSql, compile_native_sql, parse_scalar_type, quote,
};
use gqlgate_db::Db;
use gqlgate_graphql::gofmt::{format_value, parse_float};
use gqlgate_graphql::{
    Cost, ExecContext, FieldDef, FieldError, InputObjectDef, InputValueDef, Map, Resolved, Resolver, Row, ScalarDef,
    TypeDef, TypeRef, Value,
};
use gqlgate_rbac::{Identity, OpAccess, TableAccess, resolve_native};

use crate::aggregate::count_scalar;
use crate::cursor::cursor_shape;
use crate::errors::{invalid_input, permission_error};
use crate::filter::{FilterChecks, check_query, resolve_filter_ops};
use crate::limits::count_rows;
use crate::model::{CatalogModel, RootSpec, TableModel, keyable_column};
use crate::names::{Namespace, graphql_name};
use crate::read::{
    CountFn, PageRequest, connection_type, page_input_args, rbac_cond, read_key_not_null, read_key_order, rows_value,
    select_list, where_arg,
};
use crate::relations::{Tables, resolve_relations};
use crate::runtime::{NativeInfo, Projection, RoleView, Shared, TableInfo, identity};
use crate::scalars::{scalar_by_name, type_of};
use crate::sql::{Condition, combine, quote_ident};

/// The role-independent shape of one native query.
#[derive(Debug)]
pub(crate) struct NativeModel {
    pub name: Arc<str>,
    pub sql: NativeSql,
    /// By name.
    pub args: Vec<NativeArg>,
    /// The model of the result: a synthetic view named after the query
    /// (columns, field names, docs, key, declared relationships).
    pub tm: Arc<TableModel>,
    /// The root fields; the connection's name is "" without a key.
    pub list: RootSpec,
    pub conn: RootSpec,
    /// `<T>_arguments` ("" without arguments).
    pub args_type: Arc<str>,
    /// `<T>_connection` ("" without a key).
    pub conn_type: Arc<str>,
}

/// One declared argument.
#[derive(Clone, Debug)]
pub(crate) struct NativeArg {
    pub name: Arc<str>,
    pub scalar: &'static Arc<ScalarDef>,
    pub required: bool,
    pub description: String,
}

/// The value an argument is bound to when the statement is checked at build
/// time (its type matters, its value does not: the check reads no rows).
fn sample_arg_value(scalar: &str) -> Value {
    match scalar {
        "Int" | "BigInt" => Value::Int(0),
        "Float" => Value::Float(0.0),
        "Boolean" => Value::Bool(false),
        "Decimal" => "0".into(),
        "Date" => "2000-01-01".into(),
        "DateTime" => "2000-01-01 00:00:00".into(),
        _ => "".into(),
    }
}

/// Gives `c` the column type a declared scalar stands for, so its scalar, its
/// conversion and its filter operators are as declared. A character column
/// declared String keeps its charset and collation.
fn declare_column_type(c: &mut Column, scalar: &str) {
    let character = matches!(&*c.data_type, "char" | "varchar") || c.data_type.ends_with("text");
    let keep_type = match scalar {
        "String" => character,
        "Decimal" => c.data_type == "decimal", // keep the precision
        _ => false,
    };
    if !keep_type {
        let (data_type, column_type) = match scalar {
            "String" => ("varchar", "varchar"),
            "Int" => ("int", "int"),
            "BigInt" => ("bigint", "bigint"),
            "Float" => ("double", "double"),
            "Boolean" => ("tinyint", "tinyint(1)"),
            "Decimal" => ("decimal", "decimal"),
            "Date" => ("date", "date"),
            "DateTime" => ("datetime", "datetime"),
            "JSON" => ("json", "json"),
            "Bytes" => ("varbinary", "varbinary"),
            "Vector" => ("vector", "vector"),
            _ => ("", ""),
        };
        (c.data_type, c.column_type) = (data_type.to_owned(), column_type.to_owned());
    }
    if scalar != "String" {
        c.charset.clear();
        c.collation.clear();
    }
}

impl NativeModel {
    /// The statement with its build-time argument values.
    fn sample(&self) -> (String, Vec<Value>) {
        render_sample(&self.sql, &self.args)
    }
}

fn render_sample(sql: &NativeSql, args: &[NativeArg]) -> (String, Vec<Value>) {
    sql.render(|p| {
        let arg = args.iter().find(|a| &*a.name == p);
        arg.map_or(Value::Null, |a| sample_arg_value(&a.scalar.name))
    })
}

/// Derives and validates the model of every native query. With a database the
/// statement is run (LIMIT 0) to read its result columns; the `columns:`
/// entries override their types. Without one (tests) the columns come from
/// the `columns:` entries alone, which must all have a type.
pub(crate) async fn build_natives(db: Option<&Db>, cfg: &Config, m: &mut CatalogModel) -> Result<(), String> {
    m.natives.clear();
    m.native_order = cfg.native_queries.keys().map(|n| n.as_str().into()).collect();
    for (name, nq) in &cfg.native_queries {
        let nm = match nq {
            Some(nq) => build_native(db, cfg, m, name, nq).await,
            None => Err(": empty native query".to_owned()),
        };
        let nm = nm.map_err(|e| format!("native_queries.{name}{e}"))?;
        m.natives.insert(nm.name.clone(), Arc::new(nm));
    }
    Ok(())
}

/// Builds one native query's model. Errors start with the key path below
/// `native_queries.<name>` (": ..." or ".columns: ...").
async fn build_native(
    db: Option<&Db>,
    cfg: &Config,
    m: &mut CatalogModel,
    name: &str,
    nq: &NativeQuery,
) -> Result<NativeModel, String> {
    let sql = compile_native_sql(&nq.sql).map_err(|e| format!(".sql: {e}"))?;
    let args = declared_args(nq)?;
    if let Some(p) = sql.params.iter().find(|p| !args.iter().any(|a| *a.name == ***p)) {
        return Err(format!(".sql: parameter :{p} is not declared under arguments"));
    }
    let table = Arc::new(Table::new(name, true, result_columns(db, cfg, nq, &sql, &args).await?));
    let type_name: Arc<str> = if nq.type_name.is_empty() { name.into() } else { nq.type_name.as_str().into() };
    let mut tm = result_model(name, nq, table, type_name.clone())?;

    let root = |default: String, fc: &Option<gqlgate_config::FieldConfig>| {
        let mut spec = RootSpec { name: default.into(), ..Default::default() };
        if let Some(fc) = fc {
            if !fc.name.is_empty() {
                spec.name = fc.name.as_str().into();
            }
            spec.description = fc.description.clone();
            spec.deprecated = fc.deprecated.clone();
        }
        spec
    };
    let list = root(name.to_owned(), &nq.root_fields.list);
    let (mut conn, mut conn_type) = (RootSpec::default(), Arc::default());
    if !nq.key.is_empty() {
        conn = root(format!("{name}_connection"), &nq.root_fields.connection);
        conn_type = format!("{type_name}_connection").into();
    } else if nq.root_fields.connection.is_some() {
        return Err(".root_fields.connection: a connection needs key".to_owned());
    }
    let args_type = if args.is_empty() { Arc::default() } else { format!("{type_name}_arguments").into() };
    m.apply_relationships_of(&mut tm, &nq.relationships, &format!("native_queries.{name}"))
        .map_err(|e| format!(": {e}"))?;
    Ok(NativeModel { name: name.into(), sql, args, tm: Arc::new(tm), list, conn, args_type, conn_type })
}

fn declared_args(nq: &NativeQuery) -> Result<Vec<NativeArg>, String> {
    let mut args = Vec::with_capacity(nq.arguments.len());
    for (an, a) in &nq.arguments {
        let Some(a) = a else { return Err(format!(".arguments.{an}: type is required")) };
        let (sn, required) = parse_scalar_type(&a.r#type);
        let scalar = scalar_by_name(sn).filter(|_| NATIVE_ARG_SCALARS.contains(&sn));
        let scalar = scalar.ok_or_else(|| format!(".arguments.{an}: type {} is not supported", quote(&a.r#type)))?;
        args.push(NativeArg { name: an.as_str().into(), scalar, required, description: a.description.clone() });
    }
    Ok(args)
}

/// The result columns: as the database reports them, with the declared types
/// applied.
async fn result_columns(
    db: Option<&Db>,
    cfg: &Config,
    nq: &NativeQuery,
    sql: &NativeSql,
    args: &[NativeArg],
) -> Result<Vec<Column>, String> {
    let mut cols = match db {
        Some(db) => {
            let (q, args) = render_sample(sql, args);
            let found = match tokio::time::timeout(query_timeout(cfg), query_columns(db, &q, &args)).await {
                Ok(r) => r.map_err(|e| e.to_string()),
                Err(_) => Err("context deadline exceeded".to_owned()),
            };
            found.map_err(|e| format!(".sql: the statement does not run against the database: {e}"))?
        }
        None => {
            let declared = nq.columns.keys().enumerate();
            declared
                .map(|(ordinal, c)| Column { name: c.as_str().into(), ordinal, nullable: true, ..Default::default() })
                .collect()
        }
    };
    for (cn, nc) in &nq.columns {
        let Some(c) = cols.iter_mut().find(|c| *c.name == **cn) else {
            return Err(format!(".columns: the statement returns no column {}", quote(cn)));
        };
        let Some(nc) = nc.as_ref().filter(|nc| !nc.r#type.is_empty()) else { continue };
        let (scalar, non_null) = parse_scalar_type(&nc.r#type);
        declare_column_type(c, scalar);
        c.nullable = !non_null;
    }
    if let Some(c) = cols.iter().find(|c| c.data_type.is_empty()) {
        return Err(format!(
            ".columns: the database reports no usable type for result column {}; declare one (columns: {{{}: String}})",
            quote(&c.name),
            c.name
        ));
    }
    Ok(cols)
}

/// The model of the result: field names, docs and key.
fn result_model(name: &str, nq: &NativeQuery, table: Arc<Table>, type_name: Arc<str>) -> Result<TableModel, String> {
    let mut tm = TableModel {
        table: table.clone(),
        type_name,
        field_base: name.into(),
        description: nq.description.clone(),
        native: true,
        ..Default::default()
    };
    if tm.description.is_empty() {
        tm.description = format!("Row of native query {name}.");
    }
    let mut owner: BTreeMap<String, &str> = BTreeMap::new();
    for c in &table.columns {
        let mut field = graphql_name(&c.name);
        if let Some(Some(nc)) = nq.columns.get(&*c.name) {
            if !nc.name.is_empty() {
                field = nc.name.clone();
            }
            tm.col_doc.insert(c.name.clone(), nc.description.clone());
            tm.col_deprecated.insert(c.name.clone(), nc.deprecated.clone());
        }
        if matches!(field.as_str(), "_and" | "_or" | "_not") {
            return Err(format!(
                ".columns: result column {} maps to {}, a logical operator of where; rename it (columns: {{{}: {{name: …}}}})",
                quote(&c.name),
                quote(&field),
                c.name
            ));
        }
        if let Some(other) = owner.get(&field) {
            return Err(format!(
                ".columns: result columns {} and {} both map to GraphQL name {}; alias or rename one",
                quote(other),
                quote(&c.name),
                quote(&field)
            ));
        }
        tm.col_field.insert(c.name.clone(), field.as_str().into());
        owner.insert(field, &c.name);
    }
    for k in &nq.key {
        let c = table.column(k).ok_or_else(|| format!(".key: the statement returns no column {}", quote(k)))?;
        if !keyable_column(c) {
            return Err(format!(".key: column {} ({}) cannot be a key column", quote(k), c.column_type));
        }
        tm.read_key.push(c.name.clone());
        tm.logical_key = true;
    }
    Ok(tm)
}

/// The per-check time limit of build-time database checks.
fn query_timeout(cfg: &Config) -> Duration {
    let secs = u64::try_from(cfg.database.query_timeout_seconds).unwrap_or(0);
    Duration::from_secs(if secs > 0 { secs } else { 30 })
}

/// Claims the fixed names of every native query (its root fields and types)
/// in the query-field and type namespaces.
pub(crate) fn reserve_native_names(
    m: &CatalogModel,
    query_fields: &mut Namespace,
    types: &mut Namespace,
) -> Result<(), String> {
    for nm in m.native_order.iter().filter_map(|n| m.natives.get(n)) {
        let claim = |ns: &mut Namespace, n: Arc<str>, kind: &str| {
            if n.is_empty() {
                return Ok(());
            }
            if let Some(other) = ns.get(&n) {
                return Err(format!(
                    "generated {kind} name {} for native query {} collides with {other}; rename one \
                     (native_queries.{}.type_name / root_fields)",
                    quote(&n),
                    quote(&nm.name),
                    nm.name
                ));
            }
            ns.insert(n, format!("native query {}", nm.name));
            Ok(())
        };
        for field in [&nm.list.name, &nm.conn.name] {
            claim(query_fields, field.clone(), "query field")?;
        }
        let ty = &nm.tm.type_name;
        for t in [ty.clone(), format!("{ty}_bool_exp").into(), nm.args_type.clone(), nm.conn_type.clone()] {
            claim(types, t, "type")?;
        }
    }
    Ok(())
}

/// Builds the role's views of the native queries it is granted: column
/// access, filter surface, verified row filter, argument presets and
/// relationships into the tables the role can read. (The caller sets the
/// columns every projection keeps.)
pub(crate) async fn resolve_natives(
    shared: &Shared,
    role: &str,
    tables: &Tables,
    checks: &mut FilterChecks,
) -> Result<BTreeMap<Arc<str>, NativeInfo>, String> {
    let mut out = BTreeMap::new();
    let Some(Some(perms)) = shared.cfg.roles.get(role) else { return Ok(out) };
    let perms = &perms.native_queries;
    if let Some(qn) = perms.keys().find(|qn| !shared.model.natives.contains_key(qn.as_str())) {
        return Err(format!(
            "role {} grants native query {}, which is not declared under native_queries",
            quote(role),
            quote(qn)
        ));
    }
    for nm in shared.model.native_order.iter().filter_map(|n| shared.model.natives.get(n)) {
        let at = |e: String| format!("native query {}: {e}", quote(&nm.name));
        let arg_names: BTreeSet<Arc<str>> = nm.args.iter().map(|a| a.name.clone()).collect();
        let perm = perms.get(&*nm.name).and_then(Option::as_ref);
        let Some(access) = resolve_native(role, perm, &nm.tm.table, &arg_names).map_err(at)? else { continue };
        // A literal preset is the same on every request: one that does not fit
        // its argument's type fails the build, not every request.
        for a in &nm.args {
            if let Some(p) = access.presets.get(&a.name).filter(|p| p.claim_path.is_empty()) {
                preset_arg_value(a, &Value::Str(p.literal.clone()))
                    .map_err(|e| format!("role {}, native query {}: {e}", quote(role), quote(&nm.name)))?;
            }
        }
        let select = access.select.clone();
        let mut ti = TableInfo::new(nm.tm.clone(), TableAccess { select: Some(select.clone()), ..Default::default() });
        resolve_filter_ops(shared, &mut ti).map_err(at)?;
        verify_native_filter(shared, role, nm, &select, checks).await?;
        ti.select_filter_ok = true; // nothing filters into a native query
        resolve_relations(role, tables, &mut ti).map_err(at)?;
        let client: Vec<&NativeArg> = nm.args.iter().filter(|a| !access.presets.contains_key(&a.name)).collect();
        let info = NativeInfo {
            model: nm.clone(),
            ti: Arc::new(ti),
            client_args: client.iter().map(|a| a.name.clone()).collect(),
            args_required: client.iter().any(|a| a.required),
            presets: access.presets,
        };
        out.insert(nm.name.clone(), info);
    }
    Ok(out)
}

/// Dry-runs a role's row filter over the native query's result, so a filter
/// naming a column the statement does not return fails the build (startup or
/// hot reload) instead of every request.
async fn verify_native_filter(
    shared: &Shared,
    role: &str,
    nm: &NativeModel,
    sel: &OpAccess,
    checks: &mut FilterChecks,
) -> Result<(), String> {
    let (Some(filter), Some(db)) = (&sel.filter, &shared.db) else { return Ok(()) };
    let condition = filter.validation_sql();
    let key = format!("native\0{}\0{condition}", nm.name);
    if let Some(done) = checks.0.get(&key) {
        return done.clone();
    }
    let (q, args) = nm.sample();
    let q = format!("SELECT 1 FROM ({q}\n) AS {} WHERE ({condition}) LIMIT 0", quote_ident(NATIVE_ALIAS));
    let result = check_query(db, shared.timeout, &q, &args)
        .await
        .map_err(|e| format!("role {}, native query {}: verifying the filter: {e}", quote(role), quote(&nm.name)));
    checks.0.insert(key, result.clone());
    result
}

/// The argument input and connection types of every granted native query (its
/// row and filter types are built like a table's).
pub(crate) fn native_types(rv: &RoleView) -> Vec<TypeDef> {
    let mut out = Vec::new();
    for ni in rv.natives_in_order() {
        let nm = &ni.model;
        let fields = ni.client_args().map(|a| {
            let ty = type_of(a.scalar);
            let ty = if a.required { ty.non_null() } else { ty };
            (a.name.clone(), InputValueDef::new(ty).describe(&a.description))
        });
        if !ni.client_args.is_empty() {
            out.push(TypeDef::InputObject(InputObjectDef {
                name: nm.args_type.clone(),
                description: Some(format!("Arguments of native query {}.", nm.name)),
                fields: fields.collect(),
                ..Default::default()
            }));
        }
        if ni.has_connection() {
            let what = format!("native query {}", nm.name);
            let count = count_scalar(&rv.shared.cfg);
            out.push(TypeDef::Object(connection_type(nm.conn_type.clone(), &what, ni.ti.object_type(), count)));
        }
    }
    out
}

/// The root fields of every granted native query.
pub(crate) fn native_fields(rv: &Arc<RoleView>) -> Vec<(Arc<str>, FieldDef)> {
    let mut out = Vec::new();
    for ni in rv.natives_in_order() {
        out.push((ni.model.list.name.clone(), list_field(rv, ni)));
        if ni.has_connection() {
            out.push((ni.model.conn.name.clone(), connection_field(rv, ni)));
        }
    }
    out
}

impl NativeInfo {
    fn has_connection(&self) -> bool {
        !self.model.conn.name.is_empty() && self.ti.read_key_exposable()
    }

    /// The arguments the client may (or, if required, must) pass.
    fn client_args(&self) -> impl Iterator<Item = &NativeArg> {
        self.model.args.iter().filter(|a| self.client_args.contains(&a.name))
    }

    /// Adds the arguments both root fields have.
    fn common_args(&self, mut field: FieldDef) -> FieldDef {
        if !self.client_args.is_empty() {
            let ty = TypeRef::Named(self.model.args_type.clone());
            let ty = if self.args_required { ty.non_null() } else { ty };
            let desc = "The query's arguments (preset arguments are set by the server).";
            field = field.arg("args", InputValueDef::new(ty).describe(desc));
        }
        field.arg("where", self.ti.where_arg())
    }

    /// Resolves the value of every argument for one request: the role's
    /// presets (from claims or literals; the client cannot set them), then the
    /// client's `args`. An omitted optional argument is NULL.
    fn values(&self, id: &Identity, client: Option<&Map>) -> Result<Map, FieldError> {
        let mut values = Map::new();
        for (k, v) in client.into_iter().flatten() {
            // The input type has no other field; this guards values that reach
            // the resolver some other way (a preset is never client-settable).
            if !self.client_args.contains(k) {
                return Err(invalid_input(format!("unknown argument {}", quote(k))));
            }
            values.insert(k.clone(), native_bind_value(v.clone()));
        }
        for a in self.client_args() {
            let v = values.entry(a.name.clone()).or_default();
            if v.is_null() && a.required {
                return Err(invalid_input(format!("argument {} is required", quote(&a.name))));
            }
        }
        for a in &self.model.args {
            if let Some(p) = self.presets.get(&a.name) {
                let value = p.value(&id.claims).and_then(|v| preset_arg_value(a, &v)).map_err(permission_error)?;
                values.insert(a.name.clone(), value);
            }
        }
        Ok(values)
    }

    /// Scopes a cursor to one native query, the values of the arguments the
    /// client may pass and its filter. The role's argument presets are left
    /// out on purpose: the shape travels to the client inside the cursor as an
    /// unkeyed hash, and a literal preset is meant to stay hidden; hashing it
    /// would let a client confirm guesses offline. Presets are re-applied on
    /// every request anyway, and the seek uses only key values.
    fn cursor_shape(&self, values: &Map, where_: Option<&Map>) -> String {
        let client = self.client_args.iter().map(|a| (a.clone(), values.get(a).cloned().unwrap_or_default()));
        let scope = Map::from([
            ("args".into(), Value::map(client.collect())),
            ("where".into(), where_.cloned().map(Value::map).unwrap_or_default()),
        ]);
        cursor_shape(&format!("\0native:{}", self.model.name), Some(&scope))
    }
}

fn list_field(rv: &Arc<RoleView>, ni: &Arc<NativeInfo>) -> FieldDef {
    let spec = &ni.model.list;
    let desc = if spec.description.is_empty() {
        format!("Up to `limit` rows of native query {} matching the filter, in no particular order.", ni.model.name)
    } else {
        spec.description.clone()
    };
    let (view, info) = (rv.clone(), ni.clone());
    let resolver = Resolver::new(move |p| {
        let rv = view.clone();
        let started = NativeRead::new(&info, p.ctx, p.args)
            .and_then(|r| Ok((r, rv.page_size("limit", p.args.get("limit").and_then(Value::as_i64))?)));
        let (read, limit) = match started {
            Ok(s) => s,
            Err(e) => return Resolved::err(e),
        };
        let proj = rv.projection(p.ctx, &p.info, &read.ni.ti);
        let ctx = p.ctx.clone();
        Resolved::defer(async move {
            let rows = rv.run_native_select(&read, &proj, None, false, limit).await?;
            count_rows(&ctx, rows.len())?;
            Ok(rows_value(rows))
        })
    });
    let field = FieldDef::new(ni.ti.rows_type(), resolver)
        .costs(Cost::Page("limit"))
        .describe(desc)
        .deprecate(&spec.deprecated);
    let limit = "Max rows (defaults to default_page_size, clamped to max_page_size).";
    ni.common_args(field).arg("limit", InputValueDef::new(TypeRef::named("Int")).describe(limit))
}

fn connection_field(rv: &Arc<RoleView>, ni: &Arc<NativeInfo>) -> FieldDef {
    let (nm, spec) = (&ni.model, &ni.model.conn);
    let desc = if spec.description.is_empty() {
        format!(
            "Keyset cursor-paginated rows of native query {} in key order ({}): pass page_info.end_cursor as `after` \
             for the next page.",
            nm.name,
            ni.ti.model.read_key.join(", ")
        )
    } else {
        spec.description.clone()
    };
    let (view, info) = (rv.clone(), ni.clone());
    let resolver = Resolver::new(move |p| {
        let rv = view.clone();
        let started = NativeRead::new(&info, p.ctx, p.args).and_then(|r| {
            let shape = info.cursor_shape(&r.values, r.where_.as_deref());
            Ok((r, PageRequest::new(&rv, &info.ti, p.args, &p.info, shape)?))
        });
        let (read, mut req) = match started {
            Ok(s) => s,
            Err(e) => return Resolved::err(e),
        };
        let proj = rv.projection(p.ctx, &p.info, &read.ni.ti);
        let ctx = p.ctx.clone();
        Resolved::defer(async move {
            let rows = if req.count_only {
                Vec::new()
            } else {
                let after = req.after.take();
                rv.run_native_select(&read, &proj, after, true, req.first + 1).await?
            };
            let ni = read.ni.clone();
            let read = Arc::new(read);
            let count: CountFn = Box::new(move || {
                let (rv, read) = (rv.clone(), read.clone());
                Box::pin(async move { rv.run_native_count(&read).await })
            });
            req.page(&ctx, &ni.ti, rows, count)
        })
    });
    let mut field = FieldDef::new(TypeRef::Named(nm.conn_type.clone()).non_null(), resolver)
        .costs(Cost::Page("first"))
        .describe(desc)
        .deprecate(&spec.deprecated);
    field.args = page_input_args();
    ni.common_args(field)
}

/// One request's read of a native query.
struct NativeRead {
    ni: Arc<NativeInfo>,
    id: Arc<Identity>,
    /// The value of every argument.
    values: Map,
    where_: Option<Arc<Map>>,
}

impl NativeRead {
    fn new(ni: &Arc<NativeInfo>, ctx: &ExecContext, args: &Map) -> Result<Self, FieldError> {
        let id = identity(ctx)?;
        let values = ni.values(&id, args.get("args").and_then(Value::as_map))?;
        Ok(Self { ni: ni.clone(), id, values, where_: where_arg(args).cloned() })
    }

    /// The FROM clause: the statement with its argument values, as a derived
    /// table.
    fn from(&self) -> (String, Vec<Value>) {
        let (q, args) = self.ni.model.sql.render(|p| self.values.get(p).cloned().unwrap_or_default());
        (format!("({q}\n) AS {}", quote_ident(NATIVE_ALIAS)), args)
    }
}

impl RoleView {
    /// The WHERE condition of one request: the client's where (relationship
    /// filters correlate to the derived table's alias) and the role's row
    /// filter, plus extra conditions.
    fn native_where(&self, r: &NativeRead, extra: [Option<Condition>; 2]) -> Result<Condition, FieldError> {
        let ti = &r.ni.ti;
        let user =
            r.where_.as_ref().map(|w| self.where_sql_on(ti, w, &r.id, &quote_ident(NATIVE_ALIAS))).transpose()?;
        let filter = rbac_cond(self.select_access(ti)?, &r.id)?;
        Ok(combine([user, filter].into_iter().chain(extra)))
    }

    /// Runs one native query read: up to `limit` rows matching where and the
    /// role filter; with `keyset`, in key order after the cursor (rows with a
    /// NULL key are left out, as a cursor cannot seek past them).
    async fn run_native_select(
        &self,
        r: &NativeRead,
        proj: &Projection,
        after: Option<Condition>,
        keyset: bool,
        limit: i64,
    ) -> Result<Vec<Row>, FieldError> {
        let ti = &r.ni.ti;
        let (from, mut args) = r.from();
        let mut order = String::new();
        let mut not_null = None;
        if keyset {
            not_null = read_key_not_null(ti);
            order = read_key_order(ti);
        }
        let cond = self.native_where(r, [not_null, after])?;
        let (list, extra) = select_list(proj);
        let sql = format!("SELECT {list} FROM {from} WHERE {}{order} LIMIT ?", cond.sql);
        args.extend(cond.args);
        args.push(Value::Int(limit));
        Ok(self.scan_rows(self.db()?.into(), proj, extra, &sql, &args).await?.0)
    }

    /// Counts a native query connection's rows (total_count).
    async fn run_native_count(&self, r: &NativeRead) -> Result<i64, FieldError> {
        let (from, mut args) = r.from();
        let cond = self.native_where(r, [read_key_not_null(&r.ni.ti), None])?;
        let sql = format!("SELECT COUNT(*) FROM {from} WHERE {}", cond.sql);
        args.extend(cond.args);
        self.query_count(&sql, &args).await
    }
}

/// Converts a coerced GraphQL argument value for the driver.
fn native_bind_value(v: Value) -> Value {
    let Value::DateTime(t) = v else { return v };
    let mut text = format!("{:04}-{:02}-{:02} {}", t.year(), t.month(), t.day(), t.format("%H:%M:%S"));
    let micros = t.nanosecond() / 1000 % 1_000_000;
    if micros > 0 {
        text.push('.');
        text.push_str(format!("{micros:06}").trim_end_matches('0'));
    }
    text.into()
}

/// Coerces a preset value (a claim or a literal string) to the argument's
/// scalar, so it is bound with the declared type. It is strict: a preset never
/// binds NULL (a null claim is an error, as NULL often means "no restriction"
/// in native SQL), and a value that does not fit the type exactly (a
/// fractional or out-of-range number for Int, a number for Boolean) is an
/// error instead of being rounded, truncated or dropped.
fn preset_arg_value(a: &NativeArg, v: &Value) -> Result<Value, String> {
    let name = quote(&a.name);
    let shown = || match v {
        Value::Str(s) => quote(s),
        v => format_value(v),
    };
    let bad = |what: &str| format!("argument preset {name}: {} is not {what}", shown());
    match v {
        Value::Null => {
            return Err(format!("argument preset {name}: the value is null (a preset never binds NULL)"));
        }
        Value::Str(_) | Value::Float(_) | Value::Int(_) | Value::UInt(_) | Value::Bool(_) => {}
        _ => return Err(format!("argument preset {name}: the value is not a scalar")),
    }
    match &*a.scalar.name {
        scalar @ ("Int" | "BigInt") => {
            const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
            let n = match v {
                Value::Str(s) => s.trim().parse().ok(),
                // Every whole float below 2^63 converts exactly.
                Value::Float(f) if f.trunc() == *f && (-TWO_POW_63..TWO_POW_63).contains(f) => Some(*f as i64),
                Value::Int(n) => Some(*n),
                _ => None,
            };
            let n: i64 = n.ok_or_else(|| bad("an integer"))?;
            if scalar == "Int" && i32::try_from(n).is_err() {
                return Err(bad("in the range of Int (32-bit)"));
            }
            Ok(Value::Int(n))
        }
        "Float" => {
            let f = match v {
                Value::Str(s) => parse_float(s.trim()),
                Value::Float(f) => Some(*f),
                Value::Int(n) => Some(*n as f64),
                Value::UInt(n) => Some(*n as f64),
                _ => None,
            };
            let f = f.ok_or_else(|| bad("a number"))?;
            if !f.is_finite() {
                return Err(bad("a finite number"));
            }
            Ok(Value::Float(f))
        }
        "Boolean" => match v {
            Value::Bool(b) => Ok(Value::Bool(*b)),
            Value::Str(s) => match s.trim() {
                "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(Value::Bool(true)),
                "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(Value::Bool(false)),
                _ => Err(bad("a boolean")),
            },
            _ => Err(bad("a boolean")),
        },
        "String" => Ok(match v {
            Value::Str(_) => v.clone(),
            // Never with an exponent: 1000000, not 1e+06.
            Value::Float(f) => f.to_string().into(),
            v => format_value(v).into(),
        }),
        scalar => (a.scalar.parse_value)(v)
            .map(native_bind_value)
            .ok_or_else(|| format!("argument preset {name}: {} does not fit type {scalar}", shown())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scalars::scalar_for;
    use crate::testutil::col;

    #[test]
    fn declared_types() {
        let mut c = col("x", "tinyint");
        declare_column_type(&mut c, "Boolean");
        assert_eq!(&*scalar_for(&c).name, "Boolean");
        // String keeps a character column's type and collation.
        let mut c = Column { collation: "utf8mb4_general_ci".into(), ..col("s", "varchar(20)") };
        declare_column_type(&mut c, "String");
        assert_eq!((&*c.collation, &*c.column_type), ("utf8mb4_general_ci", "varchar(20)"));
        declare_column_type(&mut c, "JSON");
        assert_eq!((&*c.collation, &*c.charset, &*scalar_for(&c).name), ("", "", "JSON"));
        // Decimal keeps the precision.
        let mut c = col("d", "decimal(10,2)");
        declare_column_type(&mut c, "Decimal");
        assert_eq!(c.column_type, "decimal(10,2)");
        let mut c = col("d", "bigint");
        declare_column_type(&mut c, "Decimal");
        assert_eq!(c.column_type, "decimal");
        for scalar in
            ["String", "Int", "BigInt", "Float", "Boolean", "Decimal", "Date", "DateTime", "JSON", "Bytes", "Vector"]
        {
            let mut c = col("x", "int");
            declare_column_type(&mut c, scalar);
            assert_eq!(&*scalar_for(&c).name, scalar);
        }
    }

    #[test]
    fn preset_values_are_strict() {
        let big = 1_i64 << 53;
        let list = Value::list(vec!["a".into()]);
        let cases: &[(&str, Value, Option<Value>)] = &[
            ("Int", 3.0.into(), Some(3.into())),
            ("Int", 3.into(), Some(3.into())),
            ("Int", "42".into(), Some(42.into())),
            ("Int", " 42 ".into(), Some(42.into())),
            ("Int", "x".into(), None),
            ("BigInt", "9007199254740993".into(), Some(9_007_199_254_740_993_i64.into())),
            ("BigInt", 5.0.into(), Some(5.into())),
            // Claims past 2^53 arrive as integers.
            ("BigInt", (big + 1).into(), Some((big + 1).into())),
            ("BigInt", u64::MAX.into(), None),
            ("Boolean", "true".into(), Some(true.into())),
            ("String", "abc".into(), Some("abc".into())),
            ("Float", "1.5".into(), Some(1.5.into())),
            ("Float", 2.into(), Some(2.0.into())),
            ("Date", "2026-01-02".into(), Some("2026-01-02".into())),
            ("DateTime", "2026-01-02T03:04:05.120+01:00".into(), Some("2026-01-02 02:04:05.12".into())),
            // A preset never binds NULL: a null claim is an error.
            ("String", Value::Null, None),
            ("Int", Value::Null, None),
            // Out of the 32-bit range of Int: an error, never NULL.
            ("Int", "3000000000".into(), None),
            ("Int", 3e9.into(), None),
            ("Int", "-2147483648".into(), Some((-2_147_483_648_i64).into())),
            ("BigInt", "3000000000".into(), Some(3_000_000_000_i64.into())),
            ("BigInt", 9_223_372_036_854_775_808.0.into(), None),
            // Fractional numbers are not truncated to an integer.
            ("Int", 1.9.into(), None),
            ("BigInt", 1.9.into(), None),
            ("Int", "1.9".into(), None),
            // Booleans are not integers, numbers are not booleans.
            ("Int", true.into(), None),
            ("Boolean", 1.0.into(), None),
            ("Boolean", 1.into(), None),
            ("Boolean", false.into(), Some(false.into())),
            ("Float", "NaN".into(), None),
            ("Float", true.into(), None),
            ("Float", 2.5.into(), Some(2.5.into())),
            // Numeric claims bound to a String are written in full.
            ("String", 1e6.into(), Some("1000000".into())),
            ("String", 1e21.into(), Some("1000000000000000000000".into())),
            ("String", (big + 1).into(), Some("9007199254740993".into())),
            ("String", true.into(), Some("true".into())),
            ("Date", "not-a-date".into(), None),
            ("Date", 1.0.into(), None),
            ("Decimal", true.into(), None),
            ("Decimal", "12.50".into(), Some("12.50".into())),
            ("String", list, None),
        ];
        for (scalar, input, want) in cases {
            let scalar = scalar_by_name(scalar).expect("a scalar");
            let arg = NativeArg { name: "a".into(), scalar, required: false, description: String::new() };
            let got = preset_arg_value(&arg, input);
            assert_eq!(got.clone().ok(), *want, "{} {input:?}: {got:?}", scalar.name);
        }
    }

    #[test]
    fn preset_errors_name_the_value() {
        let arg = |scalar| NativeArg {
            name: "min".into(),
            scalar: scalar_by_name(scalar).expect("a scalar"),
            required: true,
            description: String::new(),
        };
        let err = |scalar, v: Value| preset_arg_value(&arg(scalar), &v).expect_err("rejected");
        assert_eq!(err("Int", "x\"".into()), r#"argument preset "min": "x\"" is not an integer"#);
        assert_eq!(err("Int", 1.5.into()), r#"argument preset "min": 1.5 is not an integer"#);
        assert_eq!(err("Int", 3e9.into()), r#"argument preset "min": 3e+09 is not in the range of Int (32-bit)"#);
        assert_eq!(err("Float", "inf".into()), r#"argument preset "min": "inf" is not a finite number"#);
        assert_eq!(err("Date", "x".into()), r#"argument preset "min": "x" does not fit type Date"#);
        assert_eq!(err("Int", Value::Null), r#"argument preset "min": the value is null (a preset never binds NULL)"#);
    }
}
