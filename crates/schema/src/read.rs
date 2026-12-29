//! Reading rows: SQL generation for lists, keyset pages, relationship batches
//! and counts, and the root fields built on them.

use gqlgate_graphql::fast::HashMap;
use std::borrow::Cow;
use std::sync::Arc;

use chrono::NaiveDateTime;
use futures::future::BoxFuture;
use gqlgate_catalog::Column;
use gqlgate_config::quote;
use gqlgate_db::{DbError, Queryer};
use gqlgate_graphql::gofmt::format_value;
use gqlgate_graphql::{
    Args, Cost, ExecContext, FieldDef, FieldError, InputValueDef, Map, ObjectDef, ResolveInfo, Resolved, Resolver, Row,
    TypeRef, Value,
};
use gqlgate_rbac::{Identity, OpAccess};

use crate::cursor::{cursor_key, cursor_shape, decode_cursor, encode_cursor, keyset_condition};
use crate::errors::{internal_error, invalid_input, permission_error};
use crate::limits::count_rows;
use crate::loader::{KeyIndex, KeySig, RowKey};
use crate::runtime::{Projection, RoleView, TableInfo, identity};
use crate::scalars::{Converter, bind_value, convert_value, converter, scalar_for};
use crate::sql::{Condition, combine, in_condition, quote_ident, quoted_list};

/// The standard arguments of every list-returning field.
#[derive(Clone, Debug, Default)]
pub(crate) struct ListArgs {
    pub where_: Option<Arc<Map>>,
    pub order_by: Vec<Value>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

impl ListArgs {
    pub fn from_args(args: &Map) -> Self {
        Self {
            where_: where_arg(args).cloned(),
            order_by: args.get("order_by").and_then(Value::as_list).map(<[Value]>::to_vec).unwrap_or_default(),
            limit: args.get("limit").and_then(Value::as_i64),
            offset: args.get("offset").and_then(Value::as_i64),
        }
    }
}

/// The `where` argument of a field.
pub(crate) fn where_arg(args: &Map) -> Option<&Arc<Map>> {
    match args.get("where") {
        Some(Value::Map(m)) => Some(m),
        _ => None,
    }
}

/// Renders an operation's row-level filter for the current identity.
pub(crate) fn rbac_cond(oa: &OpAccess, id: &Identity) -> Result<Option<Condition>, FieldError> {
    let Some(filter) = &oa.filter else { return Ok(None) };
    let (sql, args) = filter.sql(&id.claims).map_err(permission_error)?;
    Ok(Some(Condition { sql, args }))
}

/// Translates an order_by argument ([{field: asc|desc}, ...]) into the
/// comma-separated column list for an ORDER BY (no keyword prefix). Within one
/// object, keys are ordered by table ordinal (GraphQL input objects are
/// unordered); use one object per column for explicit multi-key ordering.
pub(crate) fn order_columns(ti: &TableInfo, order_by: &[Value]) -> Result<String, FieldError> {
    let mut parts = Vec::new();
    for item in order_by {
        let Value::Map(m) = item else { return Err(invalid_input("order_by entries must be objects")) };
        let mut keys: Vec<(&Column, &str)> = Vec::with_capacity(m.len());
        for (field, dir) in m.iter().filter(|(_, d)| !d.is_null()) {
            // Checked again, not only through the input type: the order of
            // rows reveals a hidden column's values too.
            let readable = |c: &&Arc<Column>| ti.access.select.as_ref().is_some_and(|s| s.column_set.contains(&c.name));
            let Some(col) = ti.field_to_col.get(field).filter(readable) else {
                return Err(invalid_input(format!("unknown order_by column {}", quote(field))));
            };
            match dir {
                Value::Str(d) if matches!(&**d, "ASC" | "DESC") => keys.push((col, d)),
                _ => return Err(invalid_input(format!("order_by.{field} must be asc or desc"))),
            }
        }
        keys.sort_by_key(|(c, _)| c.ordinal);
        parts.extend(keys.into_iter().map(|(c, dir)| format!("{} {dir}", quote_ident(&c.name))));
    }
    Ok(parts.join(", "))
}

/// [`order_columns`] with the leading " ORDER BY " (empty when no keys).
pub(crate) fn order_sql(ti: &TableInfo, order_by: &[Value]) -> Result<String, FieldError> {
    let cols = order_columns(ti, order_by)?;
    Ok(if cols.is_empty() { cols } else { format!(" ORDER BY {cols}") })
}

/// The ORDER BY column list of the ROW_NUMBER window: the requested order_by
/// if any, otherwise the primary key, otherwise a declared key (views, keyless
/// tables), otherwise the join columns (so the window is always well-defined).
pub(crate) fn window_order<S: AsRef<str>>(
    ti: &TableInfo,
    order_by: &[Value],
    join_cols: &[S],
) -> Result<String, FieldError> {
    let cols = order_columns(ti, order_by)?;
    Ok(if !cols.is_empty() {
        cols
    } else if !ti.table.primary_key.is_empty() {
        quoted_list(&ti.table.primary_key)
    } else if !ti.model.read_key.is_empty() {
        quoted_list(&ti.model.read_key)
    } else {
        quoted_list(join_cols)
    })
}

/// Orders by the read key ascending: the primary key (the clustered-index
/// order in TiDB, so it is a range scan, not a sort) or a declared logical key
/// (on a view this may sort).
pub(crate) fn read_key_order(ti: &TableInfo) -> String {
    let parts: Vec<String> = ti.model.read_key.iter().map(|c| format!("{} ASC", quote_ident(c))).collect();
    format!(" ORDER BY {}", parts.join(", "))
}

/// Keeps rows whose (logical) read key has a NULL out of a connection: a
/// cursor cannot seek past a NULL. A real primary key is never NULL, so it
/// adds nothing there.
pub(crate) fn read_key_not_null(ti: &TableInfo) -> Option<Condition> {
    if !ti.model.logical_key {
        return None;
    }
    let nullable = ti.model.read_key.iter().filter(|c| ti.table.column(c).is_some_and(|c| c.nullable));
    let parts: Vec<String> = nullable.map(|c| format!("{} IS NOT NULL", quote_ident(c))).collect();
    (!parts.is_empty()).then(|| Condition::new(parts.join(" AND "), Vec::new()))
}

/// The equality condition on the given key columns from field arguments
/// (by_pk and _by_<unique key> fields).
pub(crate) fn key_cond<S: AsRef<str>>(ti: &TableInfo, cols: &[S], args: &Map) -> Result<Condition, FieldError> {
    let mut parts = Vec::with_capacity(cols.len());
    let mut vals = Vec::with_capacity(cols.len());
    for name in cols.iter().map(AsRef::as_ref) {
        let field = ti.col_to_field.get(name).map_or(name, |f| &**f);
        let arg = args.get(field).filter(|v| !v.is_null());
        let (Some(col), Some(v)) = (ti.table.column(name), arg) else {
            return Err(invalid_input(format!("missing key argument {}", quote(field))));
        };
        parts.push(format!("{} = ?", quote_ident(name)));
        vals.push(bind_value(col, v).map_err(invalid_input)?);
    }
    Ok(Condition::new(parts.join(" AND "), vals))
}

/// The condition that continues a connection after the key values of a cursor.
/// Cursors carry them as text: a timestamp's zone suffix is cut off here (the
/// database would warn about it) and a boolean becomes one again ('true' would
/// compare as 0 and return the same page forever).
pub(crate) fn seek_condition(ti: &TableInfo, keys: Vec<Value>) -> Condition {
    let typed = |(name, v): (&Arc<str>, Value)| {
        let (Value::Str(s), Some(col)) = (&v, ti.table.column(name)) else { return v };
        match &*scalar_for(col).name {
            "Boolean" => match &**s {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => v,
            },
            scalar @ ("DateTime" | "Date") => {
                let time = s.strip_suffix(" +0000 UTC");
                match time.and_then(|t| NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S%.f").ok()) {
                    Some(t) if scalar == "Date" => Value::Date(t.date()),
                    Some(t) => Value::DateTime(t),
                    None => v,
                }
            }
            _ => v,
        }
    };
    let cols = &ti.model.read_key;
    keyset_condition(cols, cols.iter().zip(keys).map(typed).collect())
}

impl RoleView {
    /// The effective limit and offset for a list request: the default applied,
    /// clamped to the configured maximum.
    pub(crate) fn page_bounds(&self, la: &ListArgs) -> Result<(i64, i64), FieldError> {
        let limit = self.page_size("limit", la.limit)?;
        let offset = la.offset.unwrap_or(0);
        if offset < 0 {
            return Err(invalid_input("offset must be >= 0"));
        }
        Ok((limit, offset))
    }

    /// The effective value of a page size argument called `name`.
    pub(crate) fn page_size(&self, name: &str, requested: Option<i64>) -> Result<i64, FieldError> {
        let n = requested.unwrap_or_else(|| self.default_page_size());
        if n < 0 {
            return Err(invalid_input(format!("{name} must be >= 0")));
        }
        Ok(n.min(self.max_page_size()))
    }

    pub(crate) fn limit_clause(&self, la: &ListArgs) -> Result<(&'static str, Vec<Value>), FieldError> {
        let (limit, offset) = self.page_bounds(la)?;
        Ok(if offset > 0 {
            (" LIMIT ? OFFSET ?", vec![limit.into(), offset.into()])
        } else {
            (" LIMIT ?", vec![limit.into()])
        })
    }

    /// The role's select access to a table.
    pub(crate) fn select_access<'t>(&self, ti: &'t TableInfo) -> Result<&'t OpAccess, FieldError> {
        ti.access.select.as_deref().ok_or_else(|| {
            permission_error(format!(
                "select on {} is not permitted for role {}",
                quote(&ti.table.name),
                quote(&self.role)
            ))
        })
    }

    /// The conditions every read of a table is subject to: the client's
    /// `where`, and the role's row filter.
    fn read_conds(
        &self,
        ti: &TableInfo,
        id: &Identity,
        where_: Option<&Map>,
    ) -> Result<[Option<Condition>; 2], FieldError> {
        let sel = self.select_access(ti)?;
        let user = where_.map(|w| self.where_sql(ti, w, id)).transpose()?;
        Ok([user, rbac_cond(sel, id)?])
    }

    /// Executes a role-scoped SELECT. Every caller returns all of the rows to
    /// the client, so they are charged to the request here.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_select(
        &self,
        ctx: &ExecContext,
        ti: &TableInfo,
        proj: &Projection,
        id: &Identity,
        la: &ListArgs,
        extra: Option<Condition>,
        single: bool,
    ) -> Result<Vec<Row>, FieldError> {
        let [user, filter] = self.read_conds(ti, id, la.where_.as_deref())?;
        let where_ = combine([user, filter, extra]);
        let order = order_sql(ti, &la.order_by)?;
        let (limit, limit_args) = if single { (" LIMIT 1", Vec::new()) } else { self.limit_clause(la)? };
        let (list, pad) = select_list(proj);
        let sql = format!("SELECT {list} FROM {} WHERE {}{order}{limit}", self.qualified(&ti.table), where_.sql);
        let mut args = where_.args;
        args.extend(limit_args);
        let (rows, _) = self.scan_rows(self.db()?.into(), proj, pad, &sql, &args).await?;
        count_rows(ctx, rows.len())?;
        Ok(rows)
    }

    /// Fetches one keyset page: rows matching `where_` (and the role filter)
    /// that sort after the cursor, in key order, up to limit. The caller
    /// passes page size + 1 to detect whether another page follows, and
    /// charges the rows it keeps.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_keyset_page(
        &self,
        ti: &TableInfo,
        proj: &Projection,
        id: &Identity,
        where_: Option<&Map>,
        after: Option<Condition>,
        limit: i64,
    ) -> Result<Vec<Row>, FieldError> {
        let [user, filter] = self.read_conds(ti, id, where_)?;
        let cond = combine([user, filter, read_key_not_null(ti), after]);
        let (list, pad) = select_list(proj);
        let sql = format!(
            "SELECT {list} FROM {} WHERE {}{} LIMIT ?",
            self.qualified(&ti.table),
            cond.sql,
            read_key_order(ti)
        );
        let mut args = cond.args;
        args.push(limit.into());
        Ok(self.scan_rows(self.db()?.into(), proj, pad, &sql, &args).await?.0)
    }

    /// The batched form used by relationship loaders: selects rows whose
    /// `join_cols` match any of the given key tuples, applying the role's row
    /// filter and (for to-many relations) the field's where/order_by, so one
    /// query serves every parent row. All key values are bound as parameters.
    /// The rows come back bucketed by the signature of the key(s) they match
    /// (see [`KeyIndex`]: character keys match by collation, as the IN did),
    /// each bucket in the requested order, so the caller only slices each
    /// parent's page.
    ///
    /// `per_key_limit` bounds how many rows are fetched PER parent key via a
    /// ROW_NUMBER() window (None = unbounded, used by to-one where each key
    /// yields one row). Without it a nested to-many query could pull an entire
    /// child table into memory; with it the batch is capped at
    /// keys * per_key_limit rows.
    ///
    /// The join columns need not be readable for the role: they are matched
    /// against parent values the role can already read and never returned.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_select_by_keys<S: AsRef<str>>(
        &self,
        ti: &TableInfo,
        proj: &Projection,
        id: &Identity,
        join_cols: &[S],
        keys: &[Vec<Value>],
        where_: Option<&Map>,
        order_by: &[Value],
        per_key_limit: Option<i64>,
    ) -> Result<HashMap<KeySig, Vec<Row>>, FieldError> {
        let [user, filter] = self.read_conds(ti, id, where_)?;
        let cond = combine([Some(in_condition(join_cols, keys)), user, filter]);
        let order = order_sql(ti, order_by)?;
        let index = KeyIndex::new(ti, join_cols)?;

        // What a row is matched by rides along after the projection: the
        // collation weights of character join columns, then the join columns
        // the projection lacks.
        let weights = index.weight_exprs();
        let missing: Vec<&str> =
            join_cols.iter().map(AsRef::as_ref).filter(|c| proj.shape.position(c).is_none()).collect();
        let mut inner = proj.select_list.clone();
        let mut outer = proj.select_list.clone();
        let extras = weights
            .iter()
            .enumerate()
            .map(|(i, w)| (w.clone(), format!("`__gqlgate_kw{i}`")))
            .chain(missing.iter().enumerate().map(|(i, c)| (quote_ident(c), format!("`__gqlgate_kc{i}`"))));
        for (expr, alias) in extras {
            push_item(&mut inner, &format!("{expr} AS {alias}"));
            push_item(&mut outer, &alias);
        }

        let table = self.qualified_for_lookup(&ti.table, join_cols);
        let mut extra = weights.len() + missing.len();
        let mut args = cond.args;
        let sql = match per_key_limit {
            Some(0) => return Ok(HashMap::default()),
            Some(n) => {
                // Rank rows within each parent partition and keep only the
                // first n. The rank comes along and orders each bucket, which
                // spares the database sorting the joint result.
                let window = window_order(ti, order_by, join_cols)?;
                push_item(
                    &mut inner,
                    &format!(
                        "ROW_NUMBER() OVER (PARTITION BY {} ORDER BY {window}) AS __gqlgate_rn",
                        quoted_list(join_cols)
                    ),
                );
                push_item(&mut outer, "__gqlgate_rn");
                extra += 1;
                args.push(n.into());
                format!(
                    "SELECT {outer} FROM (SELECT {inner} FROM {table} WHERE {}) AS __gqlgate_w WHERE __gqlgate_rn <= ?",
                    cond.sql
                )
            }
            None => {
                if inner.is_empty() {
                    inner.push('1');
                    extra += 1;
                }
                format!("SELECT {inner} FROM {table} WHERE {}{order}", cond.sql)
            }
        };
        let (rows, extras) = self.scan_rows(self.db()?.into(), proj, extra, &sql, &args).await?;

        let mut row_keys = Vec::with_capacity(rows.len());
        let mut ranks = Vec::with_capacity(rows.len());
        // Without extra values there is nothing per row.
        let extras = extras.into_iter().chain(std::iter::repeat_with(Vec::new));
        for (row, extra) in rows.iter().zip(extras) {
            let mut extra = extra.into_iter();
            let weights = extra.by_ref().take(weights.len()).collect();
            let mut vals = Vec::with_capacity(join_cols.len());
            for name in join_cols.iter().map(AsRef::as_ref) {
                vals.push(match (row.get(name), ti.table.column(name)) {
                    (Some(v), _) => v.clone(),
                    (None, Some(col)) => {
                        let v = extra.next().unwrap_or_default();
                        convert_value(col, v).map_err(|e| self.db_err(DbError::Other(e)))?
                    }
                    (None, None) => Value::Null,
                });
            }
            row_keys.push(RowKey { vals, weights });
            ranks.push(if per_key_limit.is_some() { extra.next().and_then(|v| v.as_i64()).unwrap_or(0) } else { 0 });
        }
        let mut pairs = index.match_rows(self, keys, &row_keys).await?;
        // Stable: without ranks the rows stay in the order they came in.
        pairs.sort_by_key(|(r, _)| ranks.get(*r).copied().unwrap_or(0));

        let sigs: Vec<KeySig> = keys.iter().map(|k| KeySig::of(k)).collect();
        let mut out: HashMap<KeySig, Vec<Row>> = HashMap::with_capacity_and_hasher(keys.len(), Default::default());
        for (r, k) in pairs {
            if let (Some(row), Some(sig)) = (rows.get(r), sigs.get(k)) {
                match out.get_mut(sig) {
                    Some(bucket) => bucket.push(row.clone()),
                    None => {
                        out.insert(sig.clone(), vec![row.clone()]);
                    }
                }
            }
        }
        Ok(out)
    }

    pub(crate) async fn run_count(
        &self,
        ti: &TableInfo,
        id: &Identity,
        where_: Option<&Map>,
        extra: Option<Condition>,
    ) -> Result<i64, FieldError> {
        let [user, filter] = self.read_conds(ti, id, where_)?;
        let cond = combine([user, filter, extra]);
        self.query_count(&format!("SELECT COUNT(*) FROM {} WHERE {}", self.qualified(&ti.table), cond.sql), &cond.args)
            .await
    }

    /// Runs a query returning one COUNT.
    pub(crate) async fn query_count(&self, sql: &str, args: &[Value]) -> Result<i64, FieldError> {
        self.log_sql(sql, args);
        let found = self.db()?.query(sql, args).await.map_err(|e| self.db_err(e))?;
        let count = found.rows.first().and_then(|r| r.first()).and_then(Value::as_i64);
        count.ok_or_else(|| self.db_err(DbError::Other("COUNT returned no integer".into())))
    }

    /// Executes a SELECT listing the projected columns, converting each value
    /// for its resolver, plus `extra` raw values after them (e.g. key
    /// weights); those are returned per row, unconverted (none if `extra` is 0). `q` is the pool, or
    /// a mutation's transaction.
    pub(crate) async fn scan_rows(
        &self,
        q: Queryer<'_>,
        proj: &Projection,
        extra: usize,
        sql: &str,
        args: &[Value],
    ) -> Result<(Vec<Row>, Vec<Vec<Value>>), FieldError> {
        self.log_sql(sql, args);
        let found = q.query(sql, args).await.map_err(|e| self.db_err(e))?;
        let converters: Vec<Converter> = proj.cols.iter().map(|c| converter(c)).collect();
        let mut rows = Vec::with_capacity(found.rows.len());
        let mut extras = Vec::with_capacity(if extra > 0 { found.rows.len() } else { 0 });
        for mut vals in found.rows {
            if vals.len() != proj.cols.len() + extra {
                let e = format!("expected {} columns, got {}", proj.cols.len() + extra, vals.len());
                return Err(self.db_err(DbError::Other(e)));
            }
            if extra > 0 {
                extras.push(vals.split_off(proj.cols.len()));
            }
            for ((v, col), convert) in vals.iter_mut().zip(&proj.cols).zip(&converters) {
                *v = convert(col, std::mem::take(v)).map_err(|e| self.db_err(DbError::Other(e)))?;
            }
            rows.push(Row::new(proj.shape.clone(), vals));
        }
        Ok((rows, extras))
    }

    /// Logs a statement (server.debug only: the arguments are user data).
    pub(crate) fn log_sql(&self, sql: &str, args: &[Value]) {
        if self.shared.cfg.server.debug && tracing::enabled!(tracing::Level::DEBUG) {
            let args = format_value(&Value::list(args.to_vec()));
            tracing::debug!(role = &*self.role, query = sql, args, "sql");
        }
    }
}

/// The SELECT list of a projection and the number of extra values it reads:
/// one when no column is needed at all (`{ logs_list { __typename } }` on a
/// table without a key), as the list cannot be empty.
pub(crate) fn select_list(proj: &Projection) -> (Cow<'_, str>, usize) {
    if proj.cols.is_empty() { (Cow::Borrowed("1"), 1) } else { (Cow::Borrowed(&proj.select_list), 0) }
}

fn push_item(list: &mut String, item: &str) {
    if !list.is_empty() {
        list.push_str(", ");
    }
    list.push_str(item);
}

// --- root fields -----------------------------------------------------------

/// One row by its primary key, declared key or a unique key.
pub(crate) fn by_key_field(rv: &Arc<RoleView>, ti: &Arc<TableInfo>, cols: &[Arc<str>]) -> FieldDef {
    let (view, table, key) = (rv.clone(), ti.clone(), cols.to_vec());
    let resolver = Resolver::new(move |p| {
        let (rv, ti) = (view.clone(), table.clone());
        let started = identity(p.ctx).and_then(|id| Ok((id, key_cond(&ti, &key, p.args)?)));
        let (id, cond) = match started {
            Ok(s) => s,
            Err(e) => return Resolved::err(e),
        };
        let proj = rv.projection(p.ctx, &p.info, &ti);
        let ctx = p.ctx.clone();
        Resolved::defer(async move {
            let rows = rv.run_select(&ctx, &ti, &proj, &id, &ListArgs::default(), Some(cond), true).await?;
            Ok(rows.into_iter().next().into())
        })
    });
    let mut def = FieldDef::new(ti.object_type(), resolver).costs(Cost::Read);
    def.args = ti.key_args(cols);
    def
}

/// `<t>_list(limit, where)`: rows of a table or view the role has no usable
/// key for (none at all, or one it cannot read), so no cursor can page through
/// it. It returns at most `limit` rows in no particular order; there is
/// deliberately no offset and no order_by: narrow it with `where`.
pub(crate) fn list_field(rv: &Arc<RoleView>, ti: &Arc<TableInfo>) -> FieldDef {
    let (view, table) = (rv.clone(), ti.clone());
    let resolver = Resolver::new(move |p| {
        let (rv, ti) = (view.clone(), table.clone());
        let id = match identity(p.ctx) {
            Ok(id) => id,
            Err(e) => return Resolved::err(e),
        };
        let la = ListArgs {
            where_: where_arg(p.args).cloned(),
            limit: p.args.get("limit").and_then(Value::as_i64),
            ..Default::default()
        };
        let proj = rv.projection(p.ctx, &p.info, &ti);
        let ctx = p.ctx.clone();
        Resolved::defer(async move {
            let rows = rv.run_select(&ctx, &ti, &proj, &id, &la, None, false).await?;
            Ok(rows_value(rows))
        })
    });
    let tn = &ti.table.name;
    FieldDef::new(ti.object_type().non_null().list().non_null(), resolver)
        .costs(Cost::Page("limit"))
        .describe(format!(
            "Up to `limit` rows of {tn} matching the filter, in no particular order ({tn} has no key this role can \
             page on, so there is no cursor)."
        ))
        .arg("limit", int_arg("Max rows (defaults to default_page_size, clamped to max_page_size)."))
        .arg("where", ti.where_arg())
}

fn int_arg(description: &str) -> InputValueDef {
    InputValueDef::new(TypeRef::named("Int")).describe(description)
}

/// A list of rows as a resolver result.
pub(crate) fn rows_value(rows: Vec<Row>) -> Value {
    Value::list(rows.into_iter().map(Value::Row).collect())
}

/// The arguments `first` and `after` of every connection field.
pub(crate) fn page_input_args() -> Args {
    let after =
        InputValueDef::new(TypeRef::named("String")).describe("Cursor from a previous page's page_info.end_cursor.");
    [
        ("first".into(), int_arg("Page size (defaults to default_page_size, clamped to max_page_size).")),
        ("after".into(), after),
    ]
    .into_iter()
    .collect()
}

/// Runs the COUNT behind a connection's total_count.
pub(crate) type CountFn = Box<dyn Fn() -> BoxFuture<'static, Result<i64, FieldError>> + Send + Sync>;

/// One page of a connection: the source of its object type.
struct Page {
    nodes: Value,
    page_info: Value,
    count: CountFn,
}

/// What a connection field was asked for: its page size, cursor and shape.
pub(crate) struct PageRequest {
    pub first: i64,
    pub after: Option<Condition>,
    /// Neither `nodes` nor `page_info` is selected: the page itself need not
    /// be read.
    pub count_only: bool,
    shape: String,
}

impl PageRequest {
    /// `shape` binds the cursor to the query, its arguments and filter;
    /// reusing one across a different filter is rejected rather than
    /// mispaging.
    pub fn new(
        rv: &RoleView,
        ti: &TableInfo,
        args: &Map,
        info: &ResolveInfo<'_>,
        shape: String,
    ) -> Result<Self, FieldError> {
        let first = rv.page_size("first", args.get("first").and_then(Value::as_i64))?;
        let after = match args.get("after") {
            Some(Value::Str(a)) if !a.is_empty() => {
                Some(seek_condition(ti, decode_cursor(a, &shape, ti.model.read_key.len())?))
            }
            _ => None,
        };
        let count_only = !info.selected().iter().any(|f| matches!(&*f.name.value, "nodes" | "page_info"));
        Ok(Self { first, after, count_only, shape })
    }

    /// The connection's source from the rows of its page, which were fetched
    /// with a limit of `first + 1`: the extra row tells whether another page
    /// follows, without a COUNT.
    pub fn page(
        &self,
        ctx: &ExecContext,
        ti: &TableInfo,
        mut rows: Vec<Row>,
        count: CountFn,
    ) -> Result<Value, FieldError> {
        let first = self.first as usize;
        // Also for a zero-size page (first: 0, fetched with a limit of 1):
        // its end_cursor is null, and `after: null` starts at the first row,
        // which is the page that follows.
        let has_next = rows.len() > first;
        rows.truncate(first);
        count_rows(ctx, rows.len())?;
        let end_cursor = match rows.last() {
            None => Value::Null,
            Some(last) => {
                let key = |c: &Arc<str>| {
                    let missing = || internal_error(format!("internal error: key column {c:?} was not read"));
                    last.get(c).map(cursor_key).ok_or_else(missing)
                };
                let keys = ti.model.read_key.iter().map(key).collect::<Result<Vec<_>, _>>()?;
                encode_cursor(&keys, &self.shape).into()
            }
        };
        let info: Map = [("has_next_page".into(), has_next.into()), ("end_cursor".into(), end_cursor)].into();
        Ok(Value::any(Page { nodes: rows_value(rows), page_info: info.into(), count }))
    }
}

/// `<t>_connection(first, after, where)`, the cursor-paginated view. The
/// client walks pages by passing the previous page's page_info.end_cursor back
/// as `after`, never touching offsets. It uses KEYSET pagination on the
/// clustered primary key (a range scan, no sort, constant cost per page over
/// billions of rows), so results come back in key order with no arbitrary
/// ORDER BY. The caller checks that the role can read the whole key, which the
/// cursor carries. total_count is a separate field, so COUNT only runs when
/// the client selects it.
pub(crate) fn connection_field(rv: &Arc<RoleView>, ti: &Arc<TableInfo>) -> FieldDef {
    let (view, table) = (rv.clone(), ti.clone());
    let resolver = Resolver::new(move |p| {
        let (rv, ti) = (view.clone(), table.clone());
        let where_ = where_arg(p.args).cloned();
        let started = identity(p.ctx).and_then(|id| {
            let shape = cursor_shape(&ti.table.name, where_.as_deref());
            Ok((id, PageRequest::new(&rv, &ti, p.args, &p.info, shape)?))
        });
        let (id, mut req) = match started {
            Ok(s) => s,
            Err(e) => return Resolved::err(e),
        };
        let proj = rv.projection(p.ctx, &p.info, &ti);
        let ctx = p.ctx.clone();
        Resolved::defer(async move {
            let rows = if req.count_only {
                // A bad filter is this field's error either way.
                rv.read_conds(&ti, &id, where_.as_deref())?;
                Vec::new()
            } else {
                let after = req.after.take();
                rv.run_keyset_page(&ti, &proj, &id, where_.as_deref(), after, req.first + 1).await?
            };
            let table = ti.clone();
            let count: CountFn = Box::new(move || {
                let (rv, ti, id, where_) = (rv.clone(), table.clone(), id.clone(), where_.clone());
                Box::pin(async move { rv.run_count(&ti, &id, where_.as_deref(), read_key_not_null(&ti)).await })
            });
            req.page(&ctx, &ti, rows, count)
        })
    });
    let mut def = FieldDef::new(TypeRef::Named(ti.connection_name()).non_null(), resolver)
        .costs(Cost::Page("first"))
        .describe(format!(
            "Keyset cursor-paginated {}: read nodes + page_info; pass page_info.end_cursor as `after` for the \
             next page.",
            ti.table.name
        ));
    def.args = page_input_args();
    def.arg("where", ti.where_arg())
}

/// A connection object over the rows of `what` (for its description): nodes,
/// page_info and total_count, read from the [`Page`] its field returned.
pub(crate) fn connection_type(name: impl Into<Arc<str>>, what: &str, node: TypeRef, count: TypeRef) -> ObjectDef {
    let part = |get: fn(&Page) -> &Value| {
        Resolver::new(move |p| Resolved::ok(p.source.downcast_ref::<Page>().map(get).cloned().unwrap_or_default()))
    };
    let total = Resolver::new(|p| {
        let Some(page) = p.source.downcast::<Page>() else { return Resolved::ok(0_i64) };
        let ctx = p.ctx.clone();
        Resolved::defer(async move {
            let _permit = ctx.io_permit().await;
            (page.count)().await.map(Value::Int)
        })
    });
    let fields = [
        (
            "nodes",
            FieldDef::new(node.non_null().list().non_null(), part(|p| &p.nodes)).describe("The rows in this page."),
        ),
        (
            "page_info",
            FieldDef::new(TypeRef::named("page_info").non_null(), part(|p| &p.page_info))
                .describe("Whether more rows follow and the cursor to resume after."),
        ),
        (
            "total_count",
            FieldDef::new(count.non_null(), total).describe(
                "Total rows matching the filter across all pages. Runs a COUNT only when selected — can be slow on \
                 very large tables.",
            ),
        ),
    ];
    ObjectDef {
        name: name.into(),
        description: Some(format!("A page of {what} rows with cursor-pagination metadata.")),
        fields: fields.into_iter().map(|(n, f)| (n.into(), f)).collect(),
        ..Default::default()
    }
}

/// The cursor-pagination metadata, shared by every connection.
pub(crate) fn page_info_type() -> ObjectDef {
    let fields = [
        (
            "has_next_page",
            FieldDef::key(TypeRef::named("Boolean").non_null(), "has_next_page")
                .describe("True when more rows exist after this page."),
        ),
        (
            "end_cursor",
            FieldDef::key(TypeRef::named("String"), "end_cursor").describe(
                "Opaque cursor for the last row; pass as `after` to fetch the next page. Null on an empty page.",
            ),
        ),
    ];
    ObjectDef {
        name: "page_info".into(),
        description: Some(
            "Cursor-pagination metadata: whether more rows follow, and the cursor to resume after.".into(),
        ),
        fields: fields.into_iter().map(|(n, f)| (n.into(), f)).collect(),
        ..Default::default()
    }
}
