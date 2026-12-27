//! The role-independent GraphQL namespace: name sanitizing, the reservation
//! of every generated field and type name, and the collision checks.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use gqlgate_catalog::{Catalog, UniqueKey};
use gqlgate_config::{self as config, quote};
use gqlgate_graphql::{Args, InputValueDef, TypeRef};

use crate::aggregate::agg_type_suffixes;
use crate::model::{CatalogModel, MUTATION_ROOT_KINDS, TableModel};
use crate::native::reserve_native_names;
use crate::runtime::TableInfo;
use crate::scalars::scalar_for;

/// Name -> what owns it (for messages).
pub(crate) type Namespace = BTreeMap<Arc<str>, String>;

/// Sanitizes a SQL identifier into a valid GraphQL name
/// (`/[_A-Za-z][_0-9A-Za-z]*/`, not starting with the reserved "__").
pub(crate) fn graphql_name(raw: &str) -> String {
    let mut n: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    if n.is_empty() || n.starts_with(|c: char| c.is_ascii_digit()) {
        n.insert(0, '_');
    }
    let underscores = n.len() - n.trim_start_matches('_').len();
    n.split_off(underscores.saturating_sub(1))
}

/// Every scalar name that can appear in a generated schema, the GraphQL
/// builtins included. Reserves their names (and their comparison types)
/// against colliding table-derived type names.
const SCALAR_TYPE_NAMES: [&str; 12] = [
    "String", "Int", "Float", "Boolean", "ID", "BigInt", "Decimal", "DateTime", "Date", "JSON", "Bytes", "Vector",
];

/// The reserved names of a catalog.
#[derive(Debug, Default)]
pub(crate) struct NameReservation {
    /// Global type names -> owner. Per-role type names (e.g. restricted
    /// comparison types) are checked against it.
    pub types: Namespace,
    /// Each table's `<t>_mutation_response` type name.
    pub mut_resp: BTreeMap<Arc<str>, Arc<str>>,
    /// Per table and unique index, the root-field names of the unique-key
    /// lookups.
    pub unique: BTreeMap<Arc<str>, BTreeMap<Arc<str>, UniqueNames>>,
    /// Each table's `<t>_list` root field name (None when the default name
    /// was already taken).
    pub list: BTreeMap<Arc<str>, Option<Arc<str>>>,
    /// The generated fields left out because of a name collision (logged at
    /// startup).
    pub skipped: Vec<String>,
}

/// The root fields of one unique key: `<t>_by_<cols>`,
/// `update_<t>_by_<cols>` and `delete_<t>_by_<cols>`. None = some other field
/// already has the name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct UniqueNames {
    pub query: Option<Arc<str>>,
    pub update: Option<Arc<str>>,
    pub delete: Option<Arc<str>>,
}

/// `_by_<col1>_and_<col2>...` for a unique key (the columns' GraphQL field
/// names).
fn unique_suffix(tm: &TableModel, uk: &UniqueKey) -> String {
    let cols: Vec<Arc<str>> = uk.columns.iter().map(|c| tm.field_of(c)).collect();
    format!("_by_{}", cols.join("_and_"))
}

fn claim(ns: &mut Namespace, name: &str, owner: &str, kind: &str) -> Result<(), String> {
    if let Some(other) = ns.get(name) {
        return Err(format!(
            "generated {kind} name {} for table {} collides with {other}; rename or exclude one table via \
             schema_gen.tables (or rename it under tables:)",
            quote(name),
            quote(owner)
        ));
    }
    ns.insert(name.into(), format!("table {owner}"));
    Ok(())
}

/// The first of `base`, `base_1`, `base_2`, ... that is free.
fn free_name(base: String, taken: impl Fn(&str) -> bool) -> Arc<str> {
    let mut name = base.clone();
    let mut i = 0;
    while taken(&name) {
        i += 1;
        name = format!("{base}_{i}");
    }
    name.into()
}

/// Rejects two tables, or two columns of one, that map to the same name.
fn check_duplicates(cat: &Catalog, m: &CatalogModel) -> Result<(), String> {
    let mut seen_tables: BTreeMap<&str, &str> = BTreeMap::new();
    for (tn, tm) in in_order(cat, m) {
        if let Some(other) = seen_tables.insert(&tm.type_name, tn) {
            return Err(format!(
                "tables {} and {} both map to GraphQL name {}; exclude one via schema_gen.tables (or rename one with \
                 tables.<t>.type_name)",
                quote(other),
                quote(tn),
                quote(&tm.type_name)
            ));
        }
        let mut seen_cols: BTreeMap<Arc<str>, &str> = BTreeMap::new();
        for c in &tm.table.columns {
            let field = tm.field_of(&c.name);
            if let Some(other) = seen_cols.insert(field.clone(), &c.name) {
                return Err(format!(
                    "table {}: columns {} and {} both map to GraphQL name {}",
                    quote(tn),
                    quote(other),
                    quote(&c.name),
                    quote(&field)
                ));
            }
        }
    }
    Ok(())
}

/// The models of the catalog's tables, in catalog order.
fn in_order<'a>(cat: &'a Catalog, m: &'a CatalogModel) -> impl Iterator<Item = (&'a Arc<str>, &'a Arc<TableModel>)> {
    cat.table_order.iter().filter_map(|tn| Some((tn, m.tables.get(tn)?)))
}

/// Builds the namespace and rejects collisions among the fixed names (the
/// defaults, or the names the config gives): two SQL identifiers that
/// sanitize to the same name, but also derived root-field and type names, so
/// a legal pair like tables `users` + `users_connection` is an actionable
/// startup message instead of a silently replaced field.
///
/// Names added later (the per-table mutation response types, the unique-key
/// fields and the default `<t>_list` fields) are claimed only after every
/// fixed name, and never fail the build: a schema that worked before keeps
/// working.
pub(crate) fn reserve_names(cat: &Catalog, m: &CatalogModel) -> Result<NameReservation, String> {
    check_duplicates(cat, m)?;

    let builtin = |names: &[&str]| -> Namespace {
        names.iter().map(|&n| (n.into(), "(built-in)".to_owned())).collect()
    };
    let mut query_fields = builtin(&["_role"]);
    let mut mutation_fields = Namespace::new();
    // The global type namespace starts with the fixed and scalar type names.
    let mut types =
        builtin(&["Query", "Mutation", "order_by", "mutation_response", "page_info", "vector_metric"]);
    for s in SCALAR_TYPE_NAMES {
        types.insert(s.into(), "(built-in scalar)".into());
        types.insert(format!("{s}_comparison_exp").into(), "(built-in)".into());
    }
    // Declared JSON shapes are fixed type names too.
    for n in m.json_types.keys() {
        if let Some(other) = types.get(n) {
            return Err(format!("json_types.{n}: the type name is already used by {other}"));
        }
        types.insert(n.clone(), format!("json_types.{n}"));
    }

    for (tn, tm) in in_order(cat, m) {
        let (n, view) = (&*tm.type_name, tm.table.is_view);
        let mut query_of: Vec<Arc<str>> =
            [config::ROOT_BY_PK, config::ROOT_CONNECTION, config::ROOT_AGGREGATE].map(|k| tm.root_name(k)).into();
        if tm.list_explicit {
            query_of.push(tm.root_name(config::ROOT_LIST));
        }
        // A nearest-neighbor query field per vector column.
        query_of.extend(
            tm.table.columns.iter().filter(|c| c.data_type == "vector").map(|c| tm.nearest_field(&c.name)),
        );
        for f in &query_of {
            claim(&mut query_fields, f, tn, "query field")?;
        }
        if !view {
            for kind in MUTATION_ROOT_KINDS {
                claim(&mut mutation_fields, &tm.root_name(kind), tn, "mutation field")?;
            }
        }
        let mut suffixes = vec!["", "_bool_exp", "_order_by"];
        if !view {
            suffixes.extend(["_insert_input", "_set_input"]);
        }
        suffixes.extend(["_connection", "_aggregate_result", "_neighbor"]);
        for suffix in suffixes {
            claim(&mut types, &format!("{n}{suffix}"), tn, "type")?;
        }
        for suffix in agg_type_suffixes() {
            claim(&mut types, &format!("{n}{suffix}"), tn, "type")?;
        }
    }

    let mut r = NameReservation::default();
    // <t>_mutation_response, numbered if a table-derived name already has it.
    for (tn, tm) in in_order(cat, m).filter(|(_, tm)| !tm.table.is_view) {
        let name = free_name(format!("{}_mutation_response", tm.type_name), |n| types.contains_key(n));
        types.insert(name.clone(), format!("table {tn}"));
        r.mut_resp.insert(tn.clone(), name);
    }
    // Unique-key lookups; a name another field already has is left out.
    for (tn, tm) in in_order(cat, m) {
        let mut names = BTreeMap::new();
        for uk in &tm.table.unique_keys {
            let mut soft = |ns: &mut Namespace, name: String, kind: &str| -> Option<Arc<str>> {
                let name: Arc<str> = name.into();
                if let Some(other) = ns.get(&name) {
                    r.skipped.push(format!(
                        "{kind} {} for unique key {tn}.{} (already used by {other})",
                        quote(&name),
                        uk.name
                    ));
                    return None;
                }
                ns.insert(name.clone(), format!("table {tn}"));
                Some(name)
            };
            let stem = format!("{}{}", tm.field_base, unique_suffix(tm, uk));
            let lookups = UniqueNames {
                query: soft(&mut query_fields, stem.clone(), "query field"),
                update: soft(&mut mutation_fields, format!("update_{stem}"), "mutation field"),
                delete: soft(&mut mutation_fields, format!("delete_{stem}"), "mutation field"),
            };
            names.insert(uk.name.clone(), lookups);
        }
        r.unique.insert(tn.clone(), names);
    }
    // <t>_list (the bounded list of roles without a usable key) is the newest
    // generated field: a default name that is already taken is left out.
    for (tn, tm) in in_order(cat, m) {
        let name = tm.root_name(config::ROOT_LIST);
        let name = if tm.list_explicit {
            Some(name)
        } else if let Some(other) = query_fields.get(&name) {
            r.skipped
                .push(format!("query field {} for the list of {tn} (already used by {other})", quote(&name)));
            None
        } else {
            query_fields.insert(name.clone(), format!("table {tn}"));
            Some(name)
        };
        r.list.insert(tn.clone(), name);
    }
    // Native queries come last: their names are fixed, so one that a table's
    // generated field or type (unique-key lookup and <t>_list included)
    // already has fails the build instead of silently replacing it.
    reserve_native_names(m, &mut query_fields, &mut types)?;
    r.types = types;
    Ok(r)
}

impl NameReservation {
    /// Renames every `<t>_mutation_response` type whose name is in `taken`
    /// (the types custom fields bring along) to the next free numbered name.
    /// The response types are newer than any custom field, so a custom type
    /// that already has the name keeps it and the schema still builds.
    /// Returns a description of each rename.
    pub fn avoid_types(&mut self, cat: &Catalog, m: &CatalogModel, taken: &BTreeSet<Arc<str>>) -> Vec<String> {
        let mut renamed = Vec::new();
        for (tn, tm) in in_order(cat, m) {
            let Some(old) = self.mut_resp.get(tn).filter(|n| taken.contains(*n)).cloned() else { continue };
            self.types.remove(&old);
            let name = free_name(format!("{}_mutation_response", tm.type_name), |n| {
                self.types.contains_key(n) || taken.contains(n)
            });
            self.types.insert(name.clone(), format!("table {tn}"));
            renamed.push(format!("{old} -> {name} (table {tn})"));
            self.mut_resp.insert(tn.clone(), name);
        }
        renamed
    }

    /// The table's `<t>_list` root field, unless its default name was taken.
    pub fn list_name(&self, table: &str) -> Option<&Arc<str>> {
        self.list.get(table)?.as_ref()
    }
}

impl TableModel {
    /// The nearest-neighbor query field of a vector column.
    pub fn nearest_field(&self, col: &str) -> Arc<str> {
        format!("{}_nearest_by_{}", self.field_base, self.field_of(col)).into()
    }
}

/// The names of the types derived from a table's object type.
impl TableInfo {
    fn derived(&self, suffix: &str) -> Arc<str> {
        format!("{}{suffix}", self.type_name).into()
    }
    pub fn bool_exp_name(&self) -> Arc<str> {
        self.derived("_bool_exp")
    }
    pub fn order_by_name(&self) -> Arc<str> {
        self.derived("_order_by")
    }
    pub fn connection_name(&self) -> Arc<str> {
        self.derived("_connection")
    }
    pub fn aggregate_name(&self) -> Arc<str> {
        self.derived("_aggregate_result")
    }
    pub fn neighbor_name(&self) -> Arc<str> {
        self.derived("_neighbor")
    }
    /// The column-specific comparison type of a column whose operators are
    /// restricted.
    pub fn restricted_comparison_name(&self, col: &str) -> Arc<str> {
        self.derived(&format!("_{}_comparison_exp", self.field_of(col)))
    }
    /// `[<t>!]!`
    pub fn rows_type(&self) -> TypeRef {
        self.object_type().non_null().list().non_null()
    }
    /// The nullable `where` argument.
    pub fn where_arg(&self) -> InputValueDef {
        InputValueDef::new(TypeRef::Named(self.bool_exp_name()))
    }
    /// The GraphQL field name of a column.
    pub fn field_of(&self, col: &str) -> Arc<str> {
        self.col_to_field.get(col).cloned().unwrap_or_else(|| col.into())
    }
    /// One non-null argument per key column, named like the column's field.
    pub fn key_args(&self, cols: &[Arc<str>]) -> Args {
        let arg = |c: &Arc<str>| {
            let col = self.table.column(c)?;
            let ty = TypeRef::Named(scalar_for(col).name.clone()).non_null();
            Some((self.field_of(c), InputValueDef::new(ty)))
        };
        cols.iter().filter_map(arg).collect()
    }
}
