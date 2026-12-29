//! Writes.
//!
//! TiDB has no RETURNING clause, so everything a mutation reports back (the
//! rows for `returning`, the input of the role's write check) is read inside
//! the mutation's own transaction, which sees its uncommitted writes:
//!
//!   - insert runs one INSERT per object and records each row's primary key
//!     (the supplied values, or LAST_INSERT_ID for an AUTO_INCREMENT /
//!     AUTO_RANDOM column: one row per statement, so the id is that row's
//!     even when AUTO_RANDOM values are not contiguous);
//!   - update and delete first lock the rows they will touch with
//!     `SELECT <key> .. WHERE <where> AND <update/delete filter> FOR UPDATE`
//!     and then write exactly those keys, so the rows written, checked and
//!     returned are the same rows.
//!
//! The write check (insert.check / update.check) then counts the written rows
//! that do not satisfy it (`(<check>) IS NOT TRUE`, so a check that comes out
//! NULL fails too), and any such row rolls the whole mutation back. The same
//! statement counts the rows found at all: a written row that cannot be found
//! again by its key fails the check too (see `stored_forms`). It runs after
//! the before-hooks and the write but before the after-hooks, so an after-hook
//! never sees rows that are about to be rolled back.
//!
//! `returning` rows are re-read through the role's SELECT permission (its
//! columns and row filter): a written row the role cannot read is written but
//! not returned. Which rows a delete removes depends only on the DELETE
//! permission; the rows are read for `returning` before they are deleted.
//!
//! Without `returning` and without a check, update and delete run as one plain
//! statement (no key list in memory, however many rows match).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gqlgate_catalog::{Column, Table};
use gqlgate_config::quote;
use gqlgate_db::{DbError, Isolation, Tx};
use gqlgate_graphql::{ExecContext, FieldError, Map, Row, Value};
use gqlgate_rbac::{Filter, Identity, OpAccess};

use crate::errors::{
    CODE_DATABASE_ERROR, check_failed, check_unverifiable, internal_error, invalid_input, permission_error,
};
use crate::hooks::{MutationEvent, MutationOp};
use crate::limits::{commit_answered, commit_sent, count_rows, note_commit};
use crate::read::{rbac_cond, select_list};
use crate::runtime::{Projection, RoleView, TableInfo};
use crate::scalars::bind_value;
use crate::sql::{Condition, combine, in_condition, placeholders, quote_ident, quoted_list};

/// Tunes one update or delete.
#[derive(Default)]
pub(crate) struct WriteOpts {
    /// Collects the written rows, as the role may read them.
    pub returning: Option<Arc<Projection>>,
    /// The columns that identify one row: the unique key a `_by_<key>`
    /// mutation addresses, or None for the primary key.
    pub key_cols: Option<Vec<Arc<str>>>,
}

/// The values of a row's key columns.
type Key = Vec<Value>;

/// Bounds the parameters of one `(key) IN (..)` statement.
const KEY_CHUNK_PARAMS: usize = 1000;

/// Splits key tuples into groups small enough for one statement.
fn chunk_keys(keys: &[Key], width: usize) -> std::slice::Chunks<'_, Key> {
    keys.chunks((KEY_CHUNK_PARAMS / width.max(1)).max(1))
}

impl RoleView {
    /// Starts the transaction of one mutation.
    ///
    /// It is READ COMMITTED: in TiDB's (default) pessimistic mode every
    /// statement then reads the latest committed data. Under REPEATABLE READ
    /// only the locking statements (`lock_keys` and the DML) would; the plain
    /// SELECTs that read `returning` and evaluate the write check would see
    /// the transaction's start snapshot: a row another transaction changed
    /// (and committed) while this one waited for its lock would be returned,
    /// and checked, as it was before. Rows this transaction has locked cannot
    /// change under it, so each statement still sees them as this transaction
    /// left them.
    async fn begin(&self) -> Result<Tx, FieldError> {
        self.db()?.begin(Isolation::ReadCommitted).await.map_err(|e| self.db_err(e))
    }

    /// Ends a mutation's transaction: commits when `res` is Ok, else rolls
    /// back before the error is answered.
    async fn finish<T>(&self, ctx: &ExecContext, tx: Tx, res: Result<T, FieldError>) -> Result<T, FieldError> {
        match res {
            Ok(out) => self.commit(ctx, tx).await.map(|()| out),
            Err(err) => {
                // If this fails the connection is cut, which rolls back too.
                if let Err(e) = tx.rollback().await {
                    tracing::debug!(role = &*self.role, err = %e, "rolling back a mutation");
                }
                Err(err)
            }
        }
    }

    /// Commits, telling a rejected commit (nothing was written) from one whose
    /// outcome is unknown. The COMMIT runs in its own task: a request that is
    /// dropped now (timeout, client gone) must not interrupt it halfway.
    async fn commit(&self, ctx: &ExecContext, tx: Tx) -> Result<(), FieldError> {
        let ctx = ctx.clone();
        commit_sent(&ctx);
        let task = tokio::spawn(async move {
            let res = tx.commit().await;
            match &res {
                Ok(()) => note_commit(&ctx),
                Err(e) if outcome_unknown(e) => return res,
                Err(_) => {}
            }
            commit_answered(&ctx);
            res
        });
        match task.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) if !outcome_unknown(&e) => Err(self.db_err(e)),
            Ok(Err(e)) => Err(self.unknown_outcome(&e)),
            // The runtime is shutting down.
            Err(e) => Err(self.unknown_outcome(&e)),
        }
    }

    fn unknown_outcome(&self, err: &dyn std::fmt::Display) -> FieldError {
        tracing::error!(role = &*self.role, err = %err, "commit outcome unknown");
        let mut message =
            "the connection to the database failed while the mutation was being committed: it may or may \
                           not have been applied; check before retrying it"
                .to_owned();
        if self.shared.cfg.server.expose_db_errors {
            message = format!("{message} ({err})");
        }
        let mut ext = Map::new();
        ext.insert("code".into(), CODE_DATABASE_ERROR.into());
        ext.insert("outcome_unknown".into(), true.into());
        FieldError { message, extensions: Some(Arc::new(ext)) }
    }

    async fn exec(&self, tx: &Tx, sql: &str, args: &[Value]) -> Result<gqlgate_db::ExecResult, FieldError> {
        self.log_sql(sql, args);
        tx.exec(sql, args).await.map_err(|e| self.db_err(e))
    }

    async fn rows(&self, tx: &Tx, sql: &str, args: &[Value]) -> Result<Vec<Vec<Value>>, FieldError> {
        self.log_sql(sql, args);
        Ok(tx.query(sql, args).await.map_err(|e| self.db_err(e))?.rows)
    }

    /// Inserts the objects in one transaction and returns the number of
    /// inserted rows, plus the inserted rows as the role may read them when
    /// `returning` is set.
    pub(crate) async fn run_insert(
        &self,
        ctx: &ExecContext,
        ti: &TableInfo,
        id: &Identity,
        objects: &[Value],
        returning: Option<Arc<Projection>>,
    ) -> Result<(u64, Vec<Row>), FieldError> {
        let table = &ti.table;
        let Some(oa) = &ti.access.insert else {
            return Err(self.not_permitted("insert into", table));
        };
        if objects.is_empty() {
            return Err(invalid_input("objects must not be empty"));
        }
        if oa.check.is_some() && table.primary_key.is_empty() {
            return Err(internal_error(format!(
                "insert into {}: the role's insert check needs a primary key to find the inserted rows",
                quote(&table.name)
            )));
        }
        let returning = returning.filter(|_| ti.access.select.is_some() && !table.primary_key.is_empty());
        // Resolve every object's values first, so lifecycle hooks see the full
        // batch (with presets applied) before anything is written.
        let mut rows = Vec::with_capacity(objects.len());
        for object in objects {
            let object = object.as_map().ok_or_else(|| invalid_input("insert objects must be objects"))?;
            let row = written_values(ti, oa, object, id)?;
            if row.is_empty() {
                return Err(invalid_input(format!("insert object for {} has no columns", quote(&table.name))));
            }
            rows.push(row);
        }
        let tx = self.begin().await?;
        let res = self.insert_in(ctx, &tx, ti, id, oa, &rows, returning.as_deref()).await;
        self.finish(ctx, tx, res).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_in(
        &self,
        ctx: &ExecContext,
        tx: &Tx,
        ti: &TableInfo,
        id: &Identity,
        oa: &OpAccess,
        rows: &[Map],
        returning: Option<&Projection>,
    ) -> Result<(u64, Vec<Row>), FieldError> {
        let table = &*ti.table;
        let pk = &table.primary_key;
        let check = oa.check.as_deref();
        let need_keys = returning.is_some() || check.is_some();
        let mut ev = self.event(MutationOp::Insert, ctx, tx, ti, id, rows);
        self.shared.hooks.run_before(&ev).await?;

        // Before writing: does an existing row already answer to a key this
        // insert supplies? Then a lookup by that key after the insert could
        // find that row instead of the new one (see `stored_forms`).
        let mut stale = false;
        if need_keys && !exact_key(table, pk) {
            let supplied = rows.iter().filter_map(|row| inserted_key(table, row, 0)).collect();
            let stored = self.stored_forms(tx, table, pk, supplied).await?;
            stale = self.any_row_outside(tx, ti, pk, &stored, &[]).await?;
        }

        let target = self.qualified(table);
        let mut affected = 0;
        let mut keys = Vec::new();
        for row in rows {
            let (cols, args) = in_column_order(table, row);
            let sql = format!("INSERT INTO {target} ({}) VALUES ({})", quoted_list(&cols), placeholders(args.len()));
            let res = self.exec(tx, &sql, &args).await?;
            affected += res.affected;
            if !need_keys {
                continue;
            }
            match inserted_key(table, row, res.last_insert_id) {
                Some(key) => keys.push(key),
                None if check.is_some() => {
                    return Err(invalid_input(format!(
                        "insert into {}: the role's insert check needs each inserted row's primary key, but it is \
                         generated by a column default here; supply the key explicitly",
                        quote(&table.name)
                    )));
                }
                None => {} // cannot be found again: left out of returning
            }
        }
        if need_keys {
            keys = self.stored_forms(tx, table, pk, keys).await?;
        }
        if stale {
            if check.is_some() {
                return Err(check_unverifiable("insert", &table.name));
            }
            keys.clear(); // the rows cannot be told apart: none are returned
        }
        if let Some(check) = check {
            self.verify_check(tx, ti, id, check, pk, &keys, "insert").await?;
        }
        // returning is read (and counted against max_response_rows) before the
        // after-hooks, so a read that fails or goes over the limit rolls the
        // insert back before any after-hook has acted on it.
        let out = match returning {
            Some(proj) => self.read_rows(ctx, tx, ti, proj, id, pk, &keys).await?,
            None => Vec::new(),
        };
        ev.affected = affected;
        self.shared.hooks.run_after(&ev).await?;
        Ok((affected, out))
    }

    /// Updates the rows matching `where_` (and the role's update filter) and
    /// returns how many matched, plus the updated rows as the role may read
    /// them when `opts.returning` is set.
    pub(crate) async fn run_update(
        &self,
        ctx: &ExecContext,
        ti: &TableInfo,
        id: &Identity,
        set: &Map,
        where_: Condition,
        opts: WriteOpts,
    ) -> Result<(u64, Vec<Row>), FieldError> {
        let Some(oa) = &ti.access.update else {
            return Err(self.not_permitted("update on", &ti.table));
        };
        let set = written_values(ti, oa, set, id)?;
        if set.is_empty() {
            return Err(invalid_input("_set must contain at least one column"));
        }
        let cond = combine([Some(where_), rbac_cond(oa, id)?]);
        if (opts.returning.is_some() || oa.check.is_some()) && opts.key_cols(ti).is_empty() {
            return Err(internal_error(format!(
                "update on {}: returning and the update check need a primary key",
                quote(&ti.table.name)
            )));
        }
        let tx = self.begin().await?;
        let res = self.update_in(ctx, &tx, ti, id, oa, set, cond, &opts).await;
        self.finish(ctx, tx, res).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn update_in(
        &self,
        ctx: &ExecContext,
        tx: &Tx,
        ti: &TableInfo,
        id: &Identity,
        oa: &OpAccess,
        set: Map,
        cond: Condition,
        opts: &WriteOpts,
    ) -> Result<(u64, Vec<Row>), FieldError> {
        let table = &*ti.table;
        let check = oa.check.as_deref();
        // The values match the insert path's contract: SQL column names,
        // presets applied, so a hook sees what is actually written.
        let values = [set];
        let [set] = &values;
        let mut ev = self.event(MutationOp::Update, ctx, tx, ti, id, &values);
        self.shared.hooks.run_before(&ev).await?;

        let (cols, set_args) = in_column_order(table, set);
        let assignments: Vec<String> = cols.iter().map(|c| format!("{} = ?", quote_ident(c))).collect();
        let update = format!("UPDATE {} SET {} WHERE ", self.qualified(table), assignments.join(", "));
        let write = async |cond: Condition| {
            let args: Vec<Value> = set_args.iter().cloned().chain(cond.args).collect();
            self.exec(tx, &format!("{update}{}", cond.sql), &args).await
        };

        let mut out = Vec::new();
        if opts.returning.is_none() && check.is_none() {
            ev.affected = write(cond).await?.affected;
        } else {
            let key_cols = opts.key_cols(ti);
            let keys = self.lock_keys(tx, ti, key_cols, &cond).await?;
            // The keys the rows will have afterwards: a key column _set
            // assigns takes its value in the form the column stores it.
            let mut new_keys = None;
            let mut stale = false;
            let moved = moved_cols(key_cols, set);
            if !moved.is_empty() {
                let assigned = moved.iter().filter_map(|c| set.get(c).cloned()).collect();
                let stored = self.stored_forms(tx, table, &moved, vec![assigned]).await?;
                let assigned: Map = moved.into_iter().zip(stored.into_iter().flatten()).collect();
                let moved_keys = moved_keys(key_cols, &keys, &assigned);
                // Another row already answering to a new key could be found in
                // place of an updated one (see `stored_forms`).
                if !exact_key(table, key_cols) {
                    stale = self.any_row_outside(tx, ti, key_cols, &moved_keys, &keys).await?;
                }
                new_keys = Some(moved_keys);
            }
            for chunk in chunk_keys(&keys, key_cols.len()) {
                ev.affected += write(in_condition(key_cols, chunk)).await?.affected;
            }
            let mut keys = new_keys.unwrap_or(keys);
            if stale {
                if check.is_some() {
                    return Err(check_unverifiable("update", &table.name));
                }
                keys.clear(); // the rows cannot be told apart: none are returned
            }
            if let Some(check) = check {
                self.verify_check(tx, ti, id, check, key_cols, &keys, "update").await?;
            }
            // As for insert: returning first, then the after-hooks.
            if let Some(proj) = &opts.returning {
                out = self.read_rows(ctx, tx, ti, proj, id, key_cols, &keys).await?;
            }
        }
        self.shared.hooks.run_after(&ev).await?;
        Ok((ev.affected, out))
    }

    /// Deletes the rows matching `where_` (and the role's delete filter) and
    /// returns how many were deleted, plus, when `opts.returning` is set, the
    /// deleted rows the role may read, as they were before the delete. Which
    /// rows are deleted never depends on the select permission.
    pub(crate) async fn run_delete(
        &self,
        ctx: &ExecContext,
        ti: &TableInfo,
        id: &Identity,
        where_: Condition,
        opts: WriteOpts,
    ) -> Result<(u64, Vec<Row>), FieldError> {
        let Some(oa) = &ti.access.delete else {
            return Err(self.not_permitted("delete on", &ti.table));
        };
        let cond = combine([Some(where_), rbac_cond(oa, id)?]);
        if opts.returning.is_some() && opts.key_cols(ti).is_empty() {
            return Err(internal_error(format!("delete on {}: returning needs a primary key", quote(&ti.table.name))));
        }
        let tx = self.begin().await?;
        let res = self.delete_in(ctx, &tx, ti, id, cond, &opts).await;
        self.finish(ctx, tx, res).await
    }

    async fn delete_in(
        &self,
        ctx: &ExecContext,
        tx: &Tx,
        ti: &TableInfo,
        id: &Identity,
        cond: Condition,
        opts: &WriteOpts,
    ) -> Result<(u64, Vec<Row>), FieldError> {
        let mut ev = self.event(MutationOp::Delete, ctx, tx, ti, id, &[]);
        self.shared.hooks.run_before(&ev).await?;
        let delete = format!("DELETE FROM {} WHERE ", self.qualified(&ti.table));
        let mut out = Vec::new();
        if let Some(proj) = &opts.returning {
            // The DELETE permission alone decides the rows (locked here); the
            // SELECT permission only decides which of them are shown.
            let key_cols = opts.key_cols(ti);
            let keys = self.lock_keys(tx, ti, key_cols, &cond).await?;
            out = self.read_rows(ctx, tx, ti, proj, id, key_cols, &keys).await?;
            for chunk in chunk_keys(&keys, key_cols.len()) {
                let cond = in_condition(key_cols, chunk);
                ev.affected += self.exec(tx, &format!("{delete}{}", cond.sql), &cond.args).await?.affected;
            }
        } else {
            ev.affected = self.exec(tx, &format!("{delete}{}", cond.sql), &cond.args).await?.affected;
        }
        self.shared.hooks.run_after(&ev).await?;
        Ok((ev.affected, out))
    }

    fn not_permitted(&self, what: &str, table: &Table) -> FieldError {
        permission_error(format!("{what} {} is not permitted for role {}", quote(&table.name), quote(&self.role)))
    }

    fn event<'a>(
        &'a self,
        op: MutationOp,
        ctx: &'a ExecContext,
        tx: &'a Tx,
        ti: &'a TableInfo,
        id: &'a Identity,
        values: &'a [Map],
    ) -> MutationEvent<'a> {
        MutationEvent { op, table: &ti.table.name, role: &self.role, claims: &id.claims, values, affected: 0, tx, ctx }
    }

    /// Fails with a permission error when any of the written rows (identified
    /// by `key_cols`/`keys`) does not satisfy the role's write check. It fails
    /// closed: every key must find its row, so a written row that cannot be
    /// found again by its key fails the check instead of escaping it.
    #[allow(clippy::too_many_arguments)]
    async fn verify_check(
        &self,
        tx: &Tx,
        ti: &TableInfo,
        id: &Identity,
        check: &Filter,
        key_cols: &[Arc<str>],
        keys: &[Key],
        op: &str,
    ) -> Result<(), FieldError> {
        let (check_sql, check_args) = check.sql(&id.claims).map_err(permission_error)?;
        let select = format!(
            "SELECT COUNT(*), COALESCE(SUM(({check_sql}) IS NOT TRUE), 0) FROM {} WHERE ",
            self.qualified(&ti.table)
        );
        for chunk in chunk_keys(&distinct_keys(keys), key_cols.len()) {
            let cond = in_condition(key_cols, chunk);
            let args: Vec<Value> = check_args.iter().cloned().chain(cond.args).collect();
            let rows = self.rows(tx, &format!("{select}{}", cond.sql), &args).await?;
            let counts = rows.first().and_then(|row| match row.as_slice() {
                [found, bad] => Some((count_value(found)?, count_value(bad)?)),
                _ => None,
            });
            // Whatever cannot be read as a count is no proof either.
            let Some((found, bad)) = counts else {
                return Err(check_unverifiable(op, &ti.table.name));
            };
            if bad > 0 {
                return Err(check_failed(op, &ti.table.name));
            }
            if found != chunk.len() as u64 {
                return Err(check_unverifiable(op, &ti.table.name));
            }
        }
        Ok(())
    }

    /// Converts every value of a [`cast_type`] column to the form the column
    /// stores, by the database. Other values are kept.
    ///
    /// A write identifies its rows by key values that did not come from the
    /// database: an insert's supplied keys, an update's new key from _set. The
    /// database may store such a value in another form (a DECIMAL rounded to
    /// its scale, a DATETIME rounded to its fractional seconds, BINARY(n)
    /// zero-padded), and a lookup by the value as sent then misses the row (or
    /// finds another). CAST is evaluated like the assignment. Two guards keep
    /// the write check fail-closed whatever the type:
    ///
    ///   - `verify_check` requires every key to find its row, so a row that
    ///     cannot be found again fails the check rather than escaping it;
    ///   - for key types whose comparison is not exact (anything but integer
    ///     and character columns), `any_row_outside` makes sure, before the
    ///     write, that no existing row already answers to one of the keys;
    ///     otherwise the lookup after the write could find that row instead of
    ///     the written one.
    async fn stored_forms(
        &self,
        tx: &Tx,
        table: &Table,
        key_cols: &[Arc<str>],
        mut keys: Vec<Key>,
    ) -> Result<Vec<Key>, FieldError> {
        let casts: Vec<Option<Cast>> = key_cols.iter().map(|c| table.column(c).and_then(|c| cast_type(c))).collect();
        let mut todo: Vec<(&str, &mut Value)> = Vec::new();
        for key in &mut keys {
            for (cast, value) in casts.iter().zip(key) {
                match cast {
                    Some(cast) if !value.is_null() && !(cast.unless_text && value.as_str().is_some()) => {
                        todo.push((&cast.to, value));
                    }
                    _ => {}
                }
            }
        }
        for chunk in todo.chunks_mut(KEY_CHUNK_PARAMS) {
            let exprs: Vec<String> = chunk.iter().map(|(cast, _)| format!("CAST(? AS {cast})")).collect();
            let args: Vec<Value> = chunk.iter().map(|(_, value)| (**value).clone()).collect();
            let rows = self.rows(tx, &format!("SELECT {}", exprs.join(", ")), &args).await?;
            let stored = rows.into_iter().next().filter(|row| row.len() == chunk.len());
            let stored = stored.ok_or_else(|| self.db_err(DbError::Other("sql: no rows in result set".to_owned())))?;
            for ((_, value), stored) in chunk.iter_mut().zip(stored) {
                **value = stored;
            }
        }
        Ok(keys)
    }

    /// Whether an existing row answers to one of `keys`, other than the rows
    /// whose keys (as read from the database) are in `except`.
    async fn any_row_outside(
        &self,
        tx: &Tx,
        ti: &TableInfo,
        key_cols: &[Arc<str>],
        keys: &[Key],
        except: &[Key],
    ) -> Result<bool, FieldError> {
        let except: HashSet<KeyText> = except.iter().map(|k| key_text(k)).collect();
        let select = format!("SELECT {} FROM {} WHERE ", quoted_list(key_cols), self.qualified(&ti.table));
        for chunk in chunk_keys(&distinct_keys(keys), key_cols.len()) {
            let cond = in_condition(key_cols, chunk);
            let found = self.rows(tx, &format!("{select}{}", cond.sql), &cond.args).await?;
            if found.iter().any(|k| !except.contains(&key_text(k))) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Selects (and, in a pessimistic transaction, locks) the key of every row
    /// matching `cond`, in key order. OF limits the locks to the target table:
    /// rows a filter's subquery reads elsewhere are not locked.
    async fn lock_keys(
        &self,
        tx: &Tx,
        ti: &TableInfo,
        key_cols: &[Arc<str>],
        cond: &Condition,
    ) -> Result<Vec<Key>, FieldError> {
        let cols = quoted_list(key_cols);
        let sql = format!(
            "SELECT {cols} FROM {} WHERE {} ORDER BY {cols} FOR UPDATE OF {}",
            self.qualified(&ti.table),
            cond.sql,
            quote_ident(&ti.table.name)
        );
        self.rows(tx, &sql, &cond.args).await
    }

    /// Reads the rows with the given keys as the role may see them (its select
    /// columns and row filter) in the mutation's transaction. Rows come back
    /// in the order of `keys`; rows the role cannot read are left out. They
    /// count against the request's response row budget.
    #[allow(clippy::too_many_arguments)]
    async fn read_rows(
        &self,
        ctx: &ExecContext,
        tx: &Tx,
        ti: &TableInfo,
        proj: &Projection,
        id: &Identity,
        key_cols: &[Arc<str>],
        keys: &[Key],
    ) -> Result<Vec<Row>, FieldError> {
        let mut out = Vec::new();
        let Some(sel) = ti.access.select.as_deref().filter(|_| !keys.is_empty()) else {
            return Ok(out);
        };
        let filter = rbac_cond(sel, id)?;
        // The key columns ride along (they may be unreadable for the role) to
        // put the rows back in key order.
        let (list, extra) = select_list(proj);
        let select = format!("SELECT {list}, {} FROM {} WHERE ", quoted_list(key_cols), self.qualified(&ti.table));
        for chunk in chunk_keys(keys, key_cols.len()) {
            let cond = combine([Some(in_condition(key_cols, chunk)), filter.clone()]);
            let sql = format!("{select}{}", cond.sql);
            let (rows, mut raw_keys) =
                self.scan_rows(tx.into(), proj, extra + key_cols.len(), &sql, &cond.args).await?;
            raw_keys.iter_mut().for_each(|k| drop(k.drain(..extra)));
            count_rows(ctx, rows.len())?;
            out.extend(order_by_keys(chunk, rows, &raw_keys));
        }
        Ok(out)
    }
}

impl WriteOpts {
    /// The columns that identify one row for this write.
    fn key_cols<'a>(&'a self, ti: &'a TableInfo) -> &'a [Arc<str>] {
        self.key_cols.as_deref().unwrap_or(&ti.table.primary_key)
    }
}

/// Whether a failed COMMIT may have been applied all the same. A server that
/// answers has rolled back, except for TiDB's "execution result undetermined"
/// (8501); without an answer there is no telling.
fn outcome_unknown(err: &DbError) -> bool {
    err.code().is_none_or(|code| code == 8501)
}

/// Resolves the values one insert object or `_set` writes, by column name:
/// the client's fields plus the presets, presets winning.
fn written_values(ti: &TableInfo, oa: &OpAccess, input: &Map, id: &Identity) -> Result<Map, FieldError> {
    let mut out = Map::new();
    for (field, value) in input {
        // Writability is re-checked here (not only via the input type) so that
        // values smuggled in through variables cannot reach columns the role
        // may not write, preset and generated columns included.
        let col = ti.field_to_col.get(field).filter(|c| {
            oa.column_set.contains(&c.name) && !c.generated && !oa.presets.iter().any(|p| p.column.name == c.name)
        });
        let col = col.ok_or_else(|| invalid_input(format!("column for field {} is not writable", quote(field))))?;
        out.insert(col.name.clone(), bind_value(col, value).map_err(invalid_input)?);
    }
    for p in &oa.presets {
        out.insert(p.column.name.clone(), p.value(&id.claims).map_err(permission_error)?);
    }
    Ok(out)
}

/// The columns and values of a written row, in table order.
fn in_column_order<'a>(table: &'a Table, row: &Map) -> (Vec<&'a str>, Vec<Value>) {
    table.columns.iter().filter_map(|c| Some((&*c.name, row.get(&c.name)?.clone()))).unzip()
}

/// Works out the primary key of a row one INSERT just wrote: the supplied (or
/// preset) value of each key column, or the statement's LAST_INSERT_ID for an
/// AUTO_INCREMENT / AUTO_RANDOM column left to the database. None when a key
/// column was filled by a column default.
fn inserted_key(table: &Table, row: &Map, last_id: u64) -> Option<Key> {
    let value = |name: &Arc<str>| {
        let col = table.column(name)?;
        let generated = col.auto_increment || col.auto_random;
        match row.get(name) {
            Some(v) if !v.is_null() && !(generated && is_zero_number(v)) => Some(v.clone()),
            _ if generated && last_id != 0 => Some(if col.column_type.contains("unsigned") {
                Value::from(last_id)
            } else {
                Value::Int(last_id.cast_signed())
            }),
            _ => None,
        }
    };
    table.primary_key.iter().map(value).collect()
}

/// A numeric zero, which an AUTO_INCREMENT column treats like NULL (it
/// generates the next id).
fn is_zero_number(v: &Value) -> bool {
    match v {
        Value::Int(n) => *n == 0,
        Value::Float(f) => *f == 0.0,
        Value::Bool(b) => !b,
        Value::Str(s) => &**s == "0",
        _ => false,
    }
}

/// A COUNT or SUM (a DECIMAL, so text) as a number; None for anything that is
/// not a non-negative integer.
fn count_value(v: &Value) -> Option<u64> {
    match v {
        Value::Int(n) => u64::try_from(*n).ok(),
        Value::UInt(n) => Some(*n),
        Value::Str(s) => s.parse().ok(),
        _ => None,
    }
}

/// How a value takes the form a column stores.
#[derive(Debug, PartialEq)]
struct Cast {
    to: String,
    /// Text is kept as sent.
    unless_text: bool,
}

/// The cast that converts a value for a column of this type the way storing
/// it would, or None when the value is looked up as sent.
fn cast_type(c: &Column) -> Option<Cast> {
    let cast = |to: &str| Some(Cast { to: to.to_owned(), unless_text: false });
    let name = match &*c.data_type.to_lowercase() {
        "decimal" | "numeric" => "DECIMAL",
        "datetime" | "timestamp" => "DATETIME",
        "time" => "TIME",
        "date" => return cast("DATE"),
        "binary" => "BINARY",
        // A number (a preset from a claim) would be compared numerically:
        // 5 also equals '05', and no index helps.
        "char" | "varchar" => return Some(Cast { to: "CHAR".to_owned(), unless_text: true }),
        _ => return None,
    };
    // The "(M)" / "(M,D)" of the column type.
    let compact: String = c.column_type.chars().filter(|c| *c != ' ').collect();
    let args = compact.split_once('(').and_then(|(_, rest)| rest.split_once(')')).map(|(args, _)| args);
    let numbers = |a: &&str| a.split(',').all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    match args.filter(numbers) {
        Some(args) => cast(&format!("{name}({args})")),
        None => cast(name),
    }
}

/// Whether every key column compares exactly: integers (a value equals the
/// stored integer only when it is that integer) and character columns (the
/// comparison uses the column's collation, as does its unique index, so a
/// value that matches an existing row is a duplicate).
fn exact_key(table: &Table, key_cols: &[Arc<str>]) -> bool {
    key_cols.iter().all(|name| {
        table.column(name).is_some_and(|c| {
            matches!(
                &*c.data_type.to_lowercase(),
                "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "char" | "varchar"
            )
        })
    })
}

/// A key tuple in a form in which a bound input value and the value read back
/// for the same key are equal (5 / 5.0 / "5"). None is NULL.
type KeyText = Vec<Option<Vec<u8>>>;

fn key_text(key: &[Value]) -> KeyText {
    // Every integral double below this converts exactly.
    const LIMIT: f64 = 1e30;
    let text = |v: &Value| {
        Some(match v {
            Value::Null => return None,
            Value::Bytes(b) => b.to_vec(),
            Value::Str(s) => s.as_bytes().to_vec(),
            Value::Bool(b) => vec![b'0' + u8::from(*b)],
            Value::Float(f) if f.fract() == 0.0 && f.abs() < LIMIT => (*f as i128).to_string().into_bytes(),
            Value::Float(f) => f.to_string().into_bytes(),
            Value::DateTime(t) => t.to_string().into_bytes(),
            Value::Date(d) => d.to_string().into_bytes(),
            v => gqlgate_graphql::gofmt::format_value(v).into_bytes(),
        })
    };
    key.iter().map(text).collect()
}

/// Drops repeated key tuples, keeping first-seen order.
fn distinct_keys(keys: &[Key]) -> Vec<Key> {
    let mut seen = HashSet::with_capacity(keys.len());
    keys.iter().filter(|k| seen.insert(key_text(k))).cloned().collect()
}

/// Orders rows (whose key values as read are `raw_keys`) like `keys`. Rows
/// whose key matches none (an unusual type mismatch) keep their place after
/// the matched ones, so no row is ever dropped.
fn order_by_keys<R>(keys: &[Key], rows: Vec<R>, raw_keys: &[Key]) -> Vec<R> {
    let mut position = HashMap::with_capacity(keys.len());
    for (i, k) in keys.iter().enumerate() {
        position.entry(key_text(k)).or_insert(i);
    }
    let place = |raw: Option<&Key>| raw.and_then(|k| position.get(&key_text(k)).copied()).unwrap_or(keys.len());
    let mut placed: Vec<(usize, R)> = rows.into_iter().enumerate().map(|(i, r)| (place(raw_keys.get(i)), r)).collect();
    placed.sort_by_key(|(at, _)| *at); // stable
    placed.into_iter().map(|(_, r)| r).collect()
}

/// The key columns an update's _set assigns.
fn moved_cols(key_cols: &[Arc<str>], set: &Map) -> Vec<Arc<str>> {
    key_cols.iter().filter(|c| set.contains_key(*c)).cloned().collect()
}

/// Applies an update's _set to the locked keys: a key column the update
/// assigns now holds the assigned value in every updated row.
fn moved_keys(key_cols: &[Arc<str>], keys: &[Key], set: &Map) -> Vec<Key> {
    let assign = |key: &Key| key_cols.iter().zip(key).map(|(c, v)| set.get(c).unwrap_or(v).clone()).collect();
    keys.iter().map(assign).collect()
}

#[cfg(test)]
mod tests {
    use gqlgate_rbac::Preset;

    use super::*;
    use crate::testutil::{col, pk};

    fn table(columns: Vec<Column>) -> Table {
        Table::new("t", false, columns)
    }

    fn cols(names: &[&str]) -> Vec<Arc<str>> {
        names.iter().map(|n| Arc::from(*n)).collect()
    }

    fn row(vals: &[(&str, Value)]) -> Map {
        vals.iter().map(|(k, v)| (Arc::from(*k), v.clone())).collect()
    }

    #[test]
    fn key_chunks_bound_the_parameters() {
        let keys: Vec<Key> = (0..2500).map(|i| vec![Value::Int(i)]).collect();
        assert_eq!(chunk_keys(&keys, 1).map(<[_]>::len).collect::<Vec<_>>(), [1000, 1000, 500]);
        assert_eq!(chunk_keys(&keys[..600], 3).map(<[_]>::len).collect::<Vec<_>>(), [333, 267]);
        assert_eq!(chunk_keys(&[], 1).len(), 0);
        assert_eq!(chunk_keys(&keys, 5000).next().map(<[_]>::len), Some(1));
    }

    #[test]
    fn inserted_keys() {
        let auto = || Column { auto_increment: true, ..pk("id", "bigint") };
        let random = Column { auto_random: true, ..pk("id", "bigint unsigned") };
        let uuid = || Column { has_default: true, ..pk("id", "varchar(36)") };
        let title = || col("title", "varchar(10)");
        let title_val = || ("title", Value::from("x"));

        let key = |t: Vec<Column>, vals: &[(&str, Value)], id| inserted_key(&table(t), &row(vals), id);
        assert_eq!(key(vec![auto(), title()], &[title_val()], 41), Some(vec![41.into()]));
        assert_eq!(key(vec![auto(), title()], &[("id", 7.into()), title_val()], 7), Some(vec![7.into()]));
        for zero in [Value::Int(0), 0.0.into(), "0".into(), Value::Null] {
            assert_eq!(key(vec![auto(), title()], &[("id", zero), title_val()], 9), Some(vec![9.into()]));
        }
        assert_eq!(
            key(vec![random, title()], &[title_val()], 18_446_744_073_709_551_611),
            Some(vec![Value::UInt(18_446_744_073_709_551_611)])
        );
        // Filled by a column default: unknown.
        assert_eq!(key(vec![uuid(), title()], &[title_val()], 0), None);
        assert_eq!(key(vec![uuid(), title()], &[("id", "k-1".into())], 0), Some(vec!["k-1".into()]));
        let pair = || vec![pk("a", "int"), pk("b", "int"), title()];
        assert_eq!(key(pair(), &[("a", 1.into()), ("b", 2.into())], 0), Some(vec![1.into(), 2.into()]));
        assert_eq!(key(pair(), &[("a", 1.into())], 0), None);
        // A zero in a key column that generates nothing is a value.
        assert_eq!(key(vec![pk("a", "int")], &[("a", 0.into())], 5), Some(vec![0.into()]));
    }

    #[test]
    fn assigned_key_columns_move_the_keys() {
        let key_cols = cols(&["id", "code"]);
        let keys = vec![vec![1.into(), "a".into()], vec![2.into(), "b".into()]];
        assert_eq!(moved_keys(&key_cols, &keys, &row(&[("title", "x".into())])), keys);
        assert_eq!(
            moved_keys(&key_cols, &keys, &row(&[("code", "z".into())])),
            [vec![Value::from(1), "z".into()], vec![2.into(), "z".into()]]
        );
        assert_eq!(moved_cols(&cols(&["a", "b"]), &row(&[("b", 1.into()), ("c", 2.into())])), cols(&["b"]));
        assert!(moved_cols(&cols(&["a"]), &row(&[("c", 2.into())])).is_empty());
    }

    // Rows read back for returning carry the values the database stores; they
    // must line up with the keys the write recorded (bound input values).
    #[test]
    fn rows_come_back_in_key_order() {
        let keys = vec![vec![3.0.into()], vec![1.into()], vec!["2".into()]];
        let raw = vec![vec![1.into()], vec![Value::Bytes(b"2".as_slice().into())], vec![3.into()], vec![99.into()]];
        // Unmatched rows last, never dropped.
        assert_eq!(order_by_keys(&keys, vec![1, 2, 3, 99], &raw), [3, 1, 2, 99]);
        // The parts of a tuple stay apart.
        assert_ne!(key_text(&["a".into(), "b".into()]), key_text(&["ab".into()]));
        assert_ne!(key_text(&["a\0b".into(), "c".into()]), key_text(&["a".into(), "b\0c".into()]));
        assert_ne!(key_text(&[Value::Null]), key_text(&["".into()]));
        let distinct = distinct_keys(&[
            vec![1.into()],
            vec!["1".into()],
            vec![Value::Bytes(b"2".as_slice().into())],
            vec![2.into()],
            vec![3.into()],
        ]);
        assert_eq!(distinct, [vec![Value::from(1)], vec![Value::Bytes(b"2".as_slice().into())], vec![3.into()]]);
    }

    #[test]
    fn stored_form_casts() {
        for (column_type, want) in [
            ("decimal(10,2)", Some("DECIMAL(10,2)")),
            ("decimal(10,2) unsigned zerofill", Some("DECIMAL(10,2)")),
            ("datetime", Some("DATETIME")),
            ("datetime(3)", Some("DATETIME(3)")),
            ("timestamp(6)", Some("DATETIME(6)")),
            ("time(1)", Some("TIME(1)")),
            ("date", Some("DATE")),
            ("binary(4)", Some("BINARY(4)")),
            ("bigint(20) unsigned", None),
            ("varbinary(36)", None),
            ("float", None),
        ] {
            let got = cast_type(&col("c", column_type));
            assert_eq!(got.as_ref().map(|c| c.to.as_str()), want, "{column_type}");
            assert!(got.is_none_or(|c| !c.unless_text));
        }
        assert_eq!(cast_type(&col("c", "varchar(36)")), Some(Cast { to: "CHAR".into(), unless_text: true }));
    }

    #[test]
    fn exact_keys() {
        let t = table(vec![pk("id", "bigint"), pk("code", "varchar(9)"), pk("amount", "decimal(9,2)")]);
        assert!(exact_key(&t, &cols(&["id", "code"])));
        assert!(!exact_key(&t, &cols(&["id", "amount"])));
        assert!(!exact_key(&t, &cols(&["missing"])));
    }

    // The values a write surfaces (to hooks too) are keyed by SQL column name
    // and include the presets, which win over the client.
    #[test]
    fn written_values_contract() {
        let t = Arc::new(table(vec![pk("id", "bigint"), col("author_id", "bigint"), col("title", "varchar(200)")]));
        let column = |n: &str| t.column(n).expect("a column").clone();
        let ti = TableInfo::new(Arc::new(crate::model::TableModel::new(t.clone())), Default::default());
        let preset = Preset { column: column("author_id"), claim_path: "sub".into(), literal: "".into() };
        let oa = OpAccess {
            columns: vec![column("title")],
            column_set: [Arc::from("title")].into(),
            presets: vec![preset],
            ..Default::default()
        };
        let id = Identity::new("r", row(&[("sub", 7.0.into())]));
        let got = written_values(&ti, &oa, &row(&[("title", "hello".into())]), &id).expect("resolves");
        assert_eq!(got, row(&[("author_id", 7.0.into()), ("title", "hello".into())]));
        assert_eq!(in_column_order(&t, &got).0, ["author_id", "title"]);

        // Neither a preset column nor an unwritable or unknown one can be set.
        for field in ["author_id", "id", "nope"] {
            let err = written_values(&ti, &oa, &row(&[(field, 1.into())]), &id).expect_err("rejected");
            assert_eq!(err.message, format!("column for field {field:?} is not writable"));
        }
    }

    #[test]
    fn counts_are_read_strictly() {
        assert_eq!(count_value(&3.into()), Some(3));
        assert_eq!(count_value(&"12".into()), Some(12));
        for v in [Value::Null, (-1).into(), "1.5".into(), 1.0.into(), "".into()] {
            assert_eq!(count_value(&v), None, "{v:?}");
        }
    }

    #[test]
    fn commit_outcomes() {
        let server = |code| DbError::Server { code, state: String::new(), message: String::new() };
        // The server answered: rolled back.
        assert!(!outcome_unknown(&server(1213)));
        assert!(!outcome_unknown(&server(8028)));
        // TiDB does not know, or nobody answered.
        assert!(outcome_unknown(&server(8501)));
        assert!(outcome_unknown(&DbError::Unavailable("invalid connection".into())));
        assert!(outcome_unknown(&DbError::Other("x".into())));
    }
}
