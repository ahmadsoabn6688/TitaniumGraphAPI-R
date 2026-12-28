use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// The introspected shape of one database schema.
#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub schema_name: Arc<str>,
    pub tables: BTreeMap<Arc<str>, Arc<Table>>,
    /// The table names in the order the database lists them.
    pub table_order: Vec<Arc<str>>,
}

/// One base table or view.
#[derive(Clone, Debug, Default)]
pub struct Table {
    pub name: Arc<str>,
    /// A view: read-only, without keys or foreign keys of its own (a logical
    /// key and relationships can be declared in the config).
    pub is_view: bool,
    /// The table COMMENT ("" for none, and always for views).
    pub comment: String,
    pub columns: Vec<Arc<Column>>,
    /// The same columns by name.
    pub column_map: HashMap<Arc<str>, Arc<Column>>,
    /// Column names in table (not key) order; empty without a primary key.
    pub primary_key: Vec<Arc<str>>,
    /// Foreign keys declared on this table (outgoing).
    pub foreign_keys: Vec<Arc<ForeignKey>>,
    /// Foreign keys of exposed tables (this one included) that reference
    /// this one.
    pub incoming_fks: Vec<Arc<ForeignKey>>,
    /// The table's UNIQUE indexes usable as row lookups: every column NOT
    /// NULL and indexed in full (no prefix or expression parts), and not the
    /// primary key's column set again. Ordered by index name.
    pub unique_keys: Vec<Arc<UniqueKey>>,
    /// The table's visible indexes other than the primary key, each with the
    /// plain columns it starts with. Batched lookups by a foreign key name
    /// one of them, see [`Table::index_led_by`]. Ordered by index name.
    pub indexes: Vec<Arc<Index>>,
}

/// One secondary index: its leading columns that hold whole column values,
/// up to its first prefix or expression part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Index {
    pub name: Arc<str>,
    /// In index order; never empty.
    pub columns: Vec<Arc<str>>,
}

/// One UNIQUE index whose columns identify at most one row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UniqueKey {
    pub name: Arc<str>,
    /// In index order.
    pub columns: Vec<Arc<str>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Column {
    pub name: Arc<str>,
    /// 0-based position in the table.
    pub ordinal: usize,
    /// Lower case, e.g. "int", "varchar", "datetime".
    pub data_type: String,
    /// Lower case, e.g. "tinyint(1)", "int(11) unsigned".
    pub column_type: String,
    pub nullable: bool,
    pub is_primary: bool,
    pub auto_increment: bool,
    /// A TiDB AUTO_RANDOM primary key column: the database generates its
    /// value (reported through LAST_INSERT_ID like AUTO_INCREMENT), so it is
    /// optional on insert.
    pub auto_random: bool,
    pub has_default: bool,
    /// A STORED/VIRTUAL generated column. The database computes its value and
    /// rejects any client-supplied one, so it is never writable and never
    /// required on insert.
    pub generated: bool,
    /// Charset and collation of character columns ("" for other types), e.g.
    /// "utf8mb4" / "utf8mb4_bin". The string filter operators use them to
    /// pick a case-(in)sensitive comparison that can still use an index.
    pub charset: String,
    pub collation: String,
    /// The column COMMENT ("" for none).
    pub comment: String,
}

/// A (possibly composite) foreign key relationship.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForeignKey {
    pub constraint_name: Arc<str>,
    pub table: Arc<str>,
    pub columns: Vec<Arc<str>>,
    pub ref_table: Arc<str>,
    pub ref_columns: Vec<Arc<str>>,
}

impl Catalog {
    /// Assembles a catalog, listing the tables in the given order. Each
    /// table's `incoming_fks` are derived from the `foreign_keys` of all.
    pub fn new(schema_name: impl Into<Arc<str>>, tables: Vec<Table>) -> Self {
        let table_order = tables.iter().map(|t| t.name.clone()).collect();
        let mut tables: BTreeMap<_, _> = tables.into_iter().map(|t| (t.name.clone(), t)).collect();
        let fks: Vec<Arc<ForeignKey>> = tables.values().flat_map(|t| t.foreign_keys.iter().cloned()).collect();
        for t in tables.values_mut() {
            t.incoming_fks = fks.iter().filter(|fk| fk.ref_table == t.name).cloned().collect();
        }
        let tables = tables.into_iter().map(|(name, t)| (name, Arc::new(t))).collect();
        Self { schema_name: schema_name.into(), tables, table_order }
    }

    pub fn table(&self, name: &str) -> Option<&Arc<Table>> {
        self.tables.get(name)
    }
}

impl Table {
    /// A table or view with these columns in order; their `ordinal`s are set
    /// here. The primary key follows from `is_primary` (never for a view).
    pub fn new(name: impl Into<Arc<str>>, is_view: bool, columns: Vec<Column>) -> Self {
        let columns: Vec<Arc<Column>> =
            columns.into_iter().enumerate().map(|(ordinal, c)| Arc::new(Column { ordinal, ..c })).collect();
        Self {
            name: name.into(),
            is_view,
            column_map: columns.iter().map(|c| (c.name.clone(), c.clone())).collect(),
            primary_key: columns.iter().filter(|c| c.is_primary && !is_view).map(|c| c.name.clone()).collect(),
            columns,
            ..Self::default()
        }
    }

    pub fn column(&self, name: &str) -> Option<&Arc<Column>> {
        self.column_map.get(name)
    }

    pub fn has_column(&self, name: &str) -> bool {
        self.column_map.contains_key(name)
    }

    /// The secondary index to read rows by these columns (in any order)
    /// with: one that starts with exactly them, the shortest first. None when
    /// the primary key starts with them, or no index does.
    ///
    /// TiDB's cost model reads a narrow projection of a fraction of a table
    /// cheaper by a full scan than by an index, and is wrong by an order of
    /// magnitude for batched foreign-key lookups; naming the index avoids it.
    pub fn index_led_by<S: AsRef<str>>(&self, cols: &[S]) -> Option<&Arc<Index>> {
        let leads = |key: &[Arc<str>]| {
            key.len() >= cols.len() && cols.iter().all(|c| key[..cols.len()].iter().any(|k| **k == *c.as_ref()))
        };
        if cols.is_empty() || leads(&self.primary_key) {
            return None;
        }
        self.indexes.iter().filter(|i| leads(&i.columns)).min_by_key(|i| i.columns.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_and_catalogs_are_assembled_consistently() {
        let col = |name: &str, is_primary| Column { name: name.into(), is_primary, ..Default::default() };
        let mut child = Table::new("child", false, vec![col("b", true), col("p", false), col("a", true)]);
        assert_eq!(child.primary_key, ["b".into(), "a".into()]);
        assert_eq!(child.columns.iter().map(|c| c.ordinal).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(child.column("p").map(|c| c.ordinal), Some(1));
        assert!(child.has_column("a") && !child.has_column("A"));
        let fk = |name: &str, to: &str| {
            Arc::new(ForeignKey {
                constraint_name: name.into(),
                table: "child".into(),
                columns: vec!["p".into()],
                ref_table: to.into(),
                ref_columns: vec!["id".into()],
            })
        };
        child.foreign_keys = vec![fk("f1", "parent"), fk("f2", "child")];
        let cat = Catalog::new("s", vec![Table::new("parent", false, vec![col("id", true)]), child]);
        assert_eq!(cat.table_order, ["parent".into(), "child".into()]);
        assert_eq!(cat.table("parent").unwrap().incoming_fks, [fk("f1", "parent")]);
        assert_eq!(cat.table("child").unwrap().incoming_fks, [fk("f2", "child")]);

        let view = Table::new("v", true, vec![col("id", true)]);
        assert!(view.primary_key.is_empty(), "a view has no key of its own");
    }
}
