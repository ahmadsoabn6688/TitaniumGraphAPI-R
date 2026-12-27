//! Per-table modeling: the top-level `tables:` section shapes how one table
//! (or view) appears in the GraphQL API, independent of any role.
//!
//! ```yaml
//! tables:
//!   post_stats:                       # a view
//!     primary_key: [post_id]          # logical key: cursors + _by_pk
//!     type_name: PostStats
//!     description: "Per-post comment statistics."
//!     root_fields:
//!       connection: postStatsPage     # shorthand: just the name
//!       by_pk: {name: postStats, description: "...", deprecated: "use posts.stats"}
//!     columns:
//!       comment_count: commentCount   # shorthand: just the name
//!       last_comment_at: {description: "Newest comment", deprecated: "unused"}
//!     relationships:
//!       post:                         # declared (no FK in the database)
//!         type: object
//!         target: posts
//!         mapping: {post_id: id}
//!   posts:
//!     relationships:
//!       writer:                       # renames the FK relationship of fk_posts_author
//!         foreign_key: fk_posts_author
//! ```
//!
//! Names given here are GraphQL names; every other part of the config (roles,
//! presets, filters, mappings) keeps using the SQL table and column names.

use std::collections::{BTreeMap, BTreeSet};

use crate::config::Config;
use crate::error::{ConfigError, bail};
use crate::gofmt::quote;
use crate::subscriptions::SubscriptionPolling;
use crate::yaml::{yaml_shorthand, yaml_struct};

/// One entry of the top-level `tables:` section.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableConfig {
    /// Declares a logical key for a table or view that has no primary key. It
    /// is used for `<t>_connection` cursors and `<t>_by_pk` and lets object
    /// relationships target the table; it is NOT enforced by the database (it
    /// must really identify one row).
    pub primary_key: Vec<String>,
    /// Renames the object type and every type derived from it
    /// (`<type>_bool_exp`, `<type>_connection`, `<type>_aggregate_result`, ...).
    pub type_name: String,
    /// Replaces the object type's description.
    pub description: String,
    /// Renames / documents / deprecates the root fields.
    pub root_fields: RootFields,
    /// Renames / documents / deprecates column fields, keyed by the SQL
    /// column name.
    pub columns: BTreeMap<String, Option<FieldConfig>>,
    /// Declares relationships without a foreign key, or names (documents,
    /// deprecates) a foreign-key relationship, keyed by the GraphQL field
    /// name.
    pub relationships: BTreeMap<String, Option<RelationshipConfig>>,
    /// Overrides the polling interval of the table's subscription fields.
    pub subscriptions: Option<SubscriptionPolling>,
}

/// The per-table root fields. Each entry is either a bare name or
/// {name, description, deprecated}.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RootFields {
    pub by_pk: Option<FieldConfig>,
    pub connection: Option<FieldConfig>,
    pub aggregate: Option<FieldConfig>,
    pub list: Option<FieldConfig>,
    pub insert: Option<FieldConfig>,
    pub insert_one: Option<FieldConfig>,
    pub update: Option<FieldConfig>,
    pub update_by_pk: Option<FieldConfig>,
    pub delete: Option<FieldConfig>,
    pub delete_by_pk: Option<FieldConfig>,
}

/// Root field kinds, as named under `root_fields`.
pub const ROOT_BY_PK: &str = "by_pk";
pub const ROOT_CONNECTION: &str = "connection";
pub const ROOT_AGGREGATE: &str = "aggregate";
pub const ROOT_LIST: &str = "list";
pub const ROOT_INSERT: &str = "insert";
pub const ROOT_INSERT_ONE: &str = "insert_one";
pub const ROOT_UPDATE: &str = "update";
pub const ROOT_UPDATE_BY_PK: &str = "update_by_pk";
pub const ROOT_DELETE: &str = "delete";
pub const ROOT_DELETE_BY_PK: &str = "delete_by_pk";

/// Every root field kind in schema order.
pub const ROOT_FIELD_KINDS: [&str; 10] = [
    ROOT_BY_PK,
    ROOT_CONNECTION,
    ROOT_AGGREGATE,
    ROOT_LIST,
    ROOT_INSERT,
    ROOT_INSERT_ONE,
    ROOT_UPDATE,
    ROOT_UPDATE_BY_PK,
    ROOT_DELETE,
    ROOT_DELETE_BY_PK,
];

impl RootFields {
    /// The configured entry of one root field kind (`None` = defaults).
    pub fn by_kind(&self, kind: &str) -> Option<&FieldConfig> {
        match kind {
            ROOT_BY_PK => self.by_pk.as_ref(),
            ROOT_CONNECTION => self.connection.as_ref(),
            ROOT_AGGREGATE => self.aggregate.as_ref(),
            ROOT_LIST => self.list.as_ref(),
            ROOT_INSERT => self.insert.as_ref(),
            ROOT_INSERT_ONE => self.insert_one.as_ref(),
            ROOT_UPDATE => self.update.as_ref(),
            ROOT_UPDATE_BY_PK => self.update_by_pk.as_ref(),
            ROOT_DELETE => self.delete.as_ref(),
            ROOT_DELETE_BY_PK => self.delete_by_pk.as_ref(),
            _ => None,
        }
    }
}

/// Renames, documents or deprecates one generated field. In YAML it is either
/// a bare name or a mapping:
///
/// ```yaml
/// title: headline
/// title: {name: headline, description: "Shown in lists", deprecated: "use subject"}
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FieldConfig {
    pub name: String,
    pub description: String,
    /// When set, marks the field @deprecated with this reason.
    pub deprecated: String,
    /// Gives a JSON column a declared shape from json_types (`Profile`, or
    /// `[Address]` for an array of objects). Columns only.
    pub json_type: String,
}

/// Relationship types.
pub const REL_OBJECT: &str = "object";
pub const REL_ARRAY: &str = "array";

/// One entry of `tables.<t>.relationships`. Either it declares a relationship
/// by column mapping (target + mapping + type), or it refers to a foreign-key
/// relationship (foreign_key, plus type for a self-referencing key) to rename,
/// document or deprecate it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RelationshipConfig {
    /// `object` (at most one target row; the target columns must be its
    /// primary key, a unique key or its declared primary_key) or `array`.
    pub r#type: String,
    /// The related table or view.
    pub target: String,
    /// Maps this table's columns to the target's columns.
    pub mapping: BTreeMap<String, String>,
    /// The foreign-key constraint whose relationship this entry names:
    /// "fk_name", or "child_table.fk_name" when ambiguous.
    pub foreign_key: String,
    pub description: String,
    pub deprecated: String,
}

impl RelationshipConfig {
    /// The mapping as parallel (local, target) column lists, ordered by the
    /// source column name (the caller re-orders by table position).
    pub fn mapping_columns(&self) -> (Vec<String>, Vec<String>) {
        self.mapping.iter().map(|(l, t)| (l.clone(), t.clone())).unzip()
    }
}

yaml_struct!(TableConfig, "config.TableConfig" {
    "primary_key" => primary_key,
    "type_name" => type_name,
    "description" => description,
    "root_fields" => root_fields,
    "columns" => columns,
    "relationships" => relationships,
    "subscriptions" => subscriptions,
});
yaml_struct!(RootFields, "config.RootFields" {
    "by_pk" => by_pk,
    "connection" => connection,
    "aggregate" => aggregate,
    "list" => list,
    "insert" => insert,
    "insert_one" => insert_one,
    "update" => update,
    "update_by_pk" => update_by_pk,
    "delete" => delete,
    "delete_by_pk" => delete_by_pk,
});
yaml_shorthand!(FieldConfig, "config.FieldConfig", name {
    "name" => name,
    "description" => description,
    "deprecated" => deprecated,
    "json_type" => json_type,
});
yaml_struct!(RelationshipConfig, "config.RelationshipConfig" {
    "type" => r#type,
    "target" => target,
    "mapping" => mapping,
    "foreign_key" => foreign_key,
    "description" => description,
    "deprecated" => deprecated,
});

/// Whether `s` is a GraphQL name usable for a generated type or field (the
/// "__" prefix is reserved for introspection).
pub fn valid_graphql_name(s: &str) -> bool {
    s.bytes().next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        && !s.starts_with("__")
}

/// The logical operators of `<t>_bool_exp`, which share the column fields'
/// and relationships' namespace.
pub(crate) fn is_logical_operator(name: &str) -> bool {
    matches!(name, "_and" | "_or" | "_not")
}

/// The first key column that is empty or listed twice.
pub(crate) fn bad_key_column(columns: &[String]) -> Option<&String> {
    let mut seen = BTreeSet::new();
    columns.iter().find(|k| k.is_empty() || !seen.insert(*k))
}

impl Config {
    /// Checks the `tables:` section without the database: names are valid
    /// GraphQL names and every relationship entry is well-formed. Whether the
    /// tables, columns and constraints exist is checked against the
    /// introspected schema when the API is built.
    pub(crate) fn validate_tables(&self) -> Result<(), ConfigError> {
        for (table, tc) in &self.tables {
            let Some(tc) = tc else { continue };
            let at = format!("tables.{table}");
            if !tc.type_name.is_empty() && !valid_graphql_name(&tc.type_name) {
                bail!("{at}.type_name {} is not a valid GraphQL name", quote(&tc.type_name));
            }
            if let Some(k) = bad_key_column(&tc.primary_key) {
                bail!("{at}.primary_key: column {} is empty or listed twice", quote(k));
            }
            for kind in ROOT_FIELD_KINDS {
                let Some(fc) = tc.root_fields.by_kind(kind) else { continue };
                if !fc.name.is_empty() && !valid_graphql_name(&fc.name) {
                    bail!("{at}.root_fields.{kind}: {} is not a valid GraphQL name", quote(&fc.name));
                }
                if !fc.json_type.is_empty() {
                    bail!("{at}.root_fields.{kind}: json_type applies to columns only");
                }
            }
            for (col, fc) in &tc.columns {
                let Some(fc) = fc else { continue };
                if !fc.name.is_empty() && !valid_graphql_name(&fc.name) {
                    bail!("{at}.columns.{col}: {} is not a valid GraphQL name", quote(&fc.name));
                }
                if is_logical_operator(&fc.name) {
                    bail!(
                        "{at}.columns.{col}: {} is not a usable column field name (it is a logical operator of the where filter)",
                        quote(&fc.name)
                    );
                }
            }
            validate_relationships(&at, &tc.relationships, true)?;
        }
        Ok(())
    }

    /// Every table name the config refers to explicitly, sorted: the
    /// schema_gen.tables include list, the role rules (not "*"), the
    /// `tables:` entries and their relationship targets, and the relationship
    /// targets of native queries. Views are introspected only when named
    /// here, so a config that never mentions a view sees the same catalog
    /// (and the same GraphQL names) as before views were supported.
    pub fn named_tables(&self) -> Vec<String> {
        let mut set: BTreeSet<&String> = self.schema_gen.tables.include.iter().collect();
        set.extend(self.roles.values().flatten().flat_map(|role| role.tables.keys()).filter(|t| *t != "*"));
        set.extend(self.tables.keys());
        let table_rels = self.tables.values().flatten().map(|tc| &tc.relationships);
        let native_rels = self.native_queries.values().flatten().map(|nq| &nq.relationships);
        for rels in table_rels.chain(native_rels) {
            set.extend(rels.values().flatten().map(|rc| &rc.target).filter(|t| !t.is_empty()));
        }
        set.into_iter().cloned().collect()
    }
}

/// Checks the relationship entries under `at` (a `tables.<t>` or
/// `native_queries.<q>` path). `allow_fk`: entries may name a foreign-key
/// relationship instead of declaring one.
pub(crate) fn validate_relationships(
    at: &str,
    rels: &BTreeMap<String, Option<RelationshipConfig>>,
    allow_fk: bool,
) -> Result<(), ConfigError> {
    for (name, rc) in rels {
        let rw = format!("{at}.relationships.{name}");
        if !valid_graphql_name(name) || is_logical_operator(name) {
            bail!("{rw}: {} is not a usable relationship field name", quote(name));
        }
        let Some(rc) = rc else { bail!("{rw}: empty relationship") };
        if !["", REL_OBJECT, REL_ARRAY].contains(&rc.r#type.as_str()) {
            bail!("{rw}.type {} must be object or array", quote(&rc.r#type));
        }
        if !rc.foreign_key.is_empty() {
            if !allow_fk {
                bail!(
                    "{rw}: foreign_key does not apply here (a native query has no foreign keys); declare target, mapping and type"
                );
            }
            if !rc.target.is_empty() || !rc.mapping.is_empty() {
                bail!(
                    "{rw}: foreign_key names an existing foreign-key relationship; it cannot also have target or mapping"
                );
            }
            continue;
        }
        if rc.target.is_empty() || rc.mapping.is_empty() {
            if !allow_fk {
                bail!("{rw}: a declared relationship needs target and mapping");
            }
            bail!(
                "{rw}: a declared relationship needs target and mapping (or foreign_key to name a foreign-key relationship)"
            );
        }
        if rc.r#type.is_empty() {
            bail!("{rw}: type is required (object or array)");
        }
        let mut targets = BTreeSet::new();
        for (local, target) in &rc.mapping {
            if local.is_empty() || target.is_empty() {
                bail!("{rw}.mapping: empty column name");
            }
            if !targets.insert(target) {
                bail!("{rw}.mapping: target column {} is mapped twice", quote(target));
            }
        }
    }
    Ok(())
}
