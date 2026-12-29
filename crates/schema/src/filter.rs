//! The `where` surface: the comparison operators (built-in and YAML-declared
//! custom ones), the per-role operator/column allow-lists, and relationship
//! filters compiled to correlated EXISTS subqueries.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use std::sync::Arc;
use std::time::Duration;

use gqlgate_catalog::Column;
use gqlgate_config::{COLUMN_SCALAR_NAMES, CustomOperator, quote, validate_operator_template};
use gqlgate_db::{Db, DbError};
use gqlgate_graphql::{FieldError, InputObjectDef, InputValueDef, Map, TypeDef, TypeRef, Value};
use gqlgate_rbac::Identity;

use crate::cursor::go_json;
use crate::errors::{invalid_filter, permission_error};
use crate::runtime::{RelInfo, RoleView, Shared, TableInfo};
use crate::scalars::{bind_value, scalar_for};
use crate::sql::{Condition, placeholders, quote_ident};

/// How deeply relationship filters may nest inside one `where` (each level is
/// one correlated subquery).
pub(crate) const MAX_REL_FILTER_DEPTH: usize = 8;

/// The String-only operators, in schema order.
const STRING_OPS: [&str; 14] = [
    "_like",
    "_nlike",
    "_ilike",
    "_nilike",
    "_regex",
    "_nregex",
    "_iregex",
    "_niregex",
    "_contains",
    "_icontains",
    "_starts_with",
    "_istarts_with",
    "_ends_with",
    "_iends_with",
];

/// The built-in operators of one scalar, in schema order.
pub(crate) fn builtin_ops(scalar: &str) -> Vec<&'static str> {
    let mut ops = vec!["_eq", "_neq", "_is_null"];
    match scalar {
        // TiDB JSON predicates: _contains (JSON_CONTAINS) and _has_key
        // (JSON_CONTAINS_PATH on a top-level key).
        "JSON" => ops.extend(["_contains", "_has_key"]),
        "Boolean" => {} // equality only
        _ => {
            ops.extend(["_gt", "_gte", "_lt", "_lte", "_in", "_nin"]);
            if scalar == "String" {
                ops.extend(STRING_OPS);
            }
        }
    }
    ops
}

/// Whether `name` is a built-in operator of any scalar; custom operators may
/// not reuse those.
fn is_builtin_op(name: &str) -> bool {
    // String and JSON have every operator between them.
    ["String", "JSON"].iter().any(|s| builtin_ops(s).contains(&name))
}

// --- custom operators ------------------------------------------------------

/// One compiled schema_gen.custom_operators entry.
#[derive(Clone, Debug)]
pub(crate) struct CustomOp {
    pub name: Arc<str>,
    /// The scalar type of the argument.
    pub arg: &'static str,
    /// The column scalars that get the operator.
    pub applies_to: Vec<String>,
    parts: Vec<Part>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Sql(String),
    Column,
    Value,
}

/// The custom operators by name, and their configured order.
pub(crate) type CustomOps = (BTreeMap<Arc<str>, Arc<CustomOp>>, Vec<Arc<str>>);

/// Validates and compiles the configured custom operators.
pub(crate) fn compile_custom_ops(ops: &[CustomOperator]) -> Result<CustomOps, String> {
    let mut out = BTreeMap::new();
    let mut order: Vec<Arc<str>> = Vec::new();
    for op in ops {
        let label = format!("custom operator {}", quote(&op.name));
        if is_builtin_op(&op.name) {
            return Err(format!("{label} collides with a built-in operator"));
        }
        validate_operator_template(&op.sql).map_err(|e| format!("{label}: {e}"))?;
        let Some(arg) = COLUMN_SCALAR_NAMES.into_iter().find(|s| *s == op.argument) else {
            return Err(format!("{label}: unknown argument scalar {}", quote(&op.argument)));
        };
        let applies_to = if op.applies_to.is_empty() { vec![op.argument.clone()] } else { op.applies_to.clone() };
        let name: Arc<str> = op.name.as_str().into();
        out.insert(
            name.clone(),
            Arc::new(CustomOp { name: name.clone(), arg, applies_to, parts: split_template(&op.sql) }),
        );
        if !order.contains(&name) {
            order.push(name);
        }
    }
    Ok((out, order))
}

/// Cuts a validated template into SQL text and placeholders. Validated
/// templates only have {column}/{value} outside quotes, but braces may
/// legitimately appear inside string literals: only the two placeholder
/// spellings are cut.
fn split_template(template: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut sql = String::new();
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        let (before, at) = rest.split_at(i);
        sql.push_str(before);
        let placeholder =
            [("{column}", Part::Column), ("{value}", Part::Value)].into_iter().find(|(p, _)| at.starts_with(p));
        match placeholder {
            Some((text, part)) => {
                parts.extend([Part::Sql(std::mem::take(&mut sql)), part]);
                rest = &at[text.len()..];
            }
            None => {
                sql.push('{');
                rest = &at[1..];
            }
        }
    }
    sql.push_str(rest);
    parts.push(Part::Sql(sql));
    parts
}

impl CustomOp {
    /// Appends the operator's SQL for one column reference, binding the
    /// argument once per {value}.
    fn render(&self, col_ref: &str, arg: &Value, out: &mut Condition) {
        out.sql.push('(');
        for p in &self.parts {
            match p {
                Part::Sql(s) => out.sql.push_str(s),
                Part::Column => out.sql.push_str(col_ref),
                Part::Value => {
                    out.sql.push('?');
                    out.args.push(arg.clone());
                }
            }
        }
        out.sql.push(')');
    }
}

/// Runs a startup check statement within the build's time limit.
pub(crate) async fn check_query(db: &Db, timeout: Duration, sql: &str, args: &[Value]) -> Result<(), DbError> {
    match tokio::time::timeout(timeout, db.query(sql, args)).await {
        Ok(r) => r.map(|_| ()),
        Err(_) => Err(DbError::Other("context deadline exceeded".to_owned())),
    }
}

/// Dry-runs every custom operator against the database, so a template with a
/// typo'd function or bad syntax fails at startup, not on the first request.
pub(crate) async fn validate_custom_ops(db: &Db, ops: &CustomOps, timeout: Duration) -> Result<(), String> {
    for op in ops.1.iter().filter_map(|n| ops.0.get(n)) {
        let mut c = Condition::default();
        op.render("`__gqlgate_v`.`c`", &Value::Null, &mut c);
        let sql = format!("SELECT 1 FROM (SELECT NULL AS c) AS `__gqlgate_v` WHERE {} LIMIT 0", c.sql);
        check_query(db, timeout, &sql, &c.args)
            .await
            .map_err(|e| format!("custom operator {}: sql does not run on the database: {e}", quote(&op.name)))?;
    }
    Ok(())
}

// --- per-role operator sets ------------------------------------------------

impl Shared {
    /// Every operator (built-in, then custom in config order) available for a
    /// column scalar.
    fn ops_for_scalar(&self, scalar: &str) -> Vec<Arc<str>> {
        let custom = self
            .custom_order
            .iter()
            .filter(|name| self.custom_ops.get(*name).is_some_and(|op| op.applies_to.iter().any(|s| s == scalar)));
        builtin_ops(scalar).into_iter().map(Arc::from).chain(custom.cloned()).collect()
    }

    /// Whether `name` is any built-in or configured custom operator.
    fn known_op(&self, name: &str) -> bool {
        is_builtin_op(name) || self.custom_ops.contains_key(name)
    }
}

/// Computes, for one select-able table, the operator set of every filterable
/// column, validating the YAML allow-lists. A column absent from the result
/// cannot be filtered on.
pub(crate) fn resolve_filter_ops(shared: &Shared, ti: &mut TableInfo) -> Result<(), String> {
    ti.filter_ops = BTreeMap::new();
    let Some(sel) = ti.access.select.clone() else { return Ok(()) };
    let table = quote(&ti.table.name);
    let unknown = |ops: &[String]| ops.iter().find(|op| !shared.known_op(op)).map(|op| quote(op));
    if let Some(op) = sel.filter_operators.as_deref().and_then(unknown) {
        return Err(format!("table {table}, select.filter_operators: unknown operator {op}"));
    }
    for (col, ops) in sel.filter_columns.iter().flatten() {
        if let Some(op) = ops.as_deref().and_then(unknown) {
            return Err(format!("table {table}, select.filterable_columns.{col}: unknown operator {op}"));
        }
    }
    for col in sel.columns.iter().filter(|c| sel.filterable(&c.name)) {
        let scalar = &scalar_for(col).name;
        let mut allowed = shared.ops_for_scalar(scalar);
        let list = sel.filter_columns.as_ref().and_then(|f| f.get(&col.name)).and_then(Option::as_deref);
        if let Some(list) = list {
            let unfit = list.iter().find(|op| !allowed.iter().any(|a| **a == ***op));
            if let Some(op) = unfit.filter(|_| sel.explicit) {
                return Err(format!(
                    "table {table}, select.filterable_columns.{}: operator {} does not apply to {scalar} columns",
                    col.name,
                    quote(op)
                ));
            }
            allowed.retain(|op| list.iter().any(|l| **l == **op));
        }
        if let Some(list) = &sel.filter_operators {
            allowed.retain(|op| list.iter().any(|l| **l == **op));
        }
        if !allowed.is_empty() {
            ti.filter_ops.insert(col.name.clone(), allowed);
        }
    }
    Ok(())
}

/// The results of the startup checks that dry-run a role's SQL conditions,
/// by check: roles sharing a condition share its check.
#[derive(Default)]
pub(crate) struct FilterChecks(pub HashMap<String, Result<(), String>>);

/// Whether an error means "this filter SQL is wrong" (it does not parse, names
/// something that does not exist, or may not be used here) rather than "the
/// database is unhappy right now".
fn filter_rejected(err: &DbError) -> bool {
    matches!(
        err.code(),
        Some(
            1052 // ambiguous column
            | 1054 // unknown column
            | 1064 // syntax error
            | 1109 // unknown table in clause
            | 1111 // invalid use of group function
            | 1142 // command denied on table
            | 1143 // command denied on column
            | 1146 // table does not exist
            | 1241 // operand should contain N columns
            | 1247 // reference not supported
            | 1248 // derived table needs an alias
            | 1305 // function does not exist
            | 1582 // wrong parameter count (native function)
            | 1583 // wrong parameters (stored function)
            | 1630 // function does not exist (did you mean)
        )
    )
}

/// Dry-runs a select row filter against its own table alone. Relationship
/// filters embed the target's row filter inside a correlated subquery, where
/// an identifier that does not exist on the target would silently resolve
/// against the OUTER table instead of failing. Running the filter in a
/// statement with no outer scope proves every identifier binds to the filter's
/// own table (or to subqueries inside it).
///
/// It reports false (relationship filters into the table are withheld) when
/// the database rejects the filter itself. Any other failure (a timeout, a
/// dropped connection, a lock wait) is returned as an error, so the build
/// (and with it a hot reload) fails and the previous schema keeps serving,
/// instead of silently publishing a schema with fields missing.
pub(crate) async fn validate_role_filter(
    shared: &Shared,
    role: &str,
    ti: &TableInfo,
    checks: &mut FilterChecks,
) -> Result<bool, String> {
    let Some(filter) = ti.access.select.as_ref().and_then(|s| s.filter.as_ref()) else {
        return Ok(true);
    };
    let Some(db) = &shared.db else {
        return Ok(false); // cannot verify: fail closed
    };
    let sql = filter.validation_sql();
    let key = format!("{}\0{sql}", ti.table.name);
    if let Some(done) = checks.0.get(&key) {
        return Ok(done.is_ok());
    }
    let q = format!(
        "SELECT 1 FROM {}.{} WHERE ({sql}) LIMIT 0",
        quote_ident(&shared.catalog.schema_name),
        quote_ident(&ti.table.name)
    );
    let result = match check_query(db, shared.timeout, &q, &[]).await {
        Err(e) if !filter_rejected(&e) => {
            return Err(format!("table {}: verifying the select filter: {e}", quote(&ti.table.name)));
        }
        r => r.map_err(|e| e.to_string()),
    };
    if let Err(err) = &result {
        tracing::warn!(
            role,
            table = &*ti.table.name,
            err,
            "select filter does not resolve against its own table; relationship filters into it are disabled"
        );
    }
    let ok = result.is_ok();
    checks.0.insert(key, result);
    Ok(ok)
}

// --- input types -----------------------------------------------------------

/// The `<t>_bool_exp` of one table and the comparison types it uses:
/// _and/_or/_not, one comparison field per filterable column (with the role's
/// allowed operators), and one field per filterable relationship, typed as the
/// target table's bool_exp. The shared `<Scalar>_comparison_exp` types come
/// with every table that uses them, always with the same definition.
pub(crate) fn bool_exp_types(rv: &RoleView, ti: &TableInfo) -> Result<Vec<TypeDef>, String> {
    let name = ti.bool_exp_name();
    let this = TypeRef::Named(name.clone());
    let list = this.clone().non_null().list();
    let mut exp = InputObjectDef {
        name,
        description: Some(format!("Row filter for {}.", ti.table.name)),
        fields: Default::default(),
        filter: true,
    };
    exp.fields.insert("_and".into(), InputValueDef::new(list.clone()));
    exp.fields.insert("_or".into(), InputValueDef::new(list));
    exp.fields.insert("_not".into(), InputValueDef::new(this));

    let mut types = Vec::new();
    let mut shared_seen = HashSet::new();
    for col in ti.access.select.iter().flat_map(|s| &s.columns) {
        let (Some(allowed), Some(field)) = (ti.filter_ops.get(&col.name), ti.col_to_field.get(&col.name)) else {
            continue;
        };
        let cmp = comparison_name(rv, ti, col, field, allowed)?;
        exp.fields.insert(field.clone(), InputValueDef::new(TypeRef::Named(cmp.clone())));
        if shared_seen.insert(cmp.clone()) {
            types.push(TypeDef::InputObject(comparison_type(rv, cmp, &scalar_for(col).name, allowed)));
        }
    }
    for rel in ti.rels.iter().filter(|r| r.filterable) {
        let target = rv.table(&rel.target).map_err(|e| e.message)?;
        let table = &target.table.name;
        let desc = if rel.outgoing {
            format!("Rows whose {} ({table}) matches; {{}} = has one.", rel.name)
        } else {
            format!("Rows with at least one {table} row matching; {{}} = has any, wrap in _not for none.")
        };
        let def = target.where_arg().describe(desc);
        exp.fields.insert(rel.name.clone(), def);
    }
    types.push(TypeDef::InputObject(exp));
    Ok(types)
}

/// The comparison type of one filterable column: the shared
/// `<Scalar>_comparison_exp` when every operator of the scalar is allowed (the
/// shape existing clients rely on), otherwise a column-specific
/// `<table>_<column>_comparison_exp` carrying just the allowed operators.
fn comparison_name(
    rv: &RoleView,
    ti: &TableInfo,
    col: &Column,
    field: &str,
    allowed: &[Arc<str>],
) -> Result<Arc<str>, String> {
    let scalar = &scalar_for(col).name;
    if !restricted(rv, col, allowed) {
        return Ok(format!("{scalar}_comparison_exp").into());
    }
    let stem = format!("{}_{field}", ti.type_name);
    let name = ti.restricted_comparison_name(&col.name);
    let owner = format!("{}.{}", ti.table.name, col.name);
    if let Some(other) = rv.shared.names.types.get(&name) {
        return Err(format!(
            "restricted comparison type {} for {owner} collides with {other}; adjust filterable_columns",
            quote(&name)
        ));
    }
    // Table a_b column c and table a column b_c make the same name.
    for other in all_views(rv).filter(|o| !std::ptr::eq(*o, ti)) {
        let Some(f) = stem.strip_prefix(&*other.type_name).and_then(|s| s.strip_prefix('_')) else { continue };
        let Some(c) = other.field_to_col.get(f) else { continue };
        if other.filter_ops.get(&c.name).is_some_and(|ops| restricted(rv, c, ops)) {
            let other_owner = format!("{}.{}", other.table.name, c.name);
            let this_first = all_views(rv).find(|v| std::ptr::eq(*v, ti) || std::ptr::eq(*v, other));
            let (first, second) = match this_first {
                Some(v) if std::ptr::eq(v, ti) => (owner, other_owner),
                _ => (other_owner, owner),
            };
            return Err(format!(
                "restricted comparison types for {first} and {second} are both named {}; adjust filterable_columns",
                quote(&name)
            ));
        }
    }
    Ok(name)
}

/// Every table view, then every native query's, in build order.
fn all_views(rv: &RoleView) -> impl Iterator<Item = &TableInfo> {
    let tables = rv.shared.catalog.table_order.iter().filter_map(|t| rv.tables.get(t)).map(|t| &**t);
    tables.chain(rv.natives.values().map(|n| &*n.ti))
}

/// Whether the role may use only some of the operators of the column's scalar.
fn restricted(rv: &RoleView, col: &Column, allowed: &[Arc<str>]) -> bool {
    allowed.len() != rv.shared.ops_for_scalar(&scalar_for(col).name).len()
}

fn comparison_type(rv: &RoleView, name: Arc<str>, scalar: &Arc<str>, allowed: &[Arc<str>]) -> InputObjectDef {
    let field = |op: &Arc<str>| {
        let ty = match &**op {
            "_is_null" => TypeRef::named("Boolean"),
            "_in" | "_nin" => TypeRef::Named(scalar.clone()).non_null().list(),
            "_has_key" => TypeRef::named("String"),
            _ => match rv.shared.custom_ops.get(op) {
                Some(custom) => TypeRef::named(custom.arg),
                None => TypeRef::Named(scalar.clone()),
            },
        };
        (op.clone(), InputValueDef::new(ty).describe(op_description(op)))
    };
    InputObjectDef { name, description: None, fields: allowed.iter().map(field).collect(), filter: true }
}

fn op_description(op: &str) -> &'static str {
    match op {
        "_ilike" => "Case-insensitive LIKE pattern (% and _ are wildcards).",
        "_nilike" => "Case-insensitive NOT LIKE pattern.",
        "_iregex" => "Case-insensitive regular expression match.",
        "_niregex" => "Case-insensitive regular expression non-match.",
        "_contains" => {
            "Contains the literal substring (case-sensitive; % and _ are not wildcards). On JSON columns: JSON_CONTAINS."
        }
        "_icontains" => "Contains the literal substring, ignoring case.",
        "_starts_with" => "Starts with the literal prefix (case-sensitive).",
        "_istarts_with" => "Starts with the literal prefix, ignoring case.",
        "_ends_with" => "Ends with the literal suffix (case-sensitive).",
        "_iends_with" => "Ends with the literal suffix, ignoring case.",
        _ => "",
    }
}

// --- WHERE compilation -----------------------------------------------------

/// What an empty predicate compiles to.
const ALWAYS: &str = "1=1";

/// The state of one `where` compilation. SQL and arguments are appended in
/// text order.
struct WhereCompiler<'a> {
    rv: &'a RoleView,
    /// The caller, for the target tables' row filters.
    id: &'a Identity,
    /// The subquery alias counter.
    aliases: usize,
    out: Condition,
    /// Where in the `where` the compilation is, for the messages that name
    /// the place.
    path: Vec<Step<'a>>,
}

#[derive(Clone, Copy)]
enum Step<'a> {
    Key(&'a str),
    Index(usize),
}

/// Where a bool_exp level's rows come from.
#[derive(Clone, Copy)]
struct Scope<'a> {
    ti: &'a TableInfo,
    /// Prefixes the level's column references: "" at the root, "`alias`."
    /// inside relationship subqueries.
    qual: &'a str,
    /// How nested subqueries refer back to the level's row.
    this: &'a str,
    /// The number of relationships around it.
    depth: usize,
}

impl RoleView {
    /// Translates a bool_exp value into SQL for the root table of a statement,
    /// which is always referenced as an unaliased `schema`.`table`. Column
    /// names come from the schema-validated input type and are re-checked
    /// against the role's read/filter permissions; all values are bound as
    /// parameters.
    pub(crate) fn where_sql(&self, ti: &TableInfo, expr: &Map, id: &Identity) -> Result<Condition, FieldError> {
        self.where_sql_on(ti, expr, id, &self.qualified(&ti.table))
    }

    /// [`RoleView::where_sql`] for a root called `this` in the statement (a
    /// native query's derived table).
    pub(crate) fn where_sql_on(
        &self,
        ti: &TableInfo,
        expr: &Map,
        id: &Identity,
        this: &str,
    ) -> Result<Condition, FieldError> {
        let mut c = WhereCompiler { rv: self, id, aliases: 0, out: Condition::default(), path: Vec::new() };
        c.level(Scope { ti, qual: "", this, depth: 0 }, expr).map_err(invalid_filter)?;
        Ok(c.out)
    }
}

impl<'a> WhereCompiler<'a> {
    /// Compiles one bool_exp level: its fields in name order, ANDed.
    fn level(&mut self, scope: Scope<'_>, expr: &'a Map) -> Result<(), FieldError> {
        let start = self.out.sql.len();
        for (key, val) in expr {
            self.path.push(Step::Key(key));
            // A null here comes from `null` or a variable sent as null, an
            // error value from a variable that was not sent. Leaving the
            // field out would widen the filter (to every row, for a delete),
            // so both are errors, as they are on any operator below.
            if val.is_null() {
                return Err(format!("{key}: null is not a valid filter; leave the field out instead").into());
            }
            self.refuse_unsent(val)?;
            match &**key {
                "_and" | "_or" => {
                    let Value::List(items) = val else { return Err(format!("{key} must be a list").into()) };
                    if items.is_empty() {
                        continue;
                    }
                    self.and(start);
                    self.out.sql.push('(');
                    for (i, item) in items.iter().enumerate() {
                        let Value::Map(m) = item else { return Err(format!("{key} entries must be objects").into()) };
                        if i > 0 {
                            self.out.sql.push_str(if &**key == "_or" { " OR " } else { " AND " });
                        }
                        self.out.sql.push('(');
                        self.path.push(Step::Index(i));
                        self.level(scope, m)?;
                        self.path.pop();
                        self.out.sql.push(')');
                    }
                    self.out.sql.push(')');
                }
                "_not" => {
                    let Value::Map(m) = val else { return Err("_not must be an object".into()) };
                    self.and(start);
                    self.out.sql.push_str("NOT (");
                    self.level(scope, m)?;
                    self.out.sql.push(')');
                }
                _ => match scope.ti.filter_rels.get(key) {
                    Some(rel) => {
                        self.and(start);
                        self.relationship(scope, rel, val)?;
                    }
                    None => self.column(scope, start, key, val)?,
                },
            }
            self.path.pop();
        }
        if self.out.sql.len() == start {
            self.out.sql.push_str(ALWAYS);
        }
        Ok(())
    }

    /// Joins the next condition of the level that began at `start`.
    fn and(&mut self, start: usize) {
        if self.out.sql.len() > start {
            self.out.sql.push_str(" AND ");
        }
    }

    /// Fails on the value of a filter field given a variable that was not
    /// sent, naming its place: `where._or[1].id._eq: variable $id was not
    /// provided; …`.
    fn refuse_unsent(&self, val: &Value) -> Result<(), FieldError> {
        let Value::Error(e) = val else { return Ok(()) };
        let mut at = String::from("where");
        for step in &self.path {
            // Writing to a String cannot fail.
            let _ = match step {
                Step::Key(k) => write!(at, ".{k}"),
                Step::Index(i) => write!(at, "[{i}]"),
            };
        }
        Err(format!("{at}: {}", e.message).into())
    }

    fn column(&mut self, scope: Scope<'_>, start: usize, key: &str, val: &'a Value) -> Result<(), FieldError> {
        let ti = scope.ti;
        // Read and filter visibility are re-checked here: the input types
        // already hide such columns, but values arriving through variables
        // must not be able to probe hidden columns either.
        let visible = |c: &&Arc<Column>| {
            ti.access.select.as_ref().is_some_and(|s| s.column_set.contains(&c.name))
                && ti.filter_ops.contains_key(&c.name)
        };
        let Some(col) = ti.field_to_col.get(key).filter(visible) else {
            return Err(format!("unknown filter column {}", quote(key)).into());
        };
        let Value::Map(ops) = val else {
            return Err(format!("filter on {} must be an object of operators", quote(key)).into());
        };
        let col_ref = format!("{}{}", scope.qual, quote_ident(&col.name));
        for (op, arg) in ops.iter() {
            if !ti.op_allowed(&col.name, op) {
                return Err(format!("operator {} is not allowed on {}", quote(op), quote(key)).into());
            }
            self.path.push(Step::Key(op));
            self.refuse_unsent(arg)?;
            self.path.pop();
            self.and(start);
            self.rv.column_cond(col, &col_ref, op, arg, &mut self.out)?;
        }
        Ok(())
    }

    /// Compiles a relationship predicate into a correlated EXISTS: "some
    /// related row matches" for array relationships, "the related row matches"
    /// for object relationships. An empty predicate means "has a related row";
    /// wrapped in _not it means "has none". The TARGET table's select row
    /// filter for the role is applied inside the subquery (so hidden rows can
    /// never be matched), and every level gets its own alias, which keeps
    /// self-referential relationships unambiguous.
    fn relationship(&mut self, scope: Scope<'_>, rel: &RelInfo, val: &'a Value) -> Result<(), FieldError> {
        let Value::Map(m) = val else {
            return Err(format!("filter on relationship {} must be an object", quote(&rel.name)).into());
        };
        if scope.depth >= MAX_REL_FILTER_DEPTH {
            return Err(format!("relationship filters nest deeper than {MAX_REL_FILTER_DEPTH} levels").into());
        }
        let target = self.rv.table(&rel.target)?;
        let Some(sel) = target.access.select.as_ref().filter(|_| rel.filterable) else {
            return Err(format!("unknown filter field {}", quote(&rel.name)).into());
        };
        if sel.filter.is_some() && !target.select_filter_ok {
            return Err(format!(
                "relationship {} cannot be filtered on: the select filter of {} was not verified",
                quote(&rel.name),
                quote(&target.table.name)
            )
            .into());
        }

        self.aliases += 1;
        let alias = quote_ident(&format!("__gqlgate_r{}", self.aliases));
        let table = self.rv.qualified(&target.table);
        // Writing to a String cannot fail.
        let _ = match &sel.filter {
            // The row filter is written against the bare table; a derived
            // table keeps it scoped there (table-qualified references in the
            // filter keep working) while the outer level sees only the alias.
            Some(filter) => {
                let (sql, args) = filter.sql(&self.id.claims).map_err(permission_error)?;
                self.out.args.extend(args);
                write!(self.out.sql, "EXISTS (SELECT 1 FROM (SELECT * FROM {table} WHERE {sql}) AS {alias} WHERE ")
            }
            None => write!(self.out.sql, "EXISTS (SELECT 1 FROM {table} AS {alias} WHERE "),
        };
        for (i, (t, l)) in rel.target_cols.iter().zip(&rel.local_cols).enumerate() {
            let and = if i > 0 { " AND " } else { "" };
            let _ = write!(self.out.sql, "{and}{alias}.{} = {}.{}", quote_ident(t), scope.this, quote_ident(l));
        }

        let end = self.out.sql.len();
        self.out.sql.push_str(" AND (");
        let inner = self.out.sql.len();
        let qual = format!("{alias}.");
        self.level(Scope { ti: target, qual: &qual, this: &alias, depth: scope.depth + 1 }, m)?;
        if &self.out.sql[inner..] == ALWAYS {
            self.out.sql.truncate(end);
        } else {
            self.out.sql.push(')');
        }
        self.out.sql.push(')');
        Ok(())
    }
}

impl RoleView {
    /// Appends one operator on one column reference.
    fn column_cond(
        &self,
        col: &Column,
        col_ref: &str,
        op: &str,
        val: &Value,
        out: &mut Condition,
    ) -> Result<(), FieldError> {
        if let Some(custom) = self.shared.custom_ops.get(op) {
            if val.is_null() {
                return Err(format!("{}.{op}: null is not a valid argument", col.name).into());
            }
            custom.render(col_ref, &bind_arg(custom.arg, val), out);
            return Ok(());
        }
        let scalar = &*scalar_for(col).name;
        if scalar == "String" && string_cond(col, col_ref, op, val, self.shared.ci_collations, out)? {
            return Ok(());
        }
        let comparison = match op {
            "_eq" => " = ?",
            "_neq" => " <> ?",
            "_gt" => " > ?",
            "_gte" => " >= ?",
            "_lt" => " < ?",
            "_lte" => " <= ?",
            "_like" => " LIKE ?",
            "_nlike" => " NOT LIKE ?",
            "_regex" => " REGEXP ?",
            "_nregex" => " NOT REGEXP ?",
            _ => "",
        };
        if !comparison.is_empty() {
            if val.is_null() {
                return Err(null_comparison(col, op));
            }
            out.args.push(bind_value(col, val)?);
            out.sql.push_str(col_ref);
            out.sql.push_str(comparison);
            return Ok(());
        }
        match (op, scalar) {
            ("_in" | "_nin", _) => {
                let Value::List(items) = val else {
                    return Err(format!("{}.{op} expects a list", col.name).into());
                };
                if items.is_empty() {
                    // IN () matches nothing, NOT IN () everything.
                    out.sql.push_str(if op == "_in" { "1=0" } else { ALWAYS });
                    return Ok(());
                }
                for item in items.iter() {
                    // NOT IN (.., NULL) would match no row at all, IN (.., NULL)
                    // never on the NULL.
                    if item.is_null() {
                        return Err(format!("{}.{op}: null is not a valid list item, use _is_null", col.name).into());
                    }
                    out.args.push(bind_value(col, item)?);
                }
                let not = if op == "_nin" { "NOT " } else { "" };
                let _ = write!(out.sql, "{col_ref} {not}IN ({})", placeholders(items.len()));
            }
            ("_is_null", _) => {
                let Value::Bool(null) = val else {
                    return Err(format!("{}._is_null expects a boolean", col.name).into());
                };
                out.sql.push_str(col_ref);
                out.sql.push_str(if *null { " IS NULL" } else { " IS NOT NULL" });
            }
            // Does the JSON document contain the value?
            ("_contains", "JSON") => {
                if val.is_null() {
                    return Err(null_comparison(col, op));
                }
                out.args.push(bind_value(col, val)?);
                let _ = write!(out.sql, "JSON_CONTAINS({col_ref}, ?)");
            }
            // Is there such a top-level key? The key is compared as a string,
            // never parsed as a JSON path: `CONCAT('$.', ?)` failed on keys
            // with spaces and made `*` a wildcard, and TiDB still reads a
            // quoted `$."*"` as one. Like JSON_CONTAINS_PATH, a document that
            // is no object has no key, and a NULL column gives NULL.
            ("_has_key", "JSON") => {
                let Value::Str(key) = val else {
                    return Err(format!("{}._has_key expects a string", col.name).into());
                };
                out.args.push(Value::Str(key.clone()));
                let _ = write!(
                    out.sql,
                    "(JSON_TYPE({col_ref}) = 'OBJECT' AND JSON_CONTAINS(JSON_KEYS({col_ref}), JSON_QUOTE(?)))"
                );
            }
            _ => {
                return Err(format!("unsupported operator {} on column {}", quote(op), quote(&col.name)).into());
            }
        }
        Ok(())
    }
}

fn null_comparison(col: &Column, op: &str) -> FieldError {
    format!("{}.{op}: null is not a valid comparison value, use _is_null", col.name).into()
}

/// Appends one of the String-only text operators. False for operators it does
/// not own (they fall through to the generic ones).
///
/// Case handling: TiDB's LIKE/REGEXP follow the column collation, so
///   - the i-variants use a plain LIKE on *_ci columns (index-friendly) and
///     LOWER(col) LIKE LOWER(?) otherwise;
///   - the case-sensitive literal operators (_contains/_starts_with/
///     _ends_with) force the charset's _bin collation on *_ci columns.
///     _starts_with additionally keeps a plain `col LIKE ?` on the same
///     pattern, which the _bin match implies, so TiDB can still use the
///     column's (ci) index for a range scan.
///
/// `ci_collations` is false on clusters bootstrapped without the new
/// collation framework, where every *_ci collation compares as binary; every
/// column is then treated as case-sensitive.
///
/// The literal operators escape % and _ (and the escape character) in the
/// client's value and build the pattern here, binding `LIKE ?`, so
/// _starts_with stays an index range scan.
fn string_cond(
    col: &Column,
    col_ref: &str,
    op: &str,
    val: &Value,
    ci_collations: bool,
    out: &mut Condition,
) -> Result<bool, FieldError> {
    let (negate, base) = match op {
        "_nilike" => (true, "_ilike"),
        "_niregex" => (true, "_iregex"),
        op => (false, op),
    };
    // Where a literal operator's pattern is open: before and after.
    let literal = match base {
        "_ilike" | "_iregex" => None,
        "_contains" | "_icontains" => Some(("%", "%")),
        "_starts_with" | "_istarts_with" => Some(("", "%")),
        "_ends_with" | "_iends_with" => Some(("%", "")),
        _ => return Ok(false),
    };
    if val.is_null() {
        return Err(null_comparison(col, op));
    }
    let Value::Str(text) = val else {
        return Err(format!("{}.{op} expects a string", col.name).into());
    };
    let not = if negate { "NOT " } else { "" };
    if base == "_iregex" {
        let _ = write!(out.sql, "{not}REGEXP_LIKE({col_ref}, ?, 'i')");
        out.args.push(Value::Str(text.clone()));
        return Ok(true);
    }
    // '!' rather than '\' so the meaning does not depend on the
    // NO_BACKSLASH_ESCAPES sql_mode.
    let (pattern, escape) = match literal {
        Some((before, after)) => (Value::from(format!("{before}{}{after}", like_escape(text))), " ESCAPE '!'"),
        None => (Value::Str(text.clone()), ""),
    };
    let ci = base.starts_with("_i");
    let col_is_ci = ci_collations && col.collation.ends_with("_ci");
    let _ = if ci && col_is_ci {
        write!(out.sql, "{col_ref} {not}LIKE ?{escape}")
    } else if ci {
        write!(out.sql, "LOWER({col_ref}) {not}LIKE LOWER(?){escape}")
    } else if col_is_ci && plain_sql_name(&col.charset) {
        let charset = &col.charset;
        if base == "_starts_with" {
            out.args.push(pattern.clone());
            write!(out.sql, "({col_ref} LIKE ?{escape} AND {col_ref} COLLATE {charset}_bin LIKE ?{escape})")
        } else {
            write!(out.sql, "{col_ref} COLLATE {charset}_bin LIKE ?{escape}")
        }
    } else {
        write!(out.sql, "{col_ref} LIKE ?{escape}")
    };
    out.args.push(pattern);
    Ok(true)
}

/// Guards the charset and collation names spliced into SQL (they come from
/// information_schema, but are checked to be bare identifiers).
pub(crate) fn plain_sql_name(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

/// Makes `s` match literally inside a LIKE pattern that uses ESCAPE '!'.
fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        if matches!(c, '!' | '%' | '_') {
            out.push('!');
        }
        out.push(c);
    }
    out
}

/// Normalizes a coerced custom-operator argument for the driver.
fn bind_arg(scalar: &str, v: &Value) -> Value {
    if scalar == "JSON" { go_json(v).into() } else { v.clone() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::col;

    fn ci_col(name: &str) -> Column {
        Column { collation: "utf8mb4_general_ci".into(), ..col(name, "varchar(50)") }
    }

    #[test]
    fn like_wildcards_are_escaped() {
        for (text, want) in [
            ("plain", "plain"),
            ("50%", "50!%"),
            ("a_b", "a!_b"),
            ("wow!", "wow!!"),
            ("!%_", "!!!%!_"),
            (r"back\sl", r"back\sl"),
        ] {
            assert_eq!(like_escape(text), want);
        }
    }

    #[test]
    fn string_operators_render_per_collation() {
        let (bin, ci) = (col("title", "varchar(50)"), ci_col("email"));
        let literal = "c LIKE ? ESCAPE '!'";
        let lowered = "LOWER(c) LIKE LOWER(?) ESCAPE '!'";
        let forced = "c COLLATE utf8mb4_bin LIKE ? ESCAPE '!'";
        let both = "(c LIKE ? ESCAPE '!' AND c COLLATE utf8mb4_bin LIKE ? ESCAPE '!')";
        // Column, cluster honours *_ci collations, operator, value -> SQL, bound pattern.
        for (c, framework, op, val, sql, arg) in [
            (&bin, true, "_ilike", "%Ada%", "LOWER(c) LIKE LOWER(?)", "%Ada%"),
            (&bin, true, "_nilike", "a_", "LOWER(c) NOT LIKE LOWER(?)", "a_"),
            (&ci, true, "_ilike", "%ada%", "c LIKE ?", "%ada%"),
            (&ci, true, "_nilike", "%ada%", "c NOT LIKE ?", "%ada%"),
            (&bin, true, "_iregex", "^ad", "REGEXP_LIKE(c, ?, 'i')", "^ad"),
            (&bin, true, "_niregex", "^ad", "NOT REGEXP_LIKE(c, ?, 'i')", "^ad"),
            (&bin, true, "_contains", "50%_off", literal, "%50!%!_off%"),
            (&bin, true, "_starts_with", "Notes", literal, "Notes%"),
            (&bin, true, "_ends_with", "!", literal, "%!!"),
            (&bin, true, "_icontains", "TiDB", lowered, "%TiDB%"),
            (&bin, true, "_istarts_with", "no", lowered, "no%"),
            (&bin, true, "_iends_with", "_x", lowered, "%!_x"),
            (&ci, true, "_icontains", "ada", literal, "%ada%"),
            // A case-sensitive literal match on a _ci column forces the _bin
            // collation; _starts_with keeps a plain LIKE on the same pattern
            // so the ci index still gives a range scan.
            (&ci, true, "_starts_with", "Ada", both, "Ada%"),
            (&ci, true, "_contains", "x", forced, "%x%"),
            (&ci, true, "_ends_with", "x", forced, "%x"),
            // Without the new collation framework *_ci collations compare as
            // binary, so a _ci column is treated like any case-sensitive one.
            (&ci, false, "_ilike", "%ada%", "LOWER(c) LIKE LOWER(?)", "%ada%"),
            (&ci, false, "_nilike", "%ada%", "LOWER(c) NOT LIKE LOWER(?)", "%ada%"),
            (&ci, false, "_icontains", "ada", lowered, "%ada%"),
            (&ci, false, "_istarts_with", "ada", lowered, "ada%"),
            (&ci, false, "_iends_with", "ada", lowered, "%ada"),
            (&ci, false, "_starts_with", "Ada", literal, "Ada%"),
            (&ci, false, "_contains", "Ada", literal, "%Ada%"),
        ] {
            let mut out = Condition::default();
            assert!(string_cond(c, "c", op, &val.into(), framework, &mut out).expect(op));
            assert_eq!(out.sql, sql, "{op} on {} ({framework})", c.collation);
            assert_eq!(out.args, vec![Value::from(arg); sql.matches('?').count()], "{op}");
        }
        let mut out = Condition::default();
        for op in ["_eq", "_like", "_regex", "_in"] {
            let handled = string_cond(&bin, "c", op, &"x".into(), true, &mut out).expect(op);
            assert!(!handled, "{op} is generic");
        }
        for (val, want) in [
            (Value::Null, "title._ilike: null is not a valid comparison value, use _is_null"),
            (Value::Int(1), "title._ilike expects a string"),
        ] {
            let err = string_cond(&bin, "c", "_ilike", &val, true, &mut out).unwrap_err();
            assert_eq!(err.message, want);
        }
        assert!(out.sql.is_empty() && out.args.is_empty());
    }

    #[test]
    fn a_charset_that_is_no_plain_name_is_never_inlined() {
        let evil = Column { charset: "utf8mb4_bin) OR (1".into(), ..ci_col("email") };
        let mut out = Condition::default();
        assert!(string_cond(&evil, "c", "_contains", &"x".into(), true, &mut out).expect("handled"));
        assert_eq!(out.sql, "c LIKE ? ESCAPE '!'");
        for name in ["", "Utf8", "a b", "a'b", "a-b"] {
            assert!(!plain_sql_name(name), "{name:?}");
        }
        assert!(plain_sql_name("utf8mb4_0900_ai_ci"));
    }

    #[test]
    fn templates_keep_braces_in_literals() {
        let sql = |s: &str| Part::Sql(s.into());
        assert_eq!(
            split_template("JSON_EXTRACT({column}, '$.{x}') = {value}"),
            [sql("JSON_EXTRACT("), Part::Column, sql(", '$.{x}') = "), Part::Value, sql("")]
        );
        assert_eq!(split_template("é{"), [sql("é{")]);
    }

    #[test]
    fn custom_operators_are_validated() {
        let op = |name: &str, argument: &str, sql: &str| CustomOperator {
            name: name.into(),
            argument: argument.into(),
            sql: sql.into(),
            ..Default::default()
        };
        let err = |o| compile_custom_ops(&[o]).unwrap_err();
        assert_eq!(
            err(op("_ilike", "String", "{column} = {value}")),
            r#"custom operator "_ilike" collides with a built-in operator"#
        );
        assert_eq!(
            err(op("_x", "Text", "{column} = {value}")),
            r#"custom operator "_x": unknown argument scalar "Text""#
        );
        assert!(err(op("_x", "Int", "1 = 1")).starts_with(r#"custom operator "_x": "#));
        // Without applies_to the operator is for columns of its argument type.
        let (ops, order) = compile_custom_ops(&[op("_x", "Int", "{column} = {value}")]).expect("valid");
        assert_eq!(order, ["_x".into()]);
        assert_eq!(ops["_x"].applies_to, ["Int"]);
    }

    #[test]
    fn only_errors_about_the_filter_itself_reject_it() {
        let server = |code| DbError::Server { code, state: "HY000".into(), message: "m".into() };
        for code in [1052, 1054, 1064, 1109, 1111, 1142, 1143, 1146, 1241, 1247, 1248, 1305, 1582, 1583, 1630] {
            assert!(filter_rejected(&server(code)), "{code}");
        }
        // Lock wait, TiKV timeout, network trouble, deadline.
        assert!(!filter_rejected(&server(1205)) && !filter_rejected(&server(9002)));
        assert!(!filter_rejected(&DbError::Unavailable("read: i/o timeout".into())));
        assert!(!filter_rejected(&DbError::Other("context deadline exceeded".into())));
    }
}
