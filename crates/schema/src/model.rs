//! The role-independent GraphQL shape of the catalog: the names of every
//! table's types, fields and root fields (defaults, or the overrides of the
//! config's `tables:` section), descriptions and deprecations, the key reads
//! page and look rows up by (the primary key, or a declared logical key), and
//! the relationships declared in the config.
//!
//! It is built once per build, so again on every hot reload against the
//! freshly introspected catalog, and validated there: a `tables:` entry
//! naming a missing table, column or constraint fails the build.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use gqlgate_catalog::{Catalog, Column, ForeignKey, Table};
use gqlgate_config::{
    self as config, Config, JsonType, JsonTypeRef, REL_ARRAY, REL_OBJECT, ROOT_FIELD_KINDS, RelationshipConfig,
    TableConfig, parse_json_type_ref, quote,
};

use crate::names::graphql_name;
use crate::native::NativeModel;
use crate::scalars::scalar_for;

/// The shape of one table, view or native query result.
#[derive(Clone, Debug, Default)]
pub(crate) struct TableModel {
    pub table: Arc<Table>,
    /// The object type's name and the stem of every derived type
    /// (`<type>_bool_exp`, `<type>_connection`, ...).
    pub type_name: Arc<str>,
    /// The stem of the default root field names (`<base>_by_pk`,
    /// `insert_<base>`, ...) and of the unique-key and vector fields.
    pub field_base: Arc<str>,
    /// Config description ("" = generated).
    pub description: String,
    /// Column -> GraphQL field name.
    pub col_field: BTreeMap<Arc<str>, Arc<str>>,
    /// Column -> config description.
    pub col_doc: BTreeMap<Arc<str>, String>,
    /// Column -> deprecation reason.
    pub col_deprecated: BTreeMap<Arc<str>, String>,
    /// The declared json_types shape of a JSON column; absent = opaque JSON.
    pub col_json_type: BTreeMap<Arc<str>, JsonTypeRef>,
    /// Root field kind (`gqlgate_config::ROOT_*`) -> its shape.
    pub roots: BTreeMap<&'static str, RootSpec>,
    /// root_fields.list names the list field, so its name is claimed like
    /// any fixed name (a default list name yields on collision).
    pub list_explicit: bool,
    /// The columns identifying one row for reads: the primary key, else the
    /// declared primary_key. Empty = none (no connection or by_pk).
    pub read_key: Vec<Arc<str>>,
    /// `read_key` is declared in the config, not enforced by the database.
    pub logical_key: bool,
    /// Relationships declared by column mapping, by name.
    pub declared: Vec<DeclaredRel>,
    /// Names for foreign-key relationships.
    pub fk_names: Vec<FkRelName>,
    /// The model of a native query's result (`table` is synthetic, named
    /// after the query).
    pub native: bool,
}

/// The configured shape of one root field.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RootSpec {
    pub name: Arc<str>,
    pub description: String,
    pub deprecated: String,
}

/// A relationship declared under `tables.<t>.relationships` by column mapping
/// (no foreign key in the database).
#[derive(Clone, Debug)]
pub(crate) struct DeclaredRel {
    pub name: Arc<str>,
    /// Object (to-one) rather than array (to-many).
    pub object: bool,
    pub target: Arc<str>,
    /// On the declaring table, in its column order.
    pub local_cols: Vec<Arc<str>>,
    /// The matching target columns.
    pub target_cols: Vec<Arc<str>>,
    /// An object relationship whose target columns are only a declared
    /// (logical) key, so the database does not guarantee one row.
    pub unenforced: bool,
    pub description: String,
    pub deprecated: String,
}

/// Gives a foreign-key relationship of a table its name (and optionally a
/// description / deprecation).
#[derive(Clone, Debug)]
pub(crate) struct FkRelName {
    pub fk: Arc<ForeignKey>,
    /// The object side (the FK is on this table).
    pub outgoing: bool,
    pub name: Arc<str>,
    pub description: String,
    pub deprecated: String,
}

/// The model of every exposed table and native query.
#[derive(Default)]
pub(crate) struct CatalogModel {
    pub tables: BTreeMap<Arc<str>, Arc<TableModel>>,
    /// The tables taking part in any relationship (as source or target, by
    /// foreign key or declaration); their select filters are verified for use
    /// inside relationship filters.
    pub related: BTreeSet<Arc<str>>,
    /// schema_gen.descriptions_from_comments.
    pub comment_docs: bool,
    /// The declared JSON shapes, by type name.
    pub json_types: BTreeMap<Arc<str>, JsonType>,
    /// The native queries by name, and their (sorted) order; filled by
    /// `native::build_natives`.
    pub natives: BTreeMap<Arc<str>, Arc<NativeModel>>,
    pub native_order: Vec<Arc<str>>,
}

/// The generated name of a root field kind.
pub(crate) fn default_root_name(kind: &str, base: &str) -> String {
    match kind {
        config::ROOT_BY_PK => format!("{base}_by_pk"),
        config::ROOT_CONNECTION => format!("{base}_connection"),
        config::ROOT_AGGREGATE => format!("{base}_aggregate"),
        config::ROOT_LIST => format!("{base}_list"),
        config::ROOT_INSERT => format!("insert_{base}"),
        config::ROOT_INSERT_ONE => format!("insert_{base}_one"),
        config::ROOT_UPDATE => format!("update_{base}"),
        config::ROOT_UPDATE_BY_PK => format!("update_{base}_by_pk"),
        config::ROOT_DELETE => format!("delete_{base}"),
        config::ROOT_DELETE_BY_PK => format!("delete_{base}_by_pk"),
        _ => String::new(),
    }
}

/// The root field kinds a view never has, in schema order.
pub(crate) const MUTATION_ROOT_KINDS: [&str; 6] = [
    config::ROOT_INSERT,
    config::ROOT_INSERT_ONE,
    config::ROOT_UPDATE,
    config::ROOT_UPDATE_BY_PK,
    config::ROOT_DELETE,
    config::ROOT_DELETE_BY_PK,
];

/// Derives and validates the model of `cat` under `cfg` (None = every
/// default). The native queries are added by `native::build_natives`.
pub(crate) fn build_model(cat: &Catalog, cfg: Option<&Config>) -> Result<CatalogModel, String> {
    let mut m = CatalogModel::default();
    if let Some(cfg) = cfg {
        m.comment_docs = cfg.schema_gen.descriptions_from_comments;
        m.json_types =
            cfg.json_types.iter().map(|(n, t)| (n.as_str().into(), t.clone().unwrap_or_default())).collect();
    }
    for t in cat.table_order.iter().filter_map(|tn| cat.table(tn)) {
        m.tables.insert(t.name.clone(), Arc::new(TableModel::new(t.clone())));
        if !t.foreign_keys.is_empty() || !t.incoming_fks.is_empty() {
            m.related.insert(t.name.clone());
        }
    }
    let Some(cfg) = cfg else { return Ok(m) };
    let entries = || cfg.tables.iter().filter_map(|(tn, tc)| Some((tn, tc.as_ref()?)));

    // Pass 1: names, docs and keys (object relationships may target any
    // table's declared key, so keys come first).
    for (tn, tc) in entries() {
        let Some(tm) = m.tables.get_mut(tn.as_str()) else {
            return Err(format!(
                "tables.{tn}: {} is not among the exposed tables/views of schema {}",
                quote(tn),
                quote(&cat.schema_name)
            ));
        };
        Arc::make_mut(tm).apply_config(tc, &m.json_types).map_err(|e| format!("tables.{tn}{e}"))?;
    }
    // Pass 2: relationships.
    for (tn, tc) in entries() {
        // Applied to a copy: a self-reference looks its own table up.
        let Some(mut tm) = m.tables.get(tn.as_str()).map(|tm| (**tm).clone()).filter(|_| !tc.relationships.is_empty())
        else {
            continue;
        };
        m.apply_relationships_of(&mut tm, &tc.relationships, &format!("tables.{tn}"))?;
        m.tables.insert(tm.table.name.clone(), Arc::new(tm));
    }
    Ok(m)
}

impl TableModel {
    /// The defaults for a table: sanitized SQL names, its own primary key.
    pub fn new(table: Arc<Table>) -> Self {
        let base: Arc<str> = graphql_name(&table.name).into();
        let roots = ROOT_FIELD_KINDS
            .iter()
            .map(|&k| (k, RootSpec { name: default_root_name(k, &base).into(), ..Default::default() }))
            .collect();
        Self {
            type_name: base.clone(),
            field_base: base,
            col_field: table.columns.iter().map(|c| (c.name.clone(), graphql_name(&c.name).into())).collect(),
            roots,
            read_key: table.primary_key.clone(),
            table,
            ..Default::default()
        }
    }

    /// The name of one of the table's root fields.
    pub fn root_name(&self, kind: &str) -> Arc<str> {
        self.roots.get(kind).map(|s| s.name.clone()).unwrap_or_default()
    }

    /// The GraphQL field name of a column.
    pub fn field_of(&self, col: &str) -> Arc<str> {
        self.col_field.get(col).cloned().unwrap_or_else(|| col.into())
    }

    /// Applies one table's names, docs and logical key. Errors start with the
    /// key path below `tables.<t>` (".columns.x: ...").
    fn apply_config(&mut self, tc: &TableConfig, json_types: &BTreeMap<Arc<str>, JsonType>) -> Result<(), String> {
        let t = self.table.clone();
        let name = quote(&t.name);
        if !tc.type_name.is_empty() {
            self.type_name = tc.type_name.as_str().into();
        }
        self.description = tc.description.clone();
        let mut shapes = Vec::new();
        for (col, fc) in &tc.columns {
            let Some(c) = t.column(col) else {
                return Err(format!(".columns: {name} has no column {}", quote(col)));
            };
            let Some(fc) = fc else { continue };
            let key = c.name.clone();
            if !fc.name.is_empty() {
                self.col_field.insert(key.clone(), fc.name.as_str().into());
            }
            self.col_doc.insert(key.clone(), fc.description.clone());
            self.col_deprecated.insert(key.clone(), fc.deprecated.clone());
            if !fc.json_type.is_empty() {
                if c.data_type != "json" {
                    return Err(format!(
                        ".columns.{col}: json_type needs a JSON column, but {} is {}",
                        quote(col),
                        c.column_type
                    ));
                }
                shapes.push((key, fc.json_type.as_str()));
            }
        }
        for kind in ROOT_FIELD_KINDS {
            let Some(fc) = tc.root_fields.by_kind(kind) else { continue };
            if t.is_view && MUTATION_ROOT_KINDS.contains(&kind) {
                return Err(format!(".root_fields.{kind}: {name} is a view, which has no mutations"));
            }
            let spec = self.roots.entry(kind).or_default();
            if !fc.name.is_empty() {
                spec.name = fc.name.as_str().into();
                self.list_explicit |= kind == config::ROOT_LIST;
            }
            spec.description = fc.description.clone();
            spec.deprecated = fc.deprecated.clone();
        }
        if !tc.primary_key.is_empty() {
            if !t.primary_key.is_empty() {
                return Err(format!(
                    ".primary_key: table {name} already has a primary key ({}); primary_key is for views and tables without one",
                    t.primary_key.join(", ")
                ));
            }
            let mut key = Vec::with_capacity(tc.primary_key.len());
            for k in &tc.primary_key {
                let Some(c) = t.column(k) else {
                    return Err(format!(".primary_key: {name} has no column {}", quote(k)));
                };
                if !keyable_column(c) {
                    return Err(format!(
                        ".primary_key: column {} ({}) cannot be a key column",
                        quote(k),
                        c.column_type
                    ));
                }
                key.push(c.name.clone());
            }
            self.read_key = key;
            self.logical_key = true;
        }
        for (col, expr) in shapes {
            let fail = |e: String| format!(".columns.{col}.json_type: {e}");
            let shape = parse_json_type_ref(expr).map_err(|e| fail(e.to_string()))?;
            // Only declared shapes: a list of a plain scalar is not one.
            if !json_types.contains_key(shape.name.as_str()) {
                return Err(fail(format!("{} is not declared under json_types", quote(&shape.name))));
            }
            self.col_json_type.insert(col, shape);
        }
        Ok(())
    }

    /// The configured name of a foreign-key relationship of the table.
    pub fn fk_name(&self, fk: &ForeignKey, outgoing: bool) -> Option<&FkRelName> {
        self.fk_names.iter().find(|n| n.outgoing == outgoing && *n.fk == *fk)
    }
}

/// Whether a column can be part of a key: compared by plain equality and
/// order (cursors seek on it). JSON, VECTOR and the large object types can't.
/// Neither can ENUM and SET: they sort by their member index but a cursor
/// seeks on the value as a string, so a page boundary would skip rows; BIT
/// and the spatial types have no usable order either.
pub(crate) fn keyable_column(c: &Column) -> bool {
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
            | "enum"
            | "set"
            | "bit"
            | "geometry"
            | "point"
            | "linestring"
            | "polygon"
            | "multipoint"
            | "multilinestring"
            | "multipolygon"
            | "geometrycollection"
    )
}

/// Explains why a declared relationship may not join column `a` to column `b`
/// (None = it may). Both must be keyable and map to the same GraphQL scalar
/// (or both to an integer one), so equal values also batch to the same key; a
/// DECIMAL pair must have the same declared type (equal values of different
/// scales would not match after conversion); character columns must share
/// charset and collation, as a real foreign key must: navigation compares the
/// parent's value under the target column's collation, while a relationship
/// filter compares the two columns directly under the coercion rules, so with
/// different collations ('ABC' vs 'abc' under utf8mb4_bin vs a *_ci one) the
/// field and its filter would disagree.
pub(crate) fn join_mismatch(a: &Column, b: &Column) -> Option<String> {
    let incompatible = Some("not join-compatible types".to_owned());
    if !keyable_column(a) || !keyable_column(b) {
        return incompatible;
    }
    let (sa, sb) = (&*scalar_for(a).name, &*scalar_for(b).name);
    let is_int = |s: &str| matches!(s, "Int" | "BigInt");
    let compatible = if sa == "Decimal" || sb == "Decimal" {
        sa == sb && a.column_type == b.column_type
    } else {
        sa == sb || is_int(sa) && is_int(sb)
    };
    if !compatible {
        return incompatible;
    }
    if a.collation == b.collation && a.charset == b.charset {
        return None;
    }
    let coll = |c: &Column| match &*c.collation {
        "" => "no collation".to_owned(),
        name => format!("collation {name}"),
    };
    Some(format!(
        "not join-compatible: {} vs {} (character columns must share charset and collation)",
        coll(a),
        coll(b)
    ))
}

/// Whether `a` and `b` hold the same column names.
pub(crate) fn same_column_set(a: &[Arc<str>], b: &[Arc<str>]) -> bool {
    let sorted = |cols: &[Arc<str>]| {
        let mut s = cols.to_vec();
        s.sort();
        s
    };
    !a.is_empty() && a.len() == b.len() && sorted(a) == sorted(b)
}

impl CatalogModel {
    /// Validates and records the relationships declared for `tm` (a table,
    /// view or native query) under the config path `prefix`. `tm` may be a
    /// copy of a table of this model; the caller stores it.
    pub fn apply_relationships_of(
        &mut self,
        tm: &mut TableModel,
        rels: &BTreeMap<String, Option<RelationshipConfig>>,
        prefix: &str,
    ) -> Result<(), String> {
        let t = tm.table.clone();
        let tn = quote(&t.name);
        for (rn, rc) in rels {
            let place = format!("{prefix}.relationships.{rn}");
            let Some(rc) = rc else { continue };
            if let Some((col, _)) = tm.col_field.iter().find(|(_, f)| ***f == **rn) {
                return Err(format!("{place}: the name is already the field of column {}", quote(col)));
            }
            if !rc.foreign_key.is_empty() {
                let named = name_foreign_key(tm, rn, rc).map_err(|e| format!("{place}: {e}"))?;
                tm.fk_names.push(named);
                continue;
            }

            let target = match self.tables.get(rc.target.as_str()) {
                Some(target) => target.clone(),
                None => {
                    return Err(format!(
                        "{place}: target {} is not among the exposed tables/views",
                        quote(&rc.target)
                    ));
                }
            };
            let (local, remote) = rc.mapping_columns();
            let mut pairs = Vec::with_capacity(local.len());
            for c in &local {
                let col =
                    t.column(c).ok_or_else(|| format!("{place}.mapping: {tn} has no column {}", quote(c)))?;
                pairs.push(col);
            }
            let mut joined = Vec::with_capacity(pairs.len());
            for (lc, r) in pairs.into_iter().zip(&remote) {
                let col = target.table.column(r).ok_or_else(|| {
                    format!("{place}.mapping: target {} has no column {}", quote(&rc.target), quote(r))
                })?;
                joined.push((lc, col));
            }
            // Ordered by the declaring table's columns: stable loader keys
            // and SQL.
            joined.sort_by_key(|(lc, _)| lc.ordinal);
            for (l, r) in &joined {
                if let Some(why) = join_mismatch(l, r) {
                    return Err(format!(
                        "{place}.mapping: {}.{} ({}) and {}.{} ({}) are {why}",
                        t.name, l.name, l.column_type, rc.target, r.name, r.column_type
                    ));
                }
            }
            let mut rel = DeclaredRel {
                name: rn.as_str().into(),
                object: rc.r#type == REL_OBJECT,
                target: target.table.name.clone(),
                local_cols: joined.iter().map(|(l, _)| l.name.clone()).collect(),
                target_cols: joined.iter().map(|(_, r)| r.name.clone()).collect(),
                unenforced: false,
                description: rc.description.clone(),
                deprecated: rc.deprecated.clone(),
            };
            if rel.object {
                let enforced = same_column_set(&rel.target_cols, &target.table.primary_key)
                    || target.table.unique_keys.iter().any(|uk| same_column_set(&rel.target_cols, &uk.columns));
                rel.unenforced =
                    !enforced && target.logical_key && same_column_set(&rel.target_cols, &target.read_key);
                if !enforced && !rel.unenforced {
                    return Err(format!(
                        "{place}: an object relationship must map onto the target's primary key, a usable unique key \
                         (a UNIQUE index whose columns are all NOT NULL and indexed in full, without prefix or \
                         expression parts) or its declared primary_key; ({}) is none of them on {} (use type: array)",
                        rel.target_cols.join(", "),
                        quote(&rc.target)
                    ));
                }
            }
            if !tm.native {
                self.related.insert(t.name.clone()); // (a native query is never a relationship target)
            }
            self.related.insert(rel.target.clone());
            tm.declared.push(rel);
        }
        Ok(())
    }

    /// The object type's description: the config's, else (if enabled) the
    /// table comment, else the generated text.
    pub fn table_description(&self, tm: &TableModel, schema_name: &str) -> String {
        if !tm.description.is_empty() {
            return tm.description.clone();
        }
        if self.comment_docs && !tm.table.comment.is_empty() {
            return tm.table.comment.clone();
        }
        let kind = if tm.table.is_view { "view" } else { "table" };
        format!("Row of {kind} {schema_name}.{}", tm.table.name)
    }

    /// A column field's description, chosen like `table_description`.
    pub fn column_description(&self, tm: &TableModel, c: &Column) -> String {
        if let Some(d) = tm.col_doc.get(&c.name).filter(|d| !d.is_empty()) {
            return d.clone();
        }
        if self.comment_docs && !c.comment.is_empty() {
            return c.comment.clone();
        }
        format!("Column {} ({})", c.name, c.column_type)
    }
}

/// Finds the foreign key a relationship entry names.
fn name_foreign_key(tm: &TableModel, rn: &str, rc: &RelationshipConfig) -> Result<FkRelName, String> {
    let t = &tm.table;
    let matches = |fk: &&Arc<ForeignKey>| {
        rc.foreign_key == *fk.constraint_name || rc.foreign_key == format!("{}.{}", fk.table, fk.constraint_name)
    };
    let mut found: Vec<(&Arc<ForeignKey>, bool)> = Vec::new();
    if rc.r#type != REL_ARRAY {
        found.extend(t.foreign_keys.iter().filter(matches).map(|fk| (fk, true)));
    }
    if rc.r#type != REL_OBJECT {
        found.extend(t.incoming_fks.iter().filter(matches).map(|fk| (fk, false)));
    }
    let (fk, outgoing) = match found[..] {
        [one] => one,
        [] => {
            return Err(format!(
                "{} has no foreign-key relationship {} (between exposed tables)",
                quote(&t.name),
                quote(&rc.foreign_key)
            ));
        }
        _ => {
            return Err(format!(
                "foreign_key {} is ambiguous here (a self-referencing key, or several tables use the name); set type: \
                 object|array or write it as <child_table>.<constraint>",
                quote(&rc.foreign_key)
            ));
        }
    };
    if let Some(other) = tm.fk_name(fk, outgoing) {
        return Err(format!("foreign key {} is already named {}", quote(&rc.foreign_key), quote(&other.name)));
    }
    Ok(FkRelName {
        fk: fk.clone(),
        outgoing,
        name: rn.into(),
        description: rc.description.clone(),
        deprecated: rc.deprecated.clone(),
    })
}
