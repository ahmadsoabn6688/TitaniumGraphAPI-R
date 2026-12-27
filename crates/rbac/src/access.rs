use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use gqlgate_catalog::{Catalog, Column, Table};
use gqlgate_config::{OpPerm, Role, quote};
use gqlgate_graphql::{Map, Value};

use crate::claims::{bindable, lookup_claim, preset_path};
use crate::filter::Filter;

/// The fully resolved permission set of one role over one catalog.
#[derive(Clone, Debug)]
pub struct Access {
    pub role: Arc<str>,
    tables: BTreeMap<Arc<str>, TableAccess>,
}

impl Access {
    /// The resolved access for a table, or None when the role may do nothing
    /// with it.
    pub fn table(&self, name: &str) -> Option<&TableAccess> {
        self.tables.get(name)
    }
}

/// The per-operation access of one role on one table; None = denied.
#[derive(Clone, Debug, Default)]
pub struct TableAccess {
    pub select: Option<Arc<OpAccess>>,
    pub insert: Option<Arc<OpAccess>>,
    pub update: Option<Arc<OpAccess>>,
    pub delete: Option<Arc<OpAccess>>,
}

/// One allowed operation.
#[derive(Clone, Debug, Default)]
pub struct OpAccess {
    /// The effective columns (readable for select, writable for
    /// insert/update), in table order. Never empty.
    pub columns: Vec<Arc<Column>>,
    /// Their names.
    pub column_set: HashSet<Arc<str>>,
    /// The row-level condition; None when unrestricted. Never set for insert
    /// (an insert filter becomes the check).
    pub filter: Option<Arc<Filter>>,
    /// The write check (insert/update): every row the write produces must
    /// satisfy it, or the mutation is rolled back.
    pub check: Option<Arc<Filter>>,
    /// An insert check that came from the rule's `filter` key (accepted for
    /// backward compatibility) rather than `check`.
    pub check_from_filter: bool,
    /// Server-forced column values for insert/update, by column name.
    pub presets: Vec<Preset>,

    /// The rule came from a named table entry rather than the "*" wildcard
    /// (names that don't fit a table are errors for explicit rules and are
    /// skipped for wildcard ones).
    pub explicit: bool,
    /// The columns usable in `where` (select only) with their operator
    /// allow-lists, None there meaning every operator. None = every readable
    /// column.
    pub filter_columns: Option<BTreeMap<Arc<str>, Option<Vec<String>>>>,
    /// The table-wide operator allow-list: None = all, empty = none.
    pub filter_operators: Option<Vec<String>>,
    /// The relationship fields usable in `where`; None = every relationship
    /// the role can follow.
    pub filter_relationships: Option<Vec<String>>,
    /// The role may subscribe to the read root fields (select only; live
    /// queries re-run with this same permission).
    pub subscribe: bool,
}

impl OpAccess {
    /// Whether a readable column may appear in `where` at all (operator
    /// allow-lists are applied by the schema builder).
    pub fn filterable(&self, column: &str) -> bool {
        self.column_set.contains(column) && self.filter_columns.as_ref().is_none_or(|f| f.contains_key(column))
    }
}

/// Forces a column to a value on insert/update, overriding client input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preset {
    pub column: Arc<Column>,
    /// Set when the value comes from a JWT claim, else "".
    pub claim_path: String,
    /// Used when `claim_path` is empty.
    pub literal: Arc<str>,
}

impl Preset {
    /// Resolves the preset for the given claims. A number is a
    /// [`Value::Float`], as in JSON, except for integers from 2^53 on, which
    /// stay exact ([`Value::Int`] or [`Value::UInt`]).
    pub fn value(&self, claims: &Map) -> Result<Value, String> {
        let path = &self.claim_path;
        if path.is_empty() {
            return Ok(Value::Str(self.literal.clone()));
        }
        let claim = lookup_claim(claims, path).ok_or_else(|| {
            format!(
                "permission preset for column {} needs JWT claim {}, which is missing from the token",
                quote(&self.column.name),
                quote(path)
            )
        })?;
        bindable(claim)
            .ok_or_else(|| format!("JWT claim {} is not a scalar and cannot be used as a preset value", quote(path)))
    }
}

/// One role's access to one native query.
#[derive(Clone, Debug)]
pub struct NativeAccess {
    /// The readable result columns, the row filter and the filter surface,
    /// exactly as for a table.
    pub select: Arc<OpAccess>,
    /// Forced argument values, by argument name; the client cannot set or
    /// override a preset argument.
    pub presets: BTreeMap<Arc<str>, ArgPreset>,
}

/// Forces one native query argument to a claim value or a literal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArgPreset {
    pub arg: Arc<str>,
    /// Set when the value comes from a JWT claim, else "".
    pub claim_path: String,
    /// Used when `claim_path` is empty.
    pub literal: Arc<str>,
}

impl ArgPreset {
    /// Resolves the preset for the given claims. A missing claim is an error
    /// (never "no preset"); only scalar claims can be bound, and a number has
    /// the form described at [`Preset::value`]. A JSON-null claim resolves to
    /// `Null`, which the native query layer rejects (a preset never binds
    /// NULL).
    pub fn value(&self, claims: &Map) -> Result<Value, String> {
        let path = &self.claim_path;
        if path.is_empty() {
            return Ok(Value::Str(self.literal.clone()));
        }
        let claim = lookup_claim(claims, path).ok_or_else(|| {
            format!(
                "argument preset {} needs JWT claim {}, which is missing from the token",
                quote(&self.arg),
                quote(path)
            )
        })?;
        bindable(claim).ok_or_else(|| {
            format!("JWT claim {} is not a scalar and cannot be used as an argument preset", quote(path))
        })
    }
}

/// Validates and flattens one role's config rules over the catalog.
pub fn resolve(role_name: &str, role: &Role, cat: &Catalog) -> Result<Access, String> {
    // Explicitly named tables must exist in the exposed catalog; typos here
    // would otherwise silently grant nothing.
    for table in role.tables.keys() {
        if table != "*" && !cat.tables.contains_key(table.as_str()) {
            return Err(format!(
                "role {} grants permissions on table {}, which is not among the exposed tables of schema {}",
                quote(role_name),
                quote(table),
                quote(&cat.schema_name)
            ));
        }
    }
    let rule = |name: &str| role.tables.get(name).and_then(Option::as_ref);
    let mut tables = BTreeMap::new();
    for name in &cat.table_order {
        let Some(table) = cat.table(name) else { continue };
        // The "*" wildcard covers base tables only: a view is exposed to a
        // role only when the role names it.
        let (perm, explicit) = match rule(name) {
            Some(perm) => (perm, true),
            None if table.is_view => continue,
            None => match rule("*") {
                Some(perm) => (perm, false),
                None => continue,
            },
        };
        if table.is_view {
            for (op, p) in [("insert", &perm.insert), ("update", &perm.update), ("delete", &perm.delete)] {
                if p.as_ref().is_some_and(|p| p.allow) {
                    return Err(format!(
                        "role {} grants {op} on {}, which is a view (views are read-only; grant select only)",
                        quote(role_name),
                        quote(name)
                    ));
                }
            }
        }
        let op = |op, perm: &Option<OpPerm>| -> Result<Option<Arc<OpAccess>>, String> {
            let Some(perm) = perm else { return Ok(None) };
            let Some(mut access) = resolve_op(role_name, table, op, perm, explicit)? else { return Ok(None) };
            access.presets = resolve_presets(role_name, table, op, perm, explicit)?;
            Ok(Some(Arc::new(access)))
        };
        let access = TableAccess {
            select: op("select", &perm.select)?,
            insert: op("insert", &perm.insert)?,
            update: op("update", &perm.update)?,
            delete: op("delete", &perm.delete)?,
        };
        if [&access.select, &access.insert, &access.update, &access.delete].iter().any(|op| op.is_some()) {
            tables.insert(name.clone(), access);
        }
    }
    Ok(Access { role: role_name.into(), tables })
}

/// Turns one permission into an [`OpAccess`], without its presets. For rules
/// from the "*" wildcard entry (`explicit` = false), column names that a
/// particular table lacks are skipped instead of rejected; if the column list
/// then comes up empty the operation is denied for that table.
pub(crate) fn resolve_op(
    role_name: &str,
    table: &Table,
    op: &str,
    perm: &OpPerm,
    explicit: bool,
) -> Result<Option<OpAccess>, String> {
    if !perm.allow {
        return Ok(None);
    }
    let at = || format!("role {}, table {}", quote(role_name), quote(&table.name));

    let columns: Vec<_> = if perm.columns.is_empty() {
        table.columns.clone()
    } else {
        if explicit && let Some(c) = perm.columns.iter().find(|c| !table.has_column(c)) {
            return Err(format!("{}, {op}: column {} does not exist", at(), quote(c)));
        }
        let want: HashSet<&str> = perm.columns.iter().map(String::as_str).collect();
        let columns: Vec<_> = table.columns.iter().filter(|c| want.contains(&*c.name)).cloned().collect();
        if columns.is_empty() {
            return Ok(None); // a wildcard rule matched nothing on this table
        }
        columns
    };
    let column_set = columns.iter().map(|c| c.name.clone()).collect();
    let mut oa = OpAccess { columns, column_set, explicit, ..Default::default() };

    if op == "select" {
        resolve_filter_surface(role_name, table, perm, &mut oa)?;
        oa.subscribe = perm.subscribe;
    } else if perm.subscribe {
        return Err(format!("{}: subscribe applies to select only, not {op}", at()));
    }

    if !perm.filter.is_empty() {
        let f = Filter::compile(&perm.filter).map_err(|e| format!("{}, {op} filter: {e}", at()))?;
        if op == "insert" {
            // An insert has no existing rows to filter. Earlier versions
            // accepted insert.filter and ignored it; it is enforced as the
            // insert check instead, which is what it was meant to say.
            oa.check = Some(Arc::new(f));
            oa.check_from_filter = true;
        } else {
            oa.filter = Some(Arc::new(f));
        }
    }
    if !perm.check.is_empty() {
        if op != "insert" && op != "update" {
            return Err(format!("{}: check applies to insert and update only, not {op}", at()));
        }
        if oa.check.is_some() {
            return Err(format!("{}: insert has both filter and check; keep only check", at()));
        }
        let f = Filter::compile(&perm.check).map_err(|e| format!("{}, {op} check: {e}", at()))?;
        oa.check = Some(Arc::new(f));
    }
    Ok(Some(oa))
}

/// Applies the select-only filter-surface settings, checking that every
/// filterable column exists and is readable. Wildcard rules skip columns a
/// particular table lacks.
fn resolve_filter_surface(role_name: &str, table: &Table, perm: &OpPerm, oa: &mut OpAccess) -> Result<(), String> {
    if let Some(fc) = &perm.filterable_columns {
        let mut columns = BTreeMap::new();
        for c in &fc.names {
            if oa.column_set.contains(c.as_str()) {
                columns.insert(c.as_str().into(), fc.ops.get(c).cloned());
            } else if oa.explicit {
                let problem = if table.has_column(c) {
                    "is not readable by the role (add it to select.columns)"
                } else {
                    "does not exist"
                };
                return Err(format!(
                    "role {}, table {}, select.filterable_columns: column {} {problem}",
                    quote(role_name),
                    quote(&table.name),
                    quote(c)
                ));
            }
        }
        oa.filter_columns = Some(columns);
    }
    // An explicit empty list means "no operators", like filterable_columns: []
    // and filter_relationships: [], never "all" (that would fail open).
    oa.filter_operators = perm.filter_operators.clone();
    oa.filter_relationships = perm.filter_relationships.clone();
    Ok(())
}

/// The column presets of one permission, sorted by column name.
fn resolve_presets(
    role_name: &str,
    table: &Table,
    op: &str,
    perm: &OpPerm,
    explicit: bool,
) -> Result<Vec<Preset>, String> {
    let at = || format!("role {}, table {}, {op}", quote(role_name), quote(&table.name));
    let mut presets = Vec::new();
    for (name, value) in &perm.presets {
        let Some(column) = table.column(name) else {
            if explicit {
                return Err(format!("{}: preset column {} does not exist", at(), quote(name)));
            }
            continue;
        };
        let (claim_path, literal) = preset_source(value)
            .ok_or_else(|| format!("{}: preset {} has an invalid claim path", at(), quote(value)))?;
        presets.push(Preset { column: column.clone(), claim_path, literal });
    }
    Ok(presets)
}

/// The claim path and the literal of a preset value, one of them empty. None
/// for a malformed claim path.
fn preset_source(value: &str) -> Option<(String, Arc<str>)> {
    match preset_path(value) {
        Ok(Some(path)) => Some((path.to_owned(), "".into())),
        Ok(None) => Some((String::new(), value.into())),
        Err(()) => None,
    }
}

/// Resolves one role's grant on a native query whose result columns are
/// described by `table` (a synthetic table named after the query) and whose
/// declared arguments are `args`. A missing or disallowed permission grants
/// nothing (None). Column, filter-surface and preset names are checked like an
/// explicit table rule: an unknown name is an error.
pub fn resolve_native(
    role_name: &str,
    perm: Option<&OpPerm>,
    table: &Table,
    args: &BTreeSet<Arc<str>>,
) -> Result<Option<NativeAccess>, String> {
    let Some(perm) = perm.filter(|p| p.allow) else { return Ok(None) };
    let at = || format!("role {}, native query {}", quote(role_name), quote(&table.name));
    if !perm.check.is_empty() {
        return Err(format!("{}: check applies to table writes only", at()));
    }
    let Some(select) = resolve_op(role_name, table, "select", perm, true)? else { return Ok(None) };
    let mut presets = BTreeMap::new();
    for (name, value) in &perm.presets {
        let arg = args
            .get(name.as_str())
            .ok_or_else(|| format!("{}: preset {} is not a declared argument", at(), quote(name)))?;
        let (claim_path, literal) = preset_source(value)
            .ok_or_else(|| format!("{}: preset {} has an invalid claim path", at(), quote(value)))?;
        presets.insert(arg.clone(), ArgPreset { arg: arg.clone(), claim_path, literal });
    }
    Ok(Some(NativeAccess { select: Arc::new(select), presets }))
}
