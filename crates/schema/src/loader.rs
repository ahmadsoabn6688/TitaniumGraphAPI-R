//! The batching behind relationship fields, which defeats the N+1 pattern.
//!
//! The executor calls every resolver of a wave before it awaits any of the
//! futures they return (see `gqlgate_graphql::exec`). A relationship resolver
//! therefore registers its parent's key with a request-scoped loader and
//! returns a future; the first of those futures to run issues ONE
//! `... WHERE fk IN (keys)` query for every registered key and all of them
//! pick their share of the result: `posts { author }` over N posts runs 2
//! queries, not N+1.
//!
//! Loaders live in the scope of the [`ExecContext`]. Every mutation root field
//! has a scope of its own, so its `returning` subtree is read before the next
//! mutation runs and never served from an earlier one's batch.

use gqlgate_graphql::fast::{HashMap, HashSet};
use std::any::Any;
use std::sync::Arc;

use chrono::{NaiveDate, NaiveDateTime};
use futures::future::BoxFuture;
use gqlgate_catalog::Column;
use gqlgate_db::DbError;
use gqlgate_graphql::exec::to_json_string;
use gqlgate_graphql::{
    Cost, ExecContext, FieldDef, FieldError, InputValueDef, Map, ResolveParams, Resolved, Resolver, Row, TypeRef, Value,
};
use parking_lot::Mutex;

use crate::cursor::go_json_map;
use crate::errors::{hook_error, internal_error};
use crate::filter::plain_sql_name;
use crate::limits::count_rows;
use crate::read::ListArgs;
use crate::runtime::{RelInfo, RoleView, TableInfo, identity};
use crate::sql::quote_ident;

// --- keys ------------------------------------------------------------------

/// A hashable form of a key tuple. The values of a relationship's two sides
/// come from the same column type, so equal keys have equal signatures. TRUE
/// counts as 1 (a TINYINT(1) may reference a TINYINT) and a whole FLOAT as its
/// integer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct KeySig(Box<[KeyPart]>);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum KeyPart {
    Null,
    Int(i64),
    UInt(u64),
    /// The bits of the number.
    Float(u64),
    Text(Arc<str>),
    Bytes(Arc<[u8]>),
    DateTime(NaiveDateTime),
    Date(NaiveDate),
    /// The collation weight of a character value.
    Weight(Arc<[u8]>),
    /// Anything that is no plain column value, as JSON.
    Json(String),
}

impl KeySig {
    pub fn of(key: &[Value]) -> Self {
        Self(key.iter().map(KeyPart::of).collect())
    }
}

impl KeyPart {
    fn of(v: &Value) -> Self {
        const EXACT: f64 = (1_i64 << 53) as f64;
        match v {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Int((*b).into()),
            Value::Int(n) => Self::Int(*n),
            Value::UInt(n) => i64::try_from(*n).map_or(Self::UInt(*n), Self::Int),
            Value::Float(f) if f.trunc() == *f && f.abs() <= EXACT => Self::Int(*f as i64),
            Value::Float(f) => Self::Float(f.to_bits()),
            Value::Str(s) => Self::Text(s.clone()),
            Value::Bytes(b) => Self::Bytes(b.clone()),
            Value::DateTime(t) => Self::DateTime(*t),
            Value::Date(d) => Self::Date(*d),
            v => Self::Json(to_json_string(v)),
        }
    }

    /// The signature of a value of this column.
    fn of_column(col: &Column, v: &Value) -> Self {
        match v {
            // Equal numbers may be written with different scales.
            Value::Str(s) if matches!(&*col.data_type, "decimal" | "numeric") => Self::Text(plain_decimal(s)),
            v => Self::of(v),
        }
    }
}

/// A decimal without insignificant zeros: "-0.50" and "-.5" are "-.5".
fn plain_decimal(s: &str) -> Arc<str> {
    let (sign, digits) = match s.strip_prefix('-') {
        Some(d) => ("-", d),
        None => ("", s),
    };
    let digits = digits.trim_start_matches('0');
    let digits = if digits.contains('.') { digits.trim_end_matches('0').trim_end_matches('.') } else { digits };
    if digits.is_empty() { "0".into() } else { format!("{sign}{digits}").into() }
}

/// Whether a join column is matched by collation weight: every character
/// column except the byte-exact binary charset.
fn weighted_key_col(c: &Column) -> bool {
    c.collation != "binary" && plain_sql_name(&c.collation) && plain_sql_name(&c.charset)
}

/// Bounds the WEIGHT_STRING expressions per key-weight query.
const MAX_WEIGHT_EXPRS: usize = 500;

/// Maps the rows fetched for a batch back to the batch's key tuples.
///
/// A batch fetches the rows of every parent key with SQL equality
/// (`col IN (...)`), which for character columns follows the column's
/// collation: under a *_ci collation 'ABC' = 'abc', and under a PAD SPACE
/// collation (every *_bin and *_ci one except the utf8mb4_0900_* family)
/// 'abc ' = 'abc'. The value a matching row carries can therefore differ from
/// the key that fetched it, and bucketing rows by their exact bytes would drop
/// them (or, for a GROUP BY, whole groups, since the value reported for a
/// group is an arbitrary member). Character key columns are compared by
/// WEIGHT_STRING instead, the collation's sort key, equal exactly when the
/// values compare equal. The rows bring their own along ([`KeyIndex::weight_exprs`]);
/// those of keys no row spells the same way are asked of the database. Other
/// columns (integers, dates, binary strings) compare by value.
pub(crate) struct KeyIndex {
    cols: Vec<Arc<Column>>,
}

/// The key of one fetched row.
pub(crate) struct RowKey {
    /// The row's join-column values, converted.
    pub vals: Vec<Value>,
    /// The results of [`KeyIndex::weight_exprs`].
    pub weights: Vec<Value>,
}

type Weights = HashMap<(usize, KeyPart), Option<Arc<[u8]>>>;

impl KeyIndex {
    pub fn new<S: AsRef<str>>(ti: &TableInfo, join_cols: &[S]) -> Result<Self, FieldError> {
        let cols = join_cols.iter().map(|c| ti.table.column(c.as_ref()).cloned()).collect::<Option<_>>();
        cols.map(|cols| Self { cols })
            .ok_or_else(|| internal_error(format!("internal error: a join column of {:?} is missing", ti.table.name)))
    }

    fn weighted(&self) -> impl Iterator<Item = (usize, &Arc<Column>)> {
        self.cols.iter().enumerate().filter(|(_, c)| weighted_key_col(c))
    }

    /// The extra SELECT expressions a fetch adds: the collation weight of each
    /// character join column, in join-column order.
    pub fn weight_exprs(&self) -> Vec<String> {
        self.weighted().map(|(_, c)| format!("WEIGHT_STRING({})", quote_ident(&c.name))).collect()
    }

    /// The (row, key) pairs of equal keys, as indexes, in row order. On a
    /// to-one relationship several keys of a batch ('ABC', 'abc') can match
    /// one row.
    pub async fn match_rows(
        &self,
        rv: &RoleView,
        keys: &[Vec<Value>],
        rows: &[RowKey],
    ) -> Result<Vec<(usize, usize)>, FieldError> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut weights = self.known_weights(rows);
        let missing = self.missing_weights(keys, &weights);
        for chunk in missing.chunks(MAX_WEIGHT_EXPRS) {
            self.fetch_weights(rv, chunk, &mut weights).await?;
        }
        Ok(self.pairs(keys, rows, &weights))
    }

    /// The weights the rows bring along, by join column and value.
    fn known_weights(&self, rows: &[RowKey]) -> Weights {
        let mut known = Weights::default();
        for r in rows {
            for ((i, _), w) in self.weighted().zip(&r.weights) {
                if let Some(v) = r.vals.get(i).filter(|v| !v.is_null()) {
                    known.entry((i, KeyPart::of(v))).or_insert_with(|| weight_bytes(w));
                }
            }
        }
        known
    }

    /// The character key values whose weight no row told, each once.
    fn missing_weights(&self, keys: &[Vec<Value>], known: &Weights) -> Vec<(usize, Value)> {
        let mut seen = HashSet::default();
        let mut missing = Vec::new();
        for key in keys {
            for (i, _) in self.weighted() {
                let Some(v) = key.get(i) else { continue };
                let slot = (i, KeyPart::of(v));
                if !known.contains_key(&slot) && seen.insert(slot) {
                    missing.push((i, v.clone()));
                }
            }
        }
        missing
    }

    /// Asks the database for the weights of key values under their column's
    /// charset and collation.
    async fn fetch_weights(
        &self,
        rv: &RoleView,
        missing: &[(usize, Value)],
        weights: &mut Weights,
    ) -> Result<(), FieldError> {
        let exprs = missing
            .iter()
            .filter_map(|(i, _)| self.cols.get(*i))
            .map(|c| format!("WEIGHT_STRING(CONVERT(? USING {}) COLLATE {})", c.charset, c.collation));
        let sql = format!("SELECT {}", exprs.collect::<Vec<_>>().join(", "));
        let args: Vec<Value> = missing.iter().map(|(_, v)| v.clone()).collect();
        rv.log_sql(&sql, &args);
        let found = rv.db()?.query(&sql, &args).await.map_err(|e| rv.db_err(e))?;
        let row = found.rows.first().filter(|r| r.len() == missing.len());
        let row = row.ok_or_else(|| rv.db_err(DbError::Other("no collation weights returned".into())))?;
        for ((i, v), w) in missing.iter().zip(row) {
            weights.insert((*i, KeyPart::of(v)), weight_bytes(w));
        }
        Ok(())
    }

    fn pairs(&self, keys: &[Vec<Value>], rows: &[RowKey], weights: &Weights) -> Vec<(usize, usize)> {
        // None: a value without a weight (NULL) equals nothing.
        let sig = |vals: &[Value]| -> Option<KeySig> {
            let part = |(i, c): (usize, &Arc<Column>)| {
                let v = vals.get(i).filter(|v| !v.is_null())?;
                if weighted_key_col(c) {
                    return weights.get(&(i, KeyPart::of(v)))?.clone().map(KeyPart::Weight);
                }
                Some(KeyPart::of_column(c, v))
            };
            self.cols.iter().enumerate().map(part).collect::<Option<_>>().map(KeySig)
        };
        let mut by_sig: HashMap<KeySig, Vec<usize>> = HashMap::with_capacity_and_hasher(keys.len(), Default::default());
        for (k, key) in keys.iter().enumerate() {
            if let Some(s) = sig(key) {
                by_sig.entry(s).or_default().push(k);
            }
        }
        let mut pairs = Vec::with_capacity(rows.len());
        for (r, row) in rows.iter().enumerate() {
            let matches = sig(&row.vals).and_then(|s| by_sig.get(&s));
            pairs.extend(matches.into_iter().flatten().map(|k| (r, *k)));
        }
        pairs
    }
}

fn weight_bytes(v: &Value) -> Option<Arc<[u8]>> {
    match v {
        Value::Bytes(b) => Some(b.clone()),
        Value::Str(s) => Some(s.as_bytes().into()),
        _ => None,
    }
}

// --- loaders ---------------------------------------------------------------

type Shared = Arc<dyn Any + Send + Sync>;

/// Every loader of one scope: `ctx.scoped::<LoaderSet>()`.
#[derive(Default)]
pub(crate) struct LoaderSet(Mutex<Loaders>);

#[derive(Default)]
struct Loaders {
    by_key: HashMap<String, Shared>,
    /// Shortcut for the parents of one field, which share its arguments: by
    /// kind and the addresses of the relationship and the arguments. The
    /// arguments are kept, so their address is not reused.
    by_site: HashMap<(&'static str, usize, usize), (Arc<Map>, Shared)>,
}

impl LoaderSet {
    /// The loader registered under `key`, made on first use. The key must
    /// tell apart everything that changes the result: see [`loader_key`].
    pub fn get_or_create<L: Any + Send + Sync>(&self, key: String, make: impl FnOnce() -> L) -> Arc<L> {
        let mut set = self.0.lock();
        if let Some(l) = set.by_key.get(&key).and_then(|l| l.clone().downcast::<L>().ok()) {
            return l;
        }
        let loader = Arc::new(make());
        set.by_key.insert(key, loader.clone());
        loader
    }

    /// [`LoaderSet::get_or_create`] that computes the key only once for all
    /// parents of a relationship field.
    pub fn of_rel<L: Any + Send + Sync>(
        &self,
        kind: &'static str,
        rel: &Arc<RelInfo>,
        args: &Arc<Map>,
        key: impl FnOnce() -> String,
        make: impl FnOnce() -> L,
    ) -> Arc<L> {
        let site = (kind, Arc::as_ptr(rel) as usize, Arc::as_ptr(args) as usize);
        let known = self.0.lock().by_site.get(&site).and_then(|(_, l)| l.clone().downcast::<L>().ok());
        if let Some(l) = known {
            return l;
        }
        let loader = self.get_or_create(key(), make);
        self.0.lock().by_site.insert(site, (args.clone(), loader.clone()));
        loader
    }
}

/// Namespaces a loader by kind, relationship and argument signature.
pub(crate) fn loader_key(kind: &str, rel: &str, args: &str) -> String {
    format!("{kind}\0{rel}\0{args}")
}

/// Identifies a set of arguments. For a to-many relationship that includes
/// limit/offset: its batch is bounded per parent to limit+offset rows, so two
/// fields with different page sizes must not share one.
pub(crate) fn args_signature(args: &Map) -> String {
    go_json_map(args)
}

/// Loads the values of one batch of keys. It must not hold on to an
/// [`ExecContext`] (loaders live inside one), so it is handed the caller's.
pub(crate) type LoadFn<T> = Box<
    dyn Fn(ExecContext, Vec<Vec<Value>>) -> BoxFuture<'static, Result<HashMap<KeySig, T>, FieldError>> + Send + Sync,
>;

/// The parameters (placeholders) one batch query may use for its keys; a
/// statement takes 65535 in all.
const MAX_KEY_PARAMS: usize = 50_000;

/// Batches one relationship. It is a MULTI-ROUND batcher: the keys registered
/// between flushes form one batch, and it can flush more than once. This is
/// essential for recursive relationships (org charts, category trees, threaded
/// comments): the same field, hence the same loader, runs at every nesting
/// depth, each in a wave of its own.
pub(crate) struct RelLoader<T> {
    queue: Mutex<Queue>,
    results: tokio::sync::Mutex<Results<T>>,
    load: LoadFn<T>,
}

#[derive(Default)]
struct Queue {
    /// Every key ever registered: one seen at some depth isn't fetched again
    /// at a later one.
    seen: HashSet<KeySig>,
    pending: Vec<Vec<Value>>,
}

struct Results<T> {
    loaded: HashSet<KeySig>,
    by_key: HashMap<KeySig, T>,
    /// Sticky: a failed batch fails the field for every parent.
    err: Option<FieldError>,
}

impl<T: Clone + Send + 'static> RelLoader<T> {
    pub fn new(load: LoadFn<T>) -> Self {
        let results = Results { loaded: HashSet::default(), by_key: HashMap::default(), err: None };
        Self { queue: Mutex::default(), results: tokio::sync::Mutex::new(results), load }
    }

    /// Registers a parent key for the next batch.
    pub fn enqueue(&self, key: Vec<Value>) -> KeySig {
        let sig = KeySig::of(&key);
        let mut q = self.queue.lock();
        if !q.seen.contains(&sig) {
            q.seen.insert(sig.clone());
            q.pending.push(key);
        }
        sig
    }

    /// The value of a registered key; None when the batch found none. The
    /// first caller of a wave loads all pending keys while the others wait.
    pub async fn fetch(&self, ctx: &ExecContext, sig: &KeySig) -> Result<Option<T>, FieldError> {
        let mut res = self.results.lock().await;
        if let Some(e) = &res.err {
            return Err(e.clone());
        }
        if !res.loaded.contains(sig) {
            let batch = std::mem::take(&mut self.queue.lock().pending);
            if let Err(e) = self.flush(ctx, batch, &mut res).await {
                res.err = Some(e.clone());
                return Err(e);
            }
            if !res.loaded.contains(sig) {
                return Err(internal_error("internal error: a relationship key was not registered"));
            }
        }
        Ok(res.by_key.get(sig).cloned())
    }

    async fn flush(&self, ctx: &ExecContext, batch: Vec<Vec<Value>>, res: &mut Results<T>) -> Result<(), FieldError> {
        let Some(width) = batch.first().map(|k| k.len().max(1)) else { return Ok(()) };
        let _permit = ctx.io_permit().await;
        for keys in batch.chunks(MAX_KEY_PARAMS / width) {
            let found = (self.load)(ctx.clone(), keys.to_vec()).await?;
            res.loaded.extend(keys.iter().map(|k| KeySig::of(k)));
            res.by_key.extend(found);
        }
        Ok(())
    }
}

/// Batches one object field (with one set of arguments) over a scope. Like
/// [`RelLoader`] it is multi-round. A failure concerns its own batch only.
///
/// `P` must not contain an [`ExecContext`]: the batcher lives inside one.
pub(crate) struct FieldBatcher<P> {
    /// "object field <table>.<name>", for errors.
    label: String,
    queue: Mutex<(usize, Vec<(usize, P)>)>,
    results: tokio::sync::Mutex<HashMap<usize, Result<Value, FieldError>>>,
}

impl<P: Send + 'static> FieldBatcher<P> {
    pub fn new(label: impl Into<String>) -> Self {
        Self { label: label.into(), queue: Mutex::default(), results: Default::default() }
    }

    /// Queues one parent row; the ticket fetches its result.
    pub fn add(&self, params: P) -> usize {
        let mut q = self.queue.lock();
        let ticket = q.0;
        q.0 += 1;
        q.1.push((ticket, params));
        ticket
    }

    /// One row's result (once), first resolving every pending row in one call
    /// of `run`, which returns one value per row in order.
    pub async fn get<F>(
        &self,
        ctx: &ExecContext,
        ticket: usize,
        run: impl FnOnce(Vec<P>) -> F,
    ) -> Result<Value, FieldError>
    where
        F: Future<Output = Result<Vec<Value>, FieldError>>,
    {
        let mut results = self.results.lock().await;
        if let Some(r) = results.remove(&ticket) {
            return r;
        }
        let (tickets, params): (Vec<usize>, Vec<P>) = std::mem::take(&mut self.queue.lock().1).into_iter().unzip();
        let _permit = ctx.io_permit().await;
        let vals = run(params).await.and_then(|vals| {
            if vals.len() == tickets.len() {
                return Ok(vals);
            }
            let (label, got, want) = (&self.label, vals.len(), tickets.len());
            Err(hook_error(format!("{label}: ResolveBatch returned {got} results for {want} rows").into()))
        });
        match vals {
            Ok(vals) => results.extend(tickets.into_iter().zip(vals.into_iter().map(Ok))),
            Err(e) => results.extend(tickets.into_iter().map(|t| (t, Err(e.clone())))),
        }
        let lost = || Err(internal_error("internal error: an object field row was not queued"));
        results.remove(&ticket).unwrap_or_else(lost)
    }
}

// --- relationship fields ---------------------------------------------------

/// The parent's values of `cols`, None when one of them is NULL (nothing is
/// related then). A row that was read without one of the columns is a bug,
/// not a NULL.
pub(crate) fn parent_key<S: AsRef<str>>(source: &Value, cols: &[S]) -> Result<Option<Vec<Value>>, FieldError> {
    let mut key = Vec::with_capacity(cols.len());
    for c in cols.iter().map(AsRef::as_ref) {
        let v = match source {
            Value::Row(row) => {
                row.get(c).ok_or_else(|| internal_error(format!("internal error: column {c:?} was not read")))?
            }
            source => source.key(c),
        };
        if v.is_null() {
            return Ok(None);
        }
        key.push(v.clone());
    }
    Ok(Some(key))
}

/// The object type of a relationship's target.
fn target_type(rv: &RoleView, rel: &RelInfo) -> TypeRef {
    rv.table(&rel.target).map_or_else(|_| TypeRef::Named(rel.target.clone()), |t| t.object_type())
}

fn resolver(f: impl Fn(ResolveParams<'_>) -> Result<Resolved, FieldError> + Send + Sync + 'static) -> Resolver {
    Resolver::new(move |p| f(p).unwrap_or_else(Resolved::err))
}

/// This table's join columns -> one row of the target (an outgoing FK, or a
/// declared object relationship).
pub(crate) fn object_rel_field(rv: &Arc<RoleView>, rel: &Arc<RelInfo>) -> FieldDef {
    let ty = target_type(rv, rel);
    let (view, info) = (rv.clone(), rel.clone());
    let resolve = resolver(move |p| {
        let (rv, rel) = (&view, &info);
        let id = identity(p.ctx)?;
        let Some(key) = parent_key(p.source, &rel.local_cols)? else {
            return Ok(Resolved::ok(Value::Null)); // NULL FK: no related row
        };
        let target = rv.table(&rel.target)?;
        let loader = p.ctx.scoped::<LoaderSet>().of_rel(
            "out",
            rel,
            p.args,
            || loader_key("out", &rel.key, ""),
            || {
                let proj = rv.projection(p.ctx, &p.info, target);
                let (rv, rel, target) = (rv.clone(), rel.clone(), target.clone());
                // A declared object relationship onto an unenforced (logical)
                // key could match several rows: at most one per parent is
                // read. A real key yields one anyway.
                let per_key = rel.unenforced.then_some(1);
                RelLoader::<Row>::new(Box::new(move |_, keys| {
                    let (rv, rel, target) = (rv.clone(), rel.clone(), target.clone());
                    let (id, proj) = (id.clone(), proj.clone());
                    Box::pin(async move {
                        let cols = &rel.target_cols;
                        let rows = rv.run_select_by_keys(&target, &proj, &id, cols, &keys, None, &[], per_key).await?;
                        Ok(rows.into_iter().filter_map(|(k, r)| Some((k, r.into_iter().next()?))).collect())
                    })
                }))
            },
        );
        let sig = loader.enqueue(key);
        let ctx = p.ctx.clone();
        Ok(Resolved::defer(async move {
            let Some(row) = loader.fetch(&ctx, &sig).await? else { return Ok(Value::Null) };
            count_rows(&ctx, 1)?;
            Ok(Value::Row(row))
        }))
    });
    FieldDef::new(ty, resolve).costs(Cost::Read).describe(&rel.description).deprecate(&rel.deprecated)
}

/// Rows of the target whose join columns match this row (an FK on the target
/// pointing here, or a declared array relationship).
pub(crate) fn array_rel_field(rv: &Arc<RoleView>, rel: &Arc<RelInfo>) -> FieldDef {
    let ty = target_type(rv, rel).non_null().list().non_null();
    let (view, info) = (rv.clone(), rel.clone());
    let resolve = resolver(move |p| {
        let (rv, rel) = (&view, &info);
        let id = identity(p.ctx)?;
        let Some(key) = parent_key(p.source, &rel.local_cols)? else {
            return Ok(Resolved::ok(Value::list(Vec::new())));
        };
        let la = ListArgs::from_args(p.args);
        let (limit, offset) = rv.page_bounds(&la)?;
        let target = rv.table(&rel.target)?;
        // One windowed query fetches up to limit+offset rows per parent; each
        // group is paged in memory.
        let loader = p.ctx.scoped::<LoaderSet>().of_rel(
            "in",
            rel,
            p.args,
            || loader_key("in", &rel.key, &args_signature(p.args)),
            || {
                let proj = rv.projection(p.ctx, &p.info, target);
                let (rv, rel, target, la) = (rv.clone(), rel.clone(), target.clone(), Arc::new(la));
                RelLoader::<Arc<Vec<Value>>>::new(Box::new(move |_, keys| {
                    let (rv, rel, target, la) = (rv.clone(), rel.clone(), target.clone(), la.clone());
                    let (id, proj) = (id.clone(), proj.clone());
                    Box::pin(async move {
                        let (cols, where_) = (&rel.target_cols, la.where_.as_deref());
                        let per_key = if limit == 0 { 0 } else { limit.saturating_add(offset) };
                        let rows = rv
                            .run_select_by_keys(&target, &proj, &id, cols, &keys, where_, &la.order_by, Some(per_key))
                            .await?;
                        let page = |rows: Vec<Row>| {
                            let rows = rows.into_iter().skip(offset as usize).take(limit as usize);
                            Arc::new(rows.map(Value::Row).collect())
                        };
                        Ok(rows.into_iter().map(|(k, rows)| (k, page(rows))).collect())
                    })
                }))
            },
        );
        let sig = loader.enqueue(key);
        let ctx = p.ctx.clone();
        Ok(Resolved::defer(async move {
            let page = loader.fetch(&ctx, &sig).await?.unwrap_or_default();
            count_rows(&ctx, page.len())?;
            Ok(Value::List(page))
        }))
    });
    let mut def =
        FieldDef::new(ty, resolve).costs(Cost::Page("limit")).describe(&rel.description).deprecate(&rel.deprecated);
    if let Ok(target) = rv.table(&rel.target) {
        let order_by = TypeRef::named(format!("{}_order_by", target.type_name));
        def = def
            .arg("where", target.where_arg())
            .arg("order_by", InputValueDef::new(order_by.non_null().list()))
            .arg("limit", InputValueDef::new(TypeRef::named("Int")))
            .arg("offset", InputValueDef::new(TypeRef::named("Int")));
    }
    def
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::testutil::{Gate, catalog, col, context, fk, pk};
    use gqlgate_catalog::Table;

    fn key(n: i64) -> Vec<Value> {
        vec![n.into()]
    }

    #[test]
    fn equal_keys_have_equal_signatures() {
        let sig = |v: Value| KeySig::of(&[v]);
        assert_eq!(sig(Value::Int(1)), sig(Value::Bool(true)));
        assert_eq!(sig(Value::Int(1)), sig(Value::UInt(1)));
        assert_eq!(sig(Value::Int(1)), sig(Value::Float(1.0)));
        assert_ne!(sig(Value::Int(1)), sig("1".into()));
        assert_ne!(sig(Value::Int(-1)), sig(Value::UInt(u64::MAX)));
        // Beyond 2^53 a float cannot stand for one integer.
        assert_ne!(sig(Value::Float(9_007_199_254_740_994.0)), sig(Value::Int(9_007_199_254_740_994)));
        assert_ne!(KeySig::of(&["a".into(), "bc".into()]), KeySig::of(&["ab".into(), "c".into()]));
        for (a, b, equal) in [
            ("1.50", "1.5", true),
            ("0.0", "0", true),
            ("-0.50", "-.5", true),
            ("10", "1", false),
            ("100", "1e2", false),
        ] {
            assert_eq!(plain_decimal(a) == plain_decimal(b), equal, "{a} {b}");
        }
    }

    #[test]
    fn character_columns_are_matched_by_weight() {
        assert!(weighted_key_col(&col("name", "varchar(50)")));
        assert!(!weighted_key_col(&col("id", "bigint")));
        // Binary strings compare byte-exact; no weight needed.
        let binary = Column { charset: "binary".into(), collation: "binary".into(), ..col("b", "varbinary(9)") };
        assert!(!weighted_key_col(&binary));
        // A collation name that is not a plain identifier is never inlined.
        let evil = Column { collation: "utf8mb4_bin) OR (1".into(), ..col("name", "varchar(50)") };
        assert!(!weighted_key_col(&evil));
    }

    async fn users() -> Gate {
        let email = Column { collation: "utf8mb4_general_ci".into(), ..col("email", "varchar(50)") };
        let table = Table::new("users", false, vec![pk("id", "bigint"), email]);
        Gate::offline(catalog(vec![table]), "roles: {r: {tables: {users: {select: true}}}}").await.expect("build")
    }

    /// The weights a *_ci PAD SPACE collation gives.
    fn weight(s: &str) -> Value {
        Value::Bytes(s.trim_end().to_uppercase().into_bytes().into())
    }

    #[tokio::test]
    async fn rows_match_keys_by_collation() {
        let g = users().await;
        let index = KeyIndex::new(g.table("r", "users"), &["email"]).expect("known column");
        assert_eq!(index.weight_exprs(), ["WEIGHT_STRING(`email`)"]);
        let keys: Vec<Vec<Value>> = ["a@x", "A@X", "b@x ", "c@x"].map(|k| vec![k.into()]).into();
        let mut rows: Vec<RowKey> =
            ["A@x", "b@X", "d@x", "a@x"].map(|e| RowKey { vals: vec![e.into()], weights: vec![weight(e)] }).into();
        rows.push(RowKey { vals: vec![Value::Null], weights: vec![Value::Null] });
        let mut weights = index.known_weights(&rows);
        // Only keys no row spells the same way need a question.
        let missing: Vec<Value> = index.missing_weights(&keys, &weights).into_iter().map(|(_, v)| v).collect();
        assert_eq!(missing, ["A@X".into(), "b@x ".into(), "c@x".into()]);
        for v in missing {
            weights.insert((0, KeyPart::of(&v)), weight_bytes(&weight(v.as_str().unwrap_or_default())));
        }
        // Both 'a@x' and 'A@X' (a to-one batch can hold both) get rows 0 and
        // 3; 'b@x ' matches 'b@X' despite case and trailing space.
        assert_eq!(index.pairs(&keys, &rows, &weights), [(0, 0), (0, 1), (1, 2), (3, 0), (3, 1)]);
    }

    /// Integer join columns match by value, without a weight query (there is
    /// no database here to ask).
    #[tokio::test]
    async fn plain_columns_match_by_value() {
        let g = users().await;
        let index = KeyIndex::new(g.table("r", "users"), &["id"]).expect("known column");
        assert!(index.weight_exprs().is_empty());
        let rows = [RowKey { vals: key(2), weights: Vec::new() }];
        let pairs = index.match_rows(g.view("r"), &[key(1), key(2)], &rows).await;
        assert_eq!(pairs.expect("no query"), [(0, 1)]);
        assert!(KeyIndex::new(g.table("r", "users"), &["nope"]).is_err());
    }

    /// Loads n -> 10n for even n, recording the batch sizes.
    fn tens(batches: &Arc<Mutex<Vec<usize>>>) -> RelLoader<i64> {
        let batches = batches.clone();
        RelLoader::new(Box::new(move |_, keys| {
            batches.lock().push(keys.len());
            let found = keys.iter().filter_map(|k| Some((KeySig::of(k), k.first()?.as_i64()? * 10)));
            let found = found.filter(|(_, v)| v % 20 == 0).collect();
            Box::pin(async move { Ok(found) })
        }))
    }

    #[tokio::test]
    async fn keys_registered_between_flushes_are_one_batch() {
        let ctx = context("r", "{}");
        let batches = Arc::default();
        let loader = tens(&batches);
        let sigs: Vec<KeySig> = [1, 2, 2, 4].map(|n| loader.enqueue(key(n))).into();
        for (sig, want) in sigs.iter().zip([None, Some(20), Some(20), Some(40)]) {
            assert_eq!(loader.fetch(&ctx, sig).await.expect("loads"), want);
        }
        // A deeper level of a recursive relationship: only new keys are read.
        let (old, new) = (loader.enqueue(key(2)), loader.enqueue(key(6)));
        assert_eq!(loader.fetch(&ctx, &new).await.expect("loads"), Some(60));
        assert_eq!(loader.fetch(&ctx, &old).await.expect("loads"), Some(20));
        assert_eq!(*batches.lock(), [3, 1]);
    }

    #[tokio::test]
    async fn huge_batches_are_split_below_the_placeholder_limit() {
        let ctx = context("r", "{}");
        let batches = Arc::default();
        let loader = tens(&batches);
        let mut last = None;
        for n in 0..=MAX_KEY_PARAMS as i64 {
            last = Some(loader.enqueue(key(n)));
        }
        let last = last.expect("registered");
        assert_eq!(loader.fetch(&ctx, &last).await.expect("loads"), Some(MAX_KEY_PARAMS as i64 * 10));
        assert_eq!(*batches.lock(), [MAX_KEY_PARAMS, 1]);
    }

    #[tokio::test]
    async fn a_failed_batch_fails_every_parent() {
        let ctx = context("r", "{}");
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let loader = RelLoader::<i64>::new(Box::new(move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Err("boom".into()) })
        }));
        let sigs = [1, 2].map(|n| loader.enqueue(key(n)));
        for sig in &sigs {
            assert_eq!(loader.fetch(&ctx, sig).await.unwrap_err().message, "boom");
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn loaders_are_shared_by_relationship_and_arguments() {
        let set = LoaderSet::default();
        let rel = |name: &str| {
            Arc::new(RelInfo {
                name: name.into(),
                key: name.into(),
                fk: Some(fk("f", "t", "c", "r", "id")),
                outgoing: false,
                target: "t".into(),
                local_cols: Vec::new(),
                target_cols: Vec::new(),
                unenforced: false,
                description: String::new(),
                deprecated: String::new(),
                filterable: false,
                agg_name: Arc::default(),
            })
        };
        let args = |limit: i64| Arc::new(Map::from([("limit".into(), limit.into())]));
        let get = |kind, rel: &Arc<RelInfo>, args: &Arc<Map>| {
            set.of_rel(kind, rel, args, || loader_key(kind, &rel.key, &args_signature(args)), || Mutex::new(0))
        };
        let (posts, users, two) = (rel("posts"), rel("users"), args(2));
        let first = get("in", &posts, &two);
        assert!(Arc::ptr_eq(&first, &get("in", &posts, &two)));
        // Another selection site with equal arguments.
        assert!(Arc::ptr_eq(&first, &get("in", &posts, &args(2))));
        assert!(!Arc::ptr_eq(&first, &get("in", &posts, &args(3))));
        assert!(!Arc::ptr_eq(&first, &get("in", &users, &two)));
        assert!(!Arc::ptr_eq(&first, &get("out", &posts, &two)));
    }

    #[tokio::test]
    async fn field_batches_resolve_once_and_fail_alone() {
        let ctx = context("r", "{}");
        let double = |ps: Vec<i64>| async move { Ok(ps.into_iter().map(|p| Value::Int(p * 2)).collect()) };
        let batcher = FieldBatcher::new("object field t.f");
        let tickets = [1, 2, 3].map(|p| batcher.add(p));
        for (t, want) in tickets.into_iter().zip([2, 4, 6]) {
            assert_eq!(batcher.get(&ctx, t, double).await.expect("resolves"), Value::Int(want));
        }
        let bad = [batcher.add(1), batcher.add(2)];
        for t in bad {
            let err = batcher.get(&ctx, t, |_| async { Ok(vec![Value::Null]) }).await.unwrap_err();
            assert_eq!(err.message, "object field t.f: ResolveBatch returned 1 results for 2 rows");
        }
        // A later batch is unaffected.
        let t = batcher.add(5);
        assert_eq!(batcher.get(&ctx, t, double).await.expect("resolves"), Value::Int(10));
    }

    #[test]
    fn parent_keys() {
        let source = Value::map(Map::from([("a".into(), 1_i64.into()), ("b".into(), Value::Null)]));
        assert_eq!(parent_key(&source, &["a"]).expect("readable"), Some(key(1)));
        assert_eq!(parent_key(&source, &["a", "b"]).expect("readable"), None);
        // A row that was read without the column is a bug, not a NULL.
        let shape = gqlgate_graphql::RowShape::new(["a"]);
        let row = Value::Row(Row::new(shape, vec![1_i64.into()]));
        assert!(parent_key(&row, &["b"]).unwrap_err().message.contains("was not read"));
    }
}
