//! Aggregates: `<t>_aggregate(where) { count sum{..} avg{..} min{..} max{..}
//! count_columns{..} count_distinct{..} approx_count_distinct{..} stddev{..}
//! stddev_pop{..} stddev_samp{..} variance{..} var_pop{..} var_samp{..} }`, and
//! the same result type on every array relationship as
//! `<rel>_aggregate(where)`. The resolver inspects the selection set and runs
//! ONE SELECT computing only the aggregates actually requested, so `{ count }`
//! never triggers a SUM over billions of rows. Nested (relationship)
//! aggregates run one GROUP BY query per batch of parent rows.

use std::collections::BTreeMap;

use gqlgate_graphql::fast::HashMap;
use std::sync::Arc;

use gqlgate_catalog::Column;
use gqlgate_config::{COUNT_TYPE_BIG_INT, Config};
use gqlgate_db::DbError;
use gqlgate_graphql::ast::Field;
use gqlgate_graphql::gofmt::parse_float;
use gqlgate_graphql::{
    Cost, FieldDef, FieldError, Map, ObjectDef, ResolveInfo, ResolveParams, Resolved, Resolver, TypeDef, TypeRef, Value,
};
use gqlgate_rbac::Identity;
use parking_lot::Mutex;

use crate::cursor::go_json;
use crate::loader::{KeyIndex, KeySig, LoaderSet, RelLoader, RowKey, loader_key, parent_key};
use crate::read::rbac_cond;
use crate::runtime::{RelInfo, RoleView, TableInfo, identity};
use crate::scalars::{bigint, convert_value, decimal, float, int, scalar_for, type_of};
use crate::sql::{Condition, combine, in_condition, quote_ident, quoted_list};

/// Whether a column can be summed/averaged.
fn is_numeric(c: &Column) -> bool {
    matches!(
        &*c.data_type,
        "tinyint"
            | "smallint"
            | "mediumint"
            | "int"
            | "integer"
            | "bigint"
            | "decimal"
            | "numeric"
            | "float"
            | "double"
            | "real"
            | "year"
            | "bit"
    )
}

/// Whether a column takes the statistical aggregates (stddev/variance):
/// numeric, minus BIT (a bit string, not a quantity).
fn is_stat_numeric(c: &Column) -> bool {
    is_numeric(c) && c.data_type != "bit"
}

/// Whether COUNT(DISTINCT col) and APPROX_COUNT_DISTINCT(col) are offered on a
/// column. JSON, VECTOR and the BLOB/TEXT families are left out: comparing
/// whole documents/vectors/large values is unusual semantics and very
/// expensive on big tables.
fn is_distinct_countable(c: &Column) -> bool {
    !matches!(
        &*c.data_type,
        "json"
            | "vector"
            | "tinyblob"
            | "blob"
            | "mediumblob"
            | "longblob"
            | "tinytext"
            | "text"
            | "mediumtext"
            | "longtext"
    )
}

fn any_column(_: &Column) -> bool {
    true
}

/// The type and conversion of an aggregate's results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Out {
    /// An exact Decimal.
    Sum,
    Float,
    /// The column's own scalar.
    Column,
    /// A row count: 0 over no rows, where the others are null.
    Count,
}

/// One per-column aggregate bucket of `<t>_aggregate_result`: the `sum` in
/// `sum { views }`. Each bucket becomes a `<t>_<name>_fields` object with one
/// field per role-readable column it applies to.
struct AggFunc {
    /// The GraphQL field name.
    name: &'static str,
    /// The type is `<t>_<stem>_fields`.
    stem: &'static str,
    desc: &'static str,
    /// The SQL up to the column reference; a ")" follows it.
    open: &'static str,
    applies: fn(&Column) -> bool,
    out: Out,
}

const fn func(
    name: &'static str,
    open: &'static str,
    applies: fn(&Column) -> bool,
    out: Out,
    desc: &'static str,
) -> AggFunc {
    AggFunc { name, stem: name, desc, open, applies, out }
}

/// The per-column aggregates in schema order. stddev/variance follow Hasura
/// (and PostgreSQL): they are the SAMPLE statistics, unlike TiDB/MySQL's
/// STDDEV()/VARIANCE(), which are the population ones.
static AGG_FUNCS: [AggFunc; 13] = [
    func("sum", "SUM(", is_numeric, Out::Sum, "SUM per numeric column (exact Decimal)."),
    func("avg", "AVG(", is_numeric, Out::Float, "AVG per numeric column."),
    func("min", "MIN(", any_column, Out::Column, "MIN per column."),
    func("max", "MAX(", any_column, Out::Column, "MAX per column."),
    func("count_columns", "COUNT(", any_column, Out::Count, "Number of non-null values per column: COUNT(col)."),
    func(
        "count_distinct",
        "COUNT(DISTINCT ",
        is_distinct_countable,
        Out::Count,
        "Number of distinct non-null values per column: COUNT(DISTINCT col). Exact but costly on very large tables; \
         see approx_count_distinct.",
    ),
    AggFunc {
        name: "approx_count_distinct",
        // <t>_approx_count_distinct_fields would also be the count_distinct
        // type of a table named <t>_approx.
        stem: "count_distinct_approx",
        desc: "Approximate number of distinct non-null values per column (TiDB APPROX_COUNT_DISTINCT, HyperLogLog): \
               much cheaper than count_distinct on large tables.",
        open: "APPROX_COUNT_DISTINCT(",
        applies: is_distinct_countable,
        out: Out::Count,
    },
    func(
        "stddev",
        "STDDEV_SAMP(",
        is_stat_numeric,
        Out::Float,
        "Sample standard deviation per numeric column (same as stddev_samp).",
    ),
    func("stddev_pop", "STDDEV_POP(", is_stat_numeric, Out::Float, "Population standard deviation per numeric column."),
    func("stddev_samp", "STDDEV_SAMP(", is_stat_numeric, Out::Float, "Sample standard deviation per numeric column."),
    func(
        "variance",
        "VAR_SAMP(",
        is_stat_numeric,
        Out::Float,
        "Sample variance per numeric column (same as var_samp).",
    ),
    func("var_pop", "VAR_POP(", is_stat_numeric, Out::Float, "Population variance per numeric column."),
    func("var_samp", "VAR_SAMP(", is_stat_numeric, Out::Float, "Sample variance per numeric column."),
];

impl AggFunc {
    /// The suffix of the function's `<t>_.._fields` type name. No suffix may
    /// end in "_" + another one, or a table named `<t>_<x>` would claim the
    /// same type name as table `<t>`.
    fn type_suffix(&self) -> String {
        format!("_{}_fields", self.stem)
    }

    fn output(&self, c: &Column) -> TypeRef {
        match self.out {
            Out::Sum => type_of(decimal()),
            Out::Float => type_of(float()),
            Out::Column => type_of(scalar_for(c)),
            // Per-column counts are always BigInt, whatever count_type says.
            Out::Count => type_of(bigint()).non_null(),
        }
    }

    fn convert(&self, c: &Column, v: Value) -> Result<Value, String> {
        Ok(match self.out {
            Out::Sum => sum_value(v),
            Out::Float => float_value(&v),
            Out::Column => return convert_value(c, v),
            Out::Count => count_value(&v),
        })
    }
}

/// The type-name suffixes of the per-function field types (reserved per table
/// by the collision check).
pub(crate) fn agg_type_suffixes() -> impl Iterator<Item = String> {
    AGG_FUNCS.iter().map(AggFunc::type_suffix)
}

/// The type of row counts (count, total_count, affected_rows), per
/// schema_gen.count_type: Int unless BigInt was chosen.
pub(crate) fn count_scalar(cfg: &Config) -> TypeRef {
    type_of(if cfg.schema_gen.count_type == COUNT_TYPE_BIG_INT { bigint() } else { int() })
}

/// `<t>_aggregate_result` plus one `<t>_<fn>_fields` type per aggregate
/// function. Each function covers the role-readable columns it applies to; a
/// function with no such column is left out (an empty object type is
/// invalid).
pub(crate) fn aggregate_types(rv: &RoleView, ti: &TableInfo) -> Vec<TypeDef> {
    let Some(sel) = &ti.access.select else { return Vec::new() };
    let mut result = ObjectDef {
        name: ti.aggregate_name(),
        description: Some(format!("Aggregate results for {}.", ti.table.name)),
        ..Default::default()
    };
    let count = FieldDef::key(count_scalar(&rv.shared.cfg).non_null(), "count").describe("Number of rows: COUNT(*).");
    result.fields.insert("count".into(), count);
    let mut types = Vec::new();
    for f in &AGG_FUNCS {
        let columns = sel.columns.iter().filter(|c| (f.applies)(c));
        let field = |c: &Arc<Column>| (ti.field_of(&c.name), FieldDef::key(f.output(c), c.name.clone()));
        let bucket = ObjectDef {
            name: format!("{}{}", ti.type_name, f.type_suffix()).into(),
            fields: columns.map(field).collect(),
            ..Default::default()
        };
        if bucket.fields.is_empty() {
            continue;
        }
        let field = FieldDef::key(TypeRef::Named(bucket.name.clone()), f.name).describe(f.desc);
        result.fields.insert(f.name.into(), field);
        types.push(TypeDef::Object(bucket));
    }
    types.push(TypeDef::Object(result));
    types
}

/// The `<t>_aggregate` query field.
pub(crate) fn aggregate_field(rv: &Arc<RoleView>, ti: &Arc<TableInfo>) -> FieldDef {
    let desc = format!(
        "Aggregates over {} matching the filter (count/sum/avg/min/max/count_distinct/stddev/...).",
        ti.table.name
    );
    let (rv, table) = (rv.clone(), ti.clone());
    let resolver = Resolver::new(move |p| {
        let id = match identity(p.ctx) {
            Ok(id) => id,
            Err(e) => return Resolved::err(e),
        };
        let (rv, ti, args) = (rv.clone(), table.clone(), p.args.clone());
        let req = AggRequest::collect(&ti, &p.info);
        Resolved::defer(
            async move { rv.run_aggregate(&ti, &id, args.get("where").and_then(Value::as_map), &req).await },
        )
    });
    FieldDef::new(TypeRef::Named(ti.aggregate_name()).non_null(), resolver)
        .costs(Cost::Read)
        .describe(desc)
        .arg("where", ti.where_arg())
}

/// The aggregates a query actually selected.
#[derive(Clone, Debug, Default)]
struct AggRequest {
    count: bool,
    /// Index into [`AGG_FUNCS`] -> the requested columns, deduplicated, in
    /// selection order.
    cols: BTreeMap<usize, Vec<Arc<Column>>>,
}

/// Where the value of one SELECT expression is stored: the row count (None)
/// or one function's column.
type Slot = Option<(usize, Arc<Column>)>;

impl AggRequest {
    /// Walks the aggregate field's selection set (fragments followed) to learn
    /// which functions and columns are requested. Columns are re-checked
    /// against the role's readable set and the function's applicability (the
    /// schema already enforces both).
    fn collect(ti: &TableInfo, info: &ResolveInfo<'_>) -> Self {
        let mut req = Self::default();
        for f in info.selected() {
            if &*f.name.value == "count" {
                req.count = true;
                continue;
            }
            let Some((i, func)) = AGG_FUNCS.iter().enumerate().find(|(_, a)| *a.name == *f.name.value) else {
                continue;
            };
            let cols = req.cols.entry(i).or_default();
            for sub in info.flatten(f.selection_set.as_deref()) {
                let col = ti.field_to_col.get(&sub.name.value);
                let usable = |c: &&Arc<Column>| ti.readable(&[&c.name]) && (func.applies)(c);
                if let Some(c) = col.filter(usable)
                    && !cols.iter().any(|x| x.name == c.name)
                {
                    cols.push(c.clone());
                }
            }
        }
        req
    }

    /// Identifies the request (used to key relationship loaders, so two call
    /// sites selecting different aggregates never share a batch).
    fn signature(&self) -> String {
        let mut out = String::new();
        if self.count {
            out.push_str("count;");
        }
        for (f, cols) in self.functions() {
            out.push_str(f.name);
            for c in cols {
                out.push(',');
                out.push_str(&c.name);
            }
            out.push(';');
        }
        out
    }

    fn functions(&self) -> impl Iterator<Item = (&'static AggFunc, &Vec<Arc<Column>>)> {
        self.cols.iter().filter_map(|(i, cols)| Some((AGG_FUNCS.get(*i)?, cols)))
    }

    /// The SELECT expressions and where their results go. An empty request
    /// still counts, so the query is always valid.
    fn plan(&self) -> (Vec<String>, Vec<Slot>) {
        let mut exprs = Vec::new();
        let mut slots = Vec::new();
        if self.count || self.cols.values().all(Vec::is_empty) {
            exprs.push("COUNT(*)".to_owned());
            slots.push(None);
        }
        for (i, cols) in &self.cols {
            let Some(f) = AGG_FUNCS.get(*i) else { continue };
            for c in cols {
                exprs.push(format!("{}{})", f.open, quote_ident(&c.name)));
                slots.push(Some((*i, c.clone())));
            }
        }
        (exprs, slots)
    }

    /// The result over zero rows: counts are 0, everything else is null.
    fn empty_result(&self) -> Value {
        self.result(&HashMap::default(), 0)
    }

    /// Builds the value the aggregate types read; what `vals` lacks is as over
    /// zero rows.
    fn result(&self, vals: &HashMap<(usize, &str), Value>, count: i64) -> Value {
        let mut out = Map::new();
        out.insert("count".into(), Value::Int(count));
        for (i, cols) in &self.cols {
            let Some(f) = AGG_FUNCS.get(*i) else { continue };
            let zero = if f.out == Out::Count { Value::Int(0) } else { Value::Null };
            let field = |c: &Arc<Column>| {
                let v = vals.get(&(*i, &*c.name)).unwrap_or(&zero).clone();
                (c.name.clone(), v)
            };
            out.insert(f.name.into(), Value::map(cols.iter().map(field).collect()));
        }
        Value::map(out)
    }

    /// The result of one row of a query planned by [`AggRequest::plan`].
    fn read(&self, slots: &[Slot], row: impl IntoIterator<Item = Value>) -> Result<Value, String> {
        let mut vals = HashMap::with_capacity_and_hasher(slots.len(), Default::default());
        let mut count = 0;
        for (slot, v) in slots.iter().zip(row) {
            match slot {
                None => count = to_i64(&v),
                Some((i, c)) => {
                    let Some(f) = AGG_FUNCS.get(*i) else { continue };
                    vals.insert((*i, &*c.name), f.convert(c, v)?);
                }
            }
        }
        Ok(self.result(&vals, count))
    }
}

impl RoleView {
    /// The WHERE of an aggregate: any extra condition (relationship keys), the
    /// client filter and the role's select row filter.
    fn agg_where(
        &self,
        ti: &TableInfo,
        id: &Identity,
        where_: Option<&Map>,
        extra: Option<Condition>,
    ) -> Result<Condition, FieldError> {
        let sel = self.select_access(ti)?;
        let user = where_.map(|w| self.where_sql(ti, w, id)).transpose()?;
        Ok(combine([extra, user, rbac_cond(sel, id)?]))
    }

    /// Runs one SELECT computing exactly the requested aggregates, applying
    /// the role's row filter.
    async fn run_aggregate(
        &self,
        ti: &TableInfo,
        id: &Identity,
        where_: Option<&Map>,
        req: &AggRequest,
    ) -> Result<Value, FieldError> {
        let (exprs, slots) = req.plan();
        let cond = self.agg_where(ti, id, where_, None)?;
        let sql = format!("SELECT {} FROM {} WHERE {}", exprs.join(", "), self.qualified(&ti.table), cond.sql);
        self.log_sql(&sql, &cond.args);
        let rows = self.db()?.query(&sql, &cond.args).await.map_err(|e| self.db_err(e))?;
        let row = rows.rows.into_iter().next();
        let row = row.ok_or_else(|| self.db_err(DbError::Other("sql: no rows in result set".to_owned())))?;
        req.read(&slots, row).map_err(|e| self.db_err(DbError::Other(e)))
    }

    /// The batched form behind `<rel>_aggregate`: ONE `SELECT <join cols>,
    /// <aggregates> .. WHERE <join cols> IN (keys) AND <where> AND <role
    /// filter> GROUP BY <join cols>` serves every parent row of a batch.
    /// `key_cols` are the parent columns the join columns reference; group
    /// keys are normalized through them so they match the parent rows' key
    /// signatures. Character join columns group by collation, so the value
    /// reported for a group is an arbitrary member ('ABC' for parent 'abc'
    /// under *_ci, 'def' for 'def ' under PAD SPACE): such groups are matched
    /// to their parent by the column's WEIGHT_STRING instead (see
    /// [`KeyIndex`]). Parents without matching rows are absent from the
    /// result.
    #[allow(clippy::too_many_arguments)]
    async fn run_aggregate_by_keys(
        &self,
        ti: &TableInfo,
        id: &Identity,
        join_cols: &[Arc<str>],
        key_cols: &[Arc<Column>],
        keys: &[Vec<Value>],
        where_: Option<&Map>,
        req: &AggRequest,
    ) -> Result<HashMap<KeySig, Value>, FieldError> {
        let (exprs, slots) = req.plan();
        let cond = self.agg_where(ti, id, where_, Some(in_condition(join_cols, keys)))?;
        let index = KeyIndex::new(ti, join_cols)?;
        let weights = index.weight_exprs();
        let group = quoted_list(join_cols);
        let head = [vec![group.clone()], weights.clone(), exprs].concat().join(", ");
        let table = self.qualified_for_lookup(&ti.table, join_cols);
        let sql = format!("SELECT {head} FROM {table} WHERE {} GROUP BY {group}", cond.sql);
        self.log_sql(&sql, &cond.args);
        let rows = self.db()?.query(&sql, &cond.args).await.map_err(|e| self.db_err(e))?;
        let failed = |e| self.db_err(DbError::Other(e));
        let mut row_keys = Vec::with_capacity(rows.rows.len());
        let mut results = Vec::with_capacity(rows.rows.len());
        for row in rows.rows {
            let mut row = row.into_iter();
            let vals = key_cols.iter().zip(row.by_ref()).map(|(c, v)| convert_value(c, v));
            let vals = vals.collect::<Result<Vec<_>, _>>().map_err(failed)?;
            row_keys.push(RowKey { vals, weights: row.by_ref().take(weights.len()).collect() });
            results.push(req.read(&slots, row).map_err(failed)?);
        }
        let pairs = index.match_rows(self, keys, &row_keys).await?;
        let found = pairs.into_iter().filter_map(|(r, k)| Some((KeySig::of(keys.get(k)?), results.get(r)?.clone())));
        Ok(found.collect())
    }
}

/// `<rel>_aggregate(where)` next to an array relationship: the child table's
/// aggregate result type, computed over the child rows referencing this row.
/// The child's select row filter and column permissions apply exactly as for
/// `<child>_aggregate`. Every parent of a batch is served by one GROUP BY
/// query, never one query per parent.
///
/// Unlike the list field, batching does not need the child's FK columns to be
/// readable: they are only selected as the GROUP BY key and matched against
/// parent key values the role can already read, never returned to the client.
pub(crate) fn rel_aggregate_field(rv: &Arc<RoleView>, parent: &Arc<TableInfo>, rel: &Arc<RelInfo>) -> FieldDef {
    let desc = match &rel.fk {
        Some(fk) => {
            format!("Aggregates over the {} rows whose {} reference this row.", fk.table, fk.columns.join(", "))
        }
        None => format!("Aggregates over the {} rows of {}.", rel.target, rel.name),
    };
    let key_cols: Arc<[Arc<Column>]> = rel.local_cols.iter().filter_map(|c| parent.table.column(c).cloned()).collect();
    let resolver = {
        let (rv, rel) = (rv.clone(), rel.clone());
        Resolver::new(move |p| rel_aggregate(&rv, &rel, &key_cols, &p).unwrap_or_else(Resolved::err))
    };
    let mut field = FieldDef::new(TypeRef::Named(rel.target.clone()), resolver).costs(Cost::Read);
    if let Ok(child) = rv.table(&rel.target) {
        field.ty = TypeRef::Named(child.aggregate_name()).non_null();
        field = field.arg("where", child.where_arg());
    }
    field.describe(desc).deprecate(&rel.deprecated)
}

/// The aggregate loaders of one scope by selection site: the parents of one
/// field share its request and arguments, so both are worked out once.
#[derive(Default)]
struct AggSites(Mutex<HashMap<SiteKey, Arc<AggSite>>>);

/// The addresses of the relationship, the arguments and the field nodes.
type SiteKey = (usize, usize, Vec<usize>);

struct AggSite {
    req: AggRequest,
    loader: Arc<RelLoader<Value>>,
    /// Kept so that the addresses in the key are not reused.
    _pinned: (Arc<RelInfo>, Arc<Map>, Vec<Arc<Field>>),
}

fn agg_site(
    rv: &Arc<RoleView>,
    rel: &Arc<RelInfo>,
    key_cols: &Arc<[Arc<Column>]>,
    p: &ResolveParams<'_>,
) -> Result<Arc<AggSite>, FieldError> {
    let nodes = p.info.field_nodes;
    let address = (
        Arc::as_ptr(rel) as usize,
        Arc::as_ptr(p.args) as usize,
        nodes.iter().map(|n| Arc::as_ptr(n) as usize).collect(),
    );
    let sites = p.ctx.scoped::<AggSites>();
    if let Some(site) = sites.0.lock().get(&address) {
        return Ok(site.clone());
    }
    let id = identity(p.ctx)?;
    let child = rv.table(&rel.target)?.clone();
    let req = AggRequest::collect(&child, &p.info);
    let where_ = p.args.get("where").cloned().unwrap_or_default();
    let key = loader_key("agg", &rel.key, &format!("{}\0{}", go_json(&where_), req.signature()));
    let loader = p.ctx.scoped::<LoaderSet>().get_or_create(key, || {
        let (rv, rel, key_cols, req) = (rv.clone(), rel.clone(), key_cols.clone(), Arc::new(req.clone()));
        RelLoader::<Value>::new(Box::new(move |_, keys| {
            let (rv, rel, key_cols, req) = (rv.clone(), rel.clone(), key_cols.clone(), req.clone());
            let (child, id, where_) = (child.clone(), id.clone(), where_.clone());
            Box::pin(async move {
                let where_ = where_.as_map();
                rv.run_aggregate_by_keys(&child, &id, &rel.target_cols, &key_cols, &keys, where_, &req).await
            })
        }))
    });
    let site = Arc::new(AggSite { req, loader, _pinned: (rel.clone(), p.args.clone(), nodes.to_vec()) });
    sites.0.lock().insert(address, site.clone());
    Ok(site)
}

fn rel_aggregate(
    rv: &Arc<RoleView>,
    rel: &Arc<RelInfo>,
    key_cols: &Arc<[Arc<Column>]>,
    p: &ResolveParams<'_>,
) -> Result<Resolved, FieldError> {
    let site = agg_site(rv, rel, key_cols, p)?;
    let Some(key) = parent_key(p.source, &rel.local_cols)? else {
        return Ok(Resolved::ok(site.req.empty_result())); // NULL key: no child can reference it
    };
    let sig = site.loader.enqueue(key);
    let ctx = p.ctx.clone();
    Ok(Resolved::defer(
        async move { Ok(site.loader.fetch(&ctx, &sig).await?.unwrap_or_else(|| site.req.empty_result())) },
    ))
}

/// A COUNT result; 0 for anything that is not a number.
fn to_i64(v: &Value) -> i64 {
    match v {
        Value::Int(n) => *n,
        Value::UInt(n) => n.cast_signed(),
        Value::Float(f) => *f as i64,
        Value::Str(s) => s.parse().unwrap_or(0),
        Value::Bytes(b) => std::str::from_utf8(b).ok().and_then(|s| s.parse().ok()).unwrap_or(0),
        _ => 0,
    }
}

fn count_value(v: &Value) -> Value {
    Value::Int(to_i64(v))
}

fn float_value(v: &Value) -> Value {
    let f = match v {
        Value::Float(f) => Some(*f),
        Value::Int(n) => Some(*n as f64),
        Value::UInt(n) => Some(*n as f64),
        Value::Str(s) => parse_float(s),
        Value::Bytes(b) => std::str::from_utf8(b).ok().and_then(parse_float),
        _ => None,
    };
    f.into()
}

/// Renders a SUM as an exact decimal string.
fn sum_value(v: Value) -> Value {
    match v {
        Value::Str(_) => v,
        Value::Bytes(b) => String::from_utf8_lossy(&b).into_owned().into(),
        Value::Int(n) => n.to_string().into(),
        Value::UInt(n) => n.to_string().into(),
        // Shortest digits that round-trip, never with an exponent.
        Value::Float(f) => f.to_string().into(),
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::col;

    fn request(count: bool, cols: &[(&str, &Column)]) -> AggRequest {
        let index = |name: &str| AGG_FUNCS.iter().position(|f| f.name == name).expect(name);
        let cols = cols.iter().map(|(f, c)| (index(f), vec![Arc::new((*c).clone())]));
        AggRequest { count, cols: cols.collect() }
    }

    #[test]
    fn planned_sql_and_results() {
        let (id, author, title) = (col("id", "bigint"), col("author_id", "bigint"), col("title", "varchar(200)"));
        let req = request(
            true,
            &[
                ("count_columns", &title),
                ("count_distinct", &author),
                ("approx_count_distinct", &author),
                ("stddev", &id),
                ("stddev_pop", &id),
                ("stddev_samp", &id),
                ("variance", &id),
                ("var_pop", &id),
                ("var_samp", &id),
                ("sum", &id),
            ],
        );
        let (exprs, slots) = req.plan();
        assert_eq!(
            exprs.join(", "),
            "COUNT(*), SUM(`id`), COUNT(`title`), COUNT(DISTINCT `author_id`), APPROX_COUNT_DISTINCT(`author_id`), \
             STDDEV_SAMP(`id`), STDDEV_POP(`id`), STDDEV_SAMP(`id`), VAR_SAMP(`id`), VAR_POP(`id`), VAR_SAMP(`id`)"
        );
        assert_eq!(slots.len(), exprs.len());
        // An empty request still counts, so the SELECT is never empty; so does
        // one that selects a bucket but none of its columns.
        assert_eq!(AggRequest::default().plan().0, ["COUNT(*)"]);
        let typename_only = AggRequest { count: false, cols: BTreeMap::from([(0, vec![])]) };
        assert_eq!(typename_only.plan().0, ["COUNT(*)"]);
        assert_eq!(typename_only.empty_result().key("sum"), &Value::map(Map::new()));

        // Over zero rows: counts are 0, everything else null.
        let empty = req.empty_result();
        assert_eq!(empty.key("count"), &Value::Int(0));
        assert_eq!(empty.key("count_distinct").key("author_id"), &Value::Int(0));
        assert_eq!(empty.key("stddev").as_map().and_then(|m| m.get("id")), Some(&Value::Null));
    }

    #[test]
    fn signatures_tell_selections_apart() {
        let (a, b) = (col("a", "int"), col("b", "int"));
        let sigs = [
            request(false, &[("sum", &a)]),
            request(false, &[("avg", &a)]),
            request(false, &[("sum", &b)]),
            request(true, &[("sum", &a)]),
            request(false, &[("sum", &a), ("avg", &a)]),
        ]
        .map(|r| r.signature());
        assert_eq!(sigs[3], "count;sum,a;");
        assert_eq!(sigs.iter().collect::<std::collections::HashSet<_>>().len(), sigs.len());
    }

    #[test]
    fn conversions() {
        let (id, title) = (col("id", "bigint"), col("title", "varchar(200)"));
        let req = request(true, &[("count_distinct", &title), ("stddev_pop", &id), ("sum", &id), ("min", &title)]);
        let (exprs, slots) = req.plan();
        assert_eq!(exprs.join(" "), "COUNT(*) SUM(`id`) MIN(`title`) COUNT(DISTINCT `title`) STDDEV_POP(`id`)");
        // Counts past 2^31 stay exact, sums keep every digit.
        let row: Vec<Value> =
            vec![5_000_000_000_i64.into(), "123456789012".into(), "a".into(), "4000000001".into(), 1.5.into()];
        let out = req.read(&slots, row).expect("converts");
        assert_eq!(out.key("count"), &Value::Int(5_000_000_000));
        assert_eq!(out.key("count_distinct").key("title"), &Value::Int(4_000_000_001));
        assert_eq!(out.key("stddev_pop").key("id"), &Value::Float(1.5));
        assert_eq!(out.key("sum").key("id"), &Value::from("123456789012"));
        assert_eq!(out.key("min").key("title"), &Value::from("a"));

        assert_eq!(sum_value(Value::Float(1e21)), Value::from("1000000000000000000000"));
        assert_eq!(sum_value(Value::Int(-7)), Value::from("-7"));
        assert_eq!(sum_value(Value::Null), Value::Null);
        assert_eq!(float_value(&"2.5000".into()), Value::Float(2.5));
        assert_eq!(float_value(&Value::Null), Value::Null);
        assert_eq!(to_i64(&Value::Null), 0);
    }

    // A table named <t>_<x> must never claim an aggregate type of table <t>.
    #[test]
    fn type_suffixes_are_unambiguous() {
        let all: Vec<String> = agg_type_suffixes().collect();
        for a in &all {
            for b in all.iter().filter(|b| *b != a) {
                assert!(!a.ends_with(b.as_str()), "{a} ends in {b}");
            }
        }
    }

    #[test]
    fn numeric_columns() {
        let numeric = [
            "tinyint",
            "smallint",
            "mediumint",
            "int",
            "integer",
            "bigint",
            "decimal",
            "numeric",
            "float",
            "double",
            "real",
            "year",
            "bit",
        ];
        for dt in numeric {
            assert!(is_numeric(&col("c", dt)), "{dt} should be numeric");
        }
        for dt in ["varchar", "char", "text", "datetime", "date", "json", "vector", "enum", "blob", "varbinary"] {
            assert!(!is_numeric(&col("c", dt)), "{dt} should not be numeric");
        }
    }
}
