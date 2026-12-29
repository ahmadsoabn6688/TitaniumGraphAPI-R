//! The state resolvers work on: a role's immutable view of the catalog.
//!
//! The builder first computes everything here (phase 1), freezes it into an
//! `Arc<RoleView>`, and only then creates the GraphQL types, whose resolvers
//! capture that `Arc` (phase 2). Relationships refer to their target table by
//! name, so the view has no reference cycles.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use gqlgate_catalog::{Catalog, Column, ForeignKey, Table};
use gqlgate_config::Config;
use gqlgate_db::Db;
use gqlgate_graphql::{ExecContext, FieldError, RowShape, TypeRef};
use gqlgate_rbac::{ArgPreset, Identity, TableAccess};

use crate::errors::internal_error;
use crate::filter::CustomOp;
use crate::hooks::{Hooks, ObjectField};
use crate::model::{CatalogModel, TableModel};
use crate::names::NameReservation;
use crate::native::NativeModel;
use crate::projection::ProjectionCache;
use crate::sql::quote_ident;

/// State shared by every role of one build.
pub(crate) struct Shared {
    /// None only in unit tests that build without a database.
    pub db: Option<Db>,
    pub cfg: Arc<Config>,
    pub catalog: Arc<Catalog>,
    pub hooks: Arc<Hooks>,
    pub model: CatalogModel,
    pub names: NameReservation,
    /// schema_gen.custom_operators by name, and their configured order.
    pub custom_ops: BTreeMap<Arc<str>, Arc<CustomOp>>,
    pub custom_order: Vec<Arc<str>>,
    pub timeout: Duration,
    /// The cluster honours *_ci collations (TiDB's new collation framework).
    pub ci_collations: bool,
}

/// One role's view of the catalog.
pub(crate) struct RoleView {
    pub shared: Arc<Shared>,
    pub role: Arc<str>,
    /// Tables the role can touch at all, by SQL name.
    pub tables: BTreeMap<Arc<str>, Arc<TableInfo>>,
    /// Native queries the role is granted, by name.
    pub natives: BTreeMap<Arc<str>, Arc<NativeInfo>>,
    /// Hook-provided object fields the role sees, per SQL table name.
    pub object_fields: BTreeMap<Arc<str>, Vec<Arc<ObjectField>>>,
    /// What recently executed operations read (see projection.rs).
    pub projections: ProjectionCache,
}

/// The per-role view of one table (or of a native query's result).
#[derive(Clone)]
pub(crate) struct TableInfo {
    pub table: Arc<Table>,
    /// Role-independent names, docs, read key.
    pub model: Arc<TableModel>,
    pub access: TableAccess,
    pub type_name: Arc<str>,
    /// GraphQL field name -> column.
    pub field_to_col: HashMap<Arc<str>, Arc<Column>>,
    /// Column name -> GraphQL field name.
    pub col_to_field: HashMap<Arc<str>, Arc<str>>,

    // Select-able tables only:
    /// Filterable column -> allowed operators, in schema order.
    pub filter_ops: BTreeMap<Arc<str>, Vec<Arc<str>>>,
    /// Role-visible relationships, in field order.
    pub rels: Vec<Arc<RelInfo>>,
    /// The ones usable in this table's bool_exp, by field name.
    pub filter_rels: BTreeMap<Arc<str>, Arc<RelInfo>>,
    /// The select row filter (if any) was verified to resolve against this
    /// table alone, so it may be embedded in relationship subqueries.
    pub select_filter_ok: bool,
    /// The view of a native query's result: `table` is synthetic.
    pub native: bool,
    /// Every readable column, in order: what an unprojected read returns.
    pub all: Arc<Projection>,
    /// Columns every projection keeps: keys and relationship join columns.
    pub always: BTreeSet<Arc<str>>,
}

/// The columns one read fetches (a subset of the role's readable columns).
#[derive(Debug)]
pub(crate) struct Projection {
    pub cols: Vec<Arc<Column>>,
    pub shape: Arc<RowShape>,
    /// "`a`, `b`" for the SELECT list.
    pub select_list: String,
}

impl Projection {
    pub fn new(cols: Vec<Arc<Column>>) -> Arc<Self> {
        let shape = RowShape::new(cols.iter().map(|c| c.name.clone()));
        let select_list = cols.iter().map(|c| quote_ident(&c.name)).collect::<Vec<_>>().join(", ");
        Arc::new(Self { cols, shape, select_list })
    }
}

/// One relationship of a table as seen by a role: an object relationship
/// (this row -> at most one target row) or an array relationship (target rows
/// matching this row).
#[derive(Clone, Debug)]
pub(crate) struct RelInfo {
    pub name: Arc<str>,
    /// Identifies the relationship for request-scoped loaders: the FK's table
    /// and constraint name, or "\0cfg:<table>.<name>" / "\0native:.." for a
    /// declared one (a table name is never empty, so they never collide).
    pub key: String,
    /// None for a declared relationship.
    pub fk: Option<Arc<ForeignKey>>,
    /// Object relationship.
    pub outgoing: bool,
    /// SQL name of the target table (always select-able for the role).
    pub target: Arc<str>,
    pub local_cols: Vec<Arc<str>>,
    pub target_cols: Vec<Arc<str>>,
    /// A declared object relationship onto a logical (unenforced) key.
    pub unenforced: bool,
    pub description: String,
    pub deprecated: String,
    /// Offered in this table's bool_exp.
    pub filterable: bool,
    /// The `<rel>_aggregate` field of an array relationship ("" otherwise).
    pub agg_name: Arc<str>,
}

/// One role's view of one native query.
pub(crate) struct NativeInfo {
    pub model: Arc<NativeModel>,
    /// The result columns as a role-scoped table view.
    pub ti: Arc<TableInfo>,
    /// Argument values the role forces, by argument name.
    pub presets: BTreeMap<Arc<str>, ArgPreset>,
    /// Names of the arguments the client may (or must) pass, sorted.
    pub client_args: Vec<Arc<str>>,
    /// Some client argument is required.
    pub args_required: bool,
}

impl RoleView {
    /// The view of a table a relationship points at.
    pub fn table(&self, name: &str) -> Result<&Arc<TableInfo>, FieldError> {
        self.tables.get(name).ok_or_else(|| internal_error(format!("internal error: no table view for {name:?}")))
    }
    pub fn db(&self) -> Result<&Db, FieldError> {
        self.shared.db.as_ref().ok_or_else(|| internal_error("internal error: no database"))
    }
    /// `schema`.`table`
    pub fn qualified(&self, t: &Table) -> String {
        format!("{}.{}", quote_ident(&self.shared.catalog.schema_name), quote_ident(&t.name))
    }
    /// [`RoleView::qualified`] for a batched lookup by `cols`: names the
    /// index that starts with them, if one does (see [`Table::index_led_by`]).
    pub fn qualified_for_lookup<S: AsRef<str>>(&self, t: &Table, cols: &[S]) -> String {
        match t.index_led_by(cols) {
            Some(index) => format!("{} USE INDEX ({})", self.qualified(t), quote_ident(&index.name)),
            None => self.qualified(t),
        }
    }
    pub fn default_page_size(&self) -> i64 {
        self.shared.cfg.schema_gen.default_page_size
    }
    pub fn max_page_size(&self) -> i64 {
        self.shared.cfg.schema_gen.max_page_size
    }
}

impl TableInfo {
    /// Whether the role may compare the column with `op` in `where`.
    pub fn op_allowed(&self, col: &str, op: &str) -> bool {
        self.filter_ops.get(col).is_some_and(|ops| ops.iter().any(|o| &**o == op))
    }
    /// Whether the role may read every one of `cols`.
    pub fn readable<S: AsRef<str>>(&self, cols: &[S]) -> bool {
        self.access.select.as_ref().is_some_and(|s| cols.iter().all(|c| s.column_set.contains(c.as_ref())))
    }
    /// A primary key exists and is wholly readable: by-primary-key fields
    /// must not become an oracle on a key column the role cannot read.
    pub fn pk_exposable(&self) -> bool {
        !self.table.primary_key.is_empty() && self.readable(&self.table.primary_key)
    }
    /// The same for the read key (the primary key or a declared one), which
    /// gates connections and the by_pk query.
    pub fn read_key_exposable(&self) -> bool {
        !self.model.read_key.is_empty() && self.readable(&self.model.read_key)
    }
    pub fn object_type(&self) -> TypeRef {
        TypeRef::Named(self.type_name.clone())
    }
}

/// The caller of the current request.
pub(crate) fn identity(ctx: &ExecContext) -> Result<Arc<Identity>, FieldError> {
    // The server always installs one: without it the gateway is embedded wrong.
    ctx.data::<Identity>().ok_or_else(|| internal_error("unauthenticated request"))
}
