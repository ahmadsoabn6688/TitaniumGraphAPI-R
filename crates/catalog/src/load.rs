use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use gqlgate_config::quote;
use gqlgate_db::Db;
use gqlgate_graphql::Value;

use crate::Error;
use crate::model::{Catalog, Column, ForeignKey, Index, Table, UniqueKey};

/// MySQL's "unknown column".
const ER_BAD_FIELD: u16 = 1054;

/// Selects what [`load_with`] introspects.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Table names; empty = every base table of the schema.
    pub include: Vec<String>,
    /// Wins over `include`.
    pub exclude: Vec<String>,
    /// The views that may be loaded (subject to `include`/`exclude` like
    /// tables). A view not listed here is never loaded, so exposing views is
    /// opt-in by name.
    pub views: Vec<String>,
}

/// The columns of one table, name to lower-case data type ("bigint",
/// "varchar"); empty if the table does not exist. Unlike [`load_with`] it
/// works for tables outside the exposed catalog, e.g. an identity table that
/// is deliberately not published.
pub async fn table_columns(db: &Db, schema: &str, table: &str) -> Result<BTreeMap<String, String>, Error> {
    let rows = db
        .query(
            "SELECT column_name, LOWER(data_type) FROM information_schema.columns
             WHERE table_schema = ? AND table_name = ?",
            &[schema.into(), table.into()],
        )
        .await
        .map_err(Error::query(format!("introspect columns of {schema}.{table}")))?;
    rows.rows.iter().map(|r| Ok((text(r, 0)?, text(r, 1)?))).collect()
}

/// Introspects the given schema: its base tables and the views named in
/// `opt.views`, filtered by `opt.include`/`opt.exclude`.
pub async fn load_with(db: &Db, schema: &str, opt: &Options) -> Result<Catalog, Error> {
    let listed = list_tables(db, schema, opt).await?;
    let sharding = load_sharding(db, schema).await?;
    let table_order: Vec<Arc<str>> = listed.iter().map(|t| t.name.clone()).collect();
    let mut tables = BTreeMap::new();
    for Listed { name, is_view, comment } in listed {
        let mut columns = load_columns(db, schema, &name).await?;
        check_has_columns(&name, is_view, &columns)?;
        if !is_view && let Some(info) = sharding.get(&name) {
            mark_auto_random(&mut columns, info);
        }
        tables.insert(name.clone(), Table { comment, ..Table::new(name, is_view, columns) });
    }
    load_foreign_keys(db, schema, &mut tables).await?;
    load_indexes(db, schema, &mut tables).await?;
    Ok(Catalog { table_order, ..Catalog::new(schema, tables.into_values().collect()) })
}

struct Listed {
    name: Arc<str>,
    is_view: bool,
    comment: String,
}

async fn list_tables(db: &Db, schema: &str, opt: &Options) -> Result<Vec<Listed>, Error> {
    let set = |names: &'_ [String]| names.iter().cloned().collect::<HashSet<String>>();
    let (include, exclude, views) = (set(&opt.include), set(&opt.exclude), set(&opt.views));
    let rows = db
        .query(
            "SELECT table_name, table_type, IFNULL(table_comment, '') FROM information_schema.tables
             WHERE table_schema = ? AND table_type IN ('BASE TABLE', 'VIEW')
             ORDER BY table_name",
            &[schema.into()],
        )
        .await
        .map_err(Error::query(format!("list tables of schema {}", quote(schema))))?;
    let mut listed = Vec::new();
    for r in &rows.rows {
        let name = text(r, 0)?;
        let is_view = text(r, 1)?.eq_ignore_ascii_case("VIEW");
        if exclude.contains(&name)
            || (is_view && !views.contains(&name))
            || (!include.is_empty() && !include.contains(&name))
        {
            continue;
        }
        // The database reports the literal "VIEW" as a view's comment.
        let comment = if is_view { String::new() } else { text(r, 2)? };
        listed.push(Listed { name: name.into(), is_view, comment });
    }
    if listed.iter().all(|t| t.is_view) {
        return Err(Error::Invalid(format!(
            "schema {} contains no exposable base tables (check database.schema and schema_gen.tables filters)",
            quote(schema)
        )));
    }
    Ok(listed)
}

/// Rejects a table or view that `information_schema` lists without any
/// column. TiDB does that for a view that has become invalid (its base table
/// was dropped or renamed); building a GraphQL type for it would fail later
/// with an error naming neither the view nor the cause.
fn check_has_columns(name: &str, is_view: bool, columns: &[Column]) -> Result<(), Error> {
    if !columns.is_empty() {
        return Ok(());
    }
    let name = quote(name);
    Err(Error::Invalid(if is_view {
        format!(
            "view {name} has no columns (is it invalid? a table it reads may have been dropped or renamed; fix or recreate the view, or stop naming it in the config)"
        )
    } else {
        format!("table {name} has no columns")
    }))
}

async fn load_columns(db: &Db, schema: &str, table: &str) -> Result<Vec<Column>, Error> {
    let rows = db
        .query(
            "SELECT column_name, data_type, column_type, is_nullable, column_key, extra,
                    column_default IS NOT NULL,
                    IFNULL(character_set_name, ''), IFNULL(collation_name, ''),
                    IFNULL(column_comment, '')
             FROM information_schema.columns
             WHERE table_schema = ? AND table_name = ?
             ORDER BY ordinal_position",
            &[schema.into(), table.into()],
        )
        .await
        .map_err(Error::query(format!("introspect columns of {table}")))?;
    let lower = |r: &[Value], i| text(r, i).map(|s| s.to_lowercase());
    let column = |(ordinal, r): (usize, &Vec<Value>)| {
        let extra = lower(r, 5)?;
        let auto_increment = extra.contains("auto_increment");
        // "STORED GENERATED" / "VIRTUAL GENERATED" mark computed columns;
        // "DEFAULT_GENERATED" is a default expression.
        let generated = extra.contains("stored generated") || extra.contains("virtual generated");
        Ok(Column {
            name: text(r, 0)?.into(),
            ordinal,
            data_type: lower(r, 1)?,
            column_type: lower(r, 2)?,
            nullable: text(r, 3)?.eq_ignore_ascii_case("YES"),
            is_primary: text(r, 4)?.eq_ignore_ascii_case("PRI"),
            auto_increment,
            auto_random: false,
            has_default: matches!(r.get(6), Some(Value::Int(n)) if *n != 0)
                || auto_increment
                || generated
                || extra.contains("default_generated"),
            generated,
            charset: lower(r, 7)?,
            collation: lower(r, 8)?,
            comment: text(r, 9)?,
        })
    };
    rows.rows.iter().enumerate().map(column).collect()
}

/// The row id sharding of every table. TiDB reports AUTO_RANDOM keys only
/// here ("PK_AUTO_RANDOM_BITS=<n>"), not in `columns.extra`. On plain MySQL
/// the column does not exist, which simply means no AUTO_RANDOM keys.
async fn load_sharding(db: &Db, schema: &str) -> Result<HashMap<Arc<str>, String>, Error> {
    let result = db
        .query(
            "SELECT table_name, IFNULL(tidb_row_id_sharding_info, '')
             FROM information_schema.tables WHERE table_schema = ?",
            &[schema.into()],
        )
        .await;
    let rows = match result {
        Ok(rows) => rows,
        Err(e) if e.code() == Some(ER_BAD_FIELD) => return Ok(HashMap::new()),
        Err(e) => return Err(Error::query("introspect auto_random keys")(e)),
    };
    rows.rows.iter().map(|r| Ok((text(r, 0)?.into(), text(r, 1)?))).collect()
}

/// Applies a base table's sharding info: an AUTO_RANDOM table has a
/// single-column primary key whose value the database generates.
fn mark_auto_random(columns: &mut [Column], sharding_info: &str) {
    if !sharding_info.starts_with("PK_AUTO_RANDOM_BITS=") {
        return;
    }
    let mut key = columns.iter_mut().filter(|c| c.is_primary);
    if let (Some(c), None) = (key.next(), key.next()) {
        c.auto_random = true;
        c.has_default = true;
    }
}

async fn load_foreign_keys(db: &Db, schema: &str, tables: &mut BTreeMap<Arc<str>, Table>) -> Result<(), Error> {
    // referenced_table_schema is pinned to the same schema: only one schema
    // is exposed and joins are always qualified with it, so a cross-schema
    // key to a same-named table elsewhere must not be treated as a local
    // relationship (it would silently join against the wrong table).
    let rows = db
        .query(
            "SELECT constraint_name, table_name, column_name, referenced_table_name, referenced_column_name
             FROM information_schema.key_column_usage
             WHERE table_schema = ? AND referenced_table_schema = ? AND referenced_table_name IS NOT NULL
             ORDER BY table_name, constraint_name, ordinal_position",
            &[schema.into(), schema.into()],
        )
        .await
        .map_err(Error::query("introspect foreign keys"))?;
    let mut fks: BTreeMap<(Arc<str>, Arc<str>), ForeignKey> = BTreeMap::new();
    for r in &rows.rows {
        let name = |i| text(r, i).map(Arc::<str>::from);
        let (constraint, table, ref_table) = (name(0)?, name(1)?, name(3)?);
        // Only foreign keys with both ends exposed.
        if !tables.contains_key(&table) || !tables.contains_key(&ref_table) {
            continue;
        }
        let fk = fks.entry((table.clone(), constraint.clone())).or_insert_with(|| ForeignKey {
            constraint_name: constraint,
            table,
            ref_table,
            ..Default::default()
        });
        fk.columns.push(name(2)?);
        fk.ref_columns.push(name(4)?);
    }
    for ((table, _), fk) in fks {
        if let Some(t) = tables.get_mut(&table) {
            t.foreign_keys.push(Arc::new(fk));
        }
    }
    Ok(())
}

/// One part of a secondary index, from `information_schema.statistics`.
struct StatRow {
    table: Arc<str>,
    index: Arc<str>,
    /// None for an expression part.
    column: Option<String>,
    /// Only the first characters of the column are indexed.
    prefix: bool,
    unique: bool,
    /// An invisible index is ignored by the optimizer and cannot be named.
    visible: bool,
}

async fn load_indexes(db: &Db, schema: &str, tables: &mut BTreeMap<Arc<str>, Table>) -> Result<(), Error> {
    let rows = db
        .query(
            "SELECT table_name, index_name, column_name, sub_part, IF(non_unique = 0, 'YES', 'NO'), is_visible
             FROM information_schema.statistics
             WHERE table_schema = ? AND index_name <> 'PRIMARY'
             ORDER BY table_name, index_name, seq_in_index",
            &[schema.into()],
        )
        .await
        .map_err(Error::query("introspect indexes"))?;
    let stat = |r: &Vec<Value>| {
        Ok(StatRow {
            table: text(r, 0)?.into(),
            index: text(r, 1)?.into(),
            column: if r.get(2).is_none_or(Value::is_null) { None } else { Some(text(r, 2)?) },
            prefix: r.get(3).is_some_and(|v| !v.is_null()),
            unique: text(r, 4)? == "YES",
            visible: !text(r, 5)?.eq_ignore_ascii_case("NO"),
        })
    };
    let stats = rows.rows.iter().map(stat).collect::<Result<Vec<_>, Error>>()?;
    apply_indexes(tables, &stats);
    apply_unique_keys(tables, stats.into_iter().filter(|r| r.unique).collect());
    Ok(())
}

/// Sets `indexes`: every visible index with the plain columns it starts with
/// (up to its first prefix or expression part, or a column the table does not
/// expose). An index without such a column is left out.
fn apply_indexes(tables: &mut BTreeMap<Arc<str>, Table>, stats: &[StatRow]) {
    /// The leading columns so far, and whether a part ended them.
    type Leading = (Vec<Arc<str>>, bool);
    let mut found: BTreeMap<(&Arc<str>, &Arc<str>), Leading> = BTreeMap::new();
    for r in stats.iter().filter(|r| r.visible) {
        let Some(t) = tables.get(&r.table) else { continue };
        let (columns, ended) = found.entry((&r.table, &r.index)).or_default();
        if *ended {
            continue;
        }
        match r.column.as_deref().filter(|_| !r.prefix).and_then(|c| t.column(c)) {
            Some(c) => columns.push(c.name.clone()),
            None => *ended = true,
        }
    }
    for ((table, name), (columns, _)) in found {
        if let (Some(t), false) = (tables.get_mut(table), columns.is_empty()) {
            t.indexes.push(Arc::new(Index { name: name.clone(), columns }));
        }
    }
}

/// Sets `unique_keys` from the parts of all unique indexes (each index's in
/// order). An index is kept only when it identifies one row by plain equality
/// on its columns: no expression or prefix parts (those don't compare whole
/// column values), no nullable column (a UNIQUE index admits any number of
/// NULLs), not the primary key's column set again, and not a column set an
/// earlier index already covers.
fn apply_unique_keys(tables: &mut BTreeMap<Arc<str>, Table>, stats: Vec<StatRow>) {
    /// The columns so far; None = unusable.
    type Parts = Option<Vec<Arc<str>>>;
    let mut keys: BTreeMap<(Arc<str>, Arc<str>), Parts> = BTreeMap::new();
    for r in stats {
        let Some(t) = tables.get(&r.table) else { continue };
        let column = r.column.filter(|_| !r.prefix).and_then(|c| t.column(&c)).filter(|c| !c.nullable);
        let key = keys.entry((r.table, r.index)).or_insert_with(|| Some(Vec::new()));
        match (column, key.as_mut()) {
            (Some(c), Some(columns)) => columns.push(c.name.clone()),
            _ => *key = None,
        }
    }
    fn set(columns: &[Arc<str>]) -> BTreeSet<&Arc<str>> {
        columns.iter().collect()
    }
    for ((table, name), columns) in keys {
        let (Some(t), Some(columns)) = (tables.get_mut(&table), columns) else { continue };
        let covered = set(&columns);
        if set(&t.primary_key) != covered && t.unique_keys.iter().all(|k| set(&k.columns) != covered) {
            t.unique_keys.push(Arc::new(UniqueKey { name, columns }));
        }
    }
}

/// The text in column `i` of a metadata row.
pub(crate) fn text(row: &[Value], i: usize) -> Result<String, Error> {
    match row.get(i) {
        Some(Value::Str(s)) => Ok(s.as_ref().to_owned()),
        // Some servers type parts of information_schema as binary.
        Some(Value::Bytes(b)) => Ok(String::from_utf8_lossy(b).into_owned()),
        other => Err(Error::Invalid(format!("unexpected value {other:?} in metadata column {}", i + 1))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_tables() -> BTreeMap<Arc<str>, Table> {
        let col =
            |name: &str, nullable, is_primary| Column { name: name.into(), nullable, is_primary, ..Default::default() };
        let users = Table::new(
            "users",
            false,
            vec![
                col("id", false, true),
                col("email", false, false),
                col("tenant", false, false),
                col("slug", false, false),
                col("nick", true, false),
                col("code", false, false),
            ],
        );
        let tags = Table::new("tags", false, vec![col("id", false, false)]);
        [users, tags].into_iter().map(|t| (t.name.clone(), t)).collect()
    }

    #[test]
    fn test_apply_unique_keys() {
        let stat = |table: &str, index: &str, column: &str, prefix| StatRow {
            table: table.into(),
            index: index.into(),
            column: (!column.is_empty()).then(|| column.to_owned()),
            prefix,
            unique: true,
            visible: true,
        };
        let mut tables = unique_tables();
        apply_unique_keys(
            &mut tables,
            vec![
                stat("users", "uq_email", "email", false),
                stat("users", "uq_tenant_slug", "tenant", false),
                stat("users", "uq_tenant_slug", "slug", false),
                stat("users", "uq_nick", "nick", false), // nullable: many NULLs allowed
                stat("users", "uq_code_prefix", "code", true), // prefix: not whole-value unique
                stat("users", "uq_expr", "", false),     // expression index
                stat("users", "uq_expr_mix", "", false), // one bad part spoils the index
                stat("users", "uq_expr_mix", "code", false),
                stat("users", "uq_gone", "gone", false),        // no such column
                stat("users", "uq_id_again", "id", false),      // the primary key's column set
                stat("users", "uq_email_dup", "email", false),  // same columns as uq_email
                stat("users", "uq_slug_tenant", "slug", false), // same set, other order
                stat("users", "uq_slug_tenant", "tenant", false),
                stat("missing", "uq", "x", false), // table not exposed
            ],
        );
        let got: Vec<(&str, Vec<&str>)> =
            tables["users"].unique_keys.iter().map(|k| (&*k.name, k.columns.iter().map(|c| &**c).collect())).collect();
        assert_eq!(got, [("uq_email", vec!["email"]), ("uq_slug_tenant", vec!["slug", "tenant"])]);
        assert!(tables["tags"].unique_keys.is_empty());
    }

    #[test]
    fn test_apply_indexes_and_index_choice() {
        let stat = |index: &str, column: &str, prefix, visible| StatRow {
            table: "users".into(),
            index: index.into(),
            column: (!column.is_empty()).then(|| column.to_owned()),
            prefix,
            unique: false,
            visible,
        };
        let mut tables = unique_tables();
        apply_indexes(
            &mut tables,
            &[
                stat("ix_code", "code", true, true),       // prefix first: unusable
                stat("ix_hidden", "tenant", false, false), // invisible
                stat("ix_slug_expr", "slug", false, true), // ends at the expression
                stat("ix_slug_expr", "", false, true),
                stat("ix_slug_expr", "nick", false, true),
                stat("ix_tenant", "tenant", false, true),
                stat("ix_tenant_slug", "tenant", false, true),
                stat("ix_tenant_slug", "slug", false, true),
            ],
        );
        let t = &tables["users"];
        let got: Vec<(&str, Vec<&str>)> =
            t.indexes.iter().map(|i| (&*i.name, i.columns.iter().map(|c| &**c).collect())).collect();
        assert_eq!(
            got,
            [("ix_slug_expr", vec!["slug"]), ("ix_tenant", vec!["tenant"]), ("ix_tenant_slug", vec!["tenant", "slug"])]
        );
        let chosen = |cols: &[&str]| t.index_led_by(cols).map(|i| &*i.name);
        assert_eq!(chosen(&["tenant"]), Some("ix_tenant"), "the shortest");
        assert_eq!(chosen(&["slug", "tenant"]), Some("ix_tenant_slug"), "in any order");
        assert_eq!(chosen(&["slug"]), Some("ix_slug_expr"));
        assert_eq!(chosen(&["id"]), None, "the primary key leads");
        assert_eq!(chosen(&["code"]), None);
        assert_eq!(chosen(&["nick"]), None, "not a leading column");
    }

    #[test]
    fn test_mark_auto_random() {
        let key = |name: &str| Column { name: name.into(), is_primary: true, ..Default::default() };
        let other = Column { name: "x".into(), ..Default::default() };
        for (columns, info, want) in [
            (vec![other.clone(), key("id")], "PK_AUTO_RANDOM_BITS=5", true),
            (vec![key("id"), other.clone()], "PK_AUTO_RANDOM_BITS=5, RANGE BITS=54", true),
            (vec![key("id")], "NOT_SHARDED(PK_IS_HANDLE)", false),
            (vec![key("id")], "", false),
            (vec![other], "PK_AUTO_RANDOM_BITS=5", false),
            (vec![key("a"), key("b")], "PK_AUTO_RANDOM_BITS=5", false),
        ] {
            let mut got = columns.clone();
            mark_auto_random(&mut got, info);
            for (c, before) in got.iter().zip(&columns) {
                let marked = want && c.is_primary;
                assert_eq!((c.auto_random, c.has_default), (marked, marked), "{info}");
                assert_eq!(c.is_primary, before.is_primary);
            }
        }
    }

    #[test]
    fn test_check_has_columns() {
        assert_eq!(check_has_columns("t", false, &[Column::default()]), Ok(()));
        let err = |view| check_has_columns("vx", view, &[]).unwrap_err().to_string();
        assert_eq!(
            err(true),
            "view \"vx\" has no columns (is it invalid? a table it reads may have been dropped or renamed; fix or recreate the view, or stop naming it in the config)"
        );
        assert_eq!(err(false), "table \"vx\" has no columns");
    }

    #[test]
    fn metadata_text() {
        let row = [Value::str("a"), Value::Bytes(b"b"[..].into()), Value::Null];
        assert_eq!(text(&row, 0).as_deref(), Ok("a"));
        assert_eq!(text(&row, 1).as_deref(), Ok("b"));
        assert!(text(&row, 2).is_err() && text(&row, 3).is_err());
    }
}
