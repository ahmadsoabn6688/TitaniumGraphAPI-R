//! The relationships of a role's tables: which foreign keys and declared
//! relationships it can follow, their field names, and which of them its
//! `where` offers.
//!
//! Phase 1 only: everything here works on the map of table views before the
//! `RoleView` is frozen.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use gqlgate_catalog::ForeignKey;
use gqlgate_config::quote;

use crate::names::graphql_name;
use crate::runtime::{RelInfo, TableInfo};

/// The role's table views by SQL name, while they are being computed.
pub(crate) type Tables = BTreeMap<Arc<str>, Arc<TableInfo>>;

/// Picks a free field name for a relationship, appending deterministic
/// suffixes when the candidate is taken.
fn rel_field_name(taken: &HashSet<Arc<str>>, candidate: String, key_cols: &[Arc<str>]) -> Arc<str> {
    if !taken.contains(candidate.as_str()) {
        return candidate.into();
    }
    let cols: Vec<String> = key_cols.iter().map(|c| graphql_name(c)).collect();
    let stem = format!("{candidate}_by_{}", cols.join("_"));
    let mut name = stem.clone();
    let mut i = 0;
    while taken.contains(name.as_str()) {
        i += 1;
        name = format!("{stem}_{i}");
    }
    name.into()
}

/// A relationship plus what is only needed while naming them.
struct Draft {
    rel: RelInfo,
    /// The columns a name suffix uses.
    name_cols: Vec<Arc<str>>,
    /// Named by the config.
    explicit: bool,
}

/// Computes `rels` and `filter_rels` of a select-able table (or a native
/// query's result) against the role's other views. `ti` may be a copy of a
/// member of `tables`; the select surfaces of `tables` (`filter_ops`,
/// `select_filter_ok`) must be final.
pub(crate) fn resolve_relations(role: &str, tables: &Tables, ti: &mut TableInfo) -> Result<(), String> {
    let mut rels = relations(role, tables, ti)?;
    resolve_filter_rels(tables, ti, &mut rels)?;
    ti.rels = rels.into_iter().map(Arc::new).collect();
    ti.filter_rels = ti.rels.iter().filter(|r| r.filterable).map(|r| (r.name.clone(), r.clone())).collect();
    Ok(())
}

/// The role-visible relationships of a select-able table, in the order (and
/// with the names) their object-type fields get: outgoing FKs first, then
/// incoming ones, then the declared relationships (by name). FK relationships
/// keep their generated names (deconflicted against the readable columns and
/// each other) unless the config names them; a name the config gives that
/// another relationship of the role already has is an error.
fn relations(role: &str, tables: &Tables, ti: &TableInfo) -> Result<Vec<RelInfo>, String> {
    let Some(sel) = &ti.access.select else { return Ok(Vec::new()) };
    let table = &ti.table;
    let mut taken: HashSet<Arc<str>> = sel.columns.iter().map(|c| ti.field_of(&c.name)).collect();
    let selectable = |name: &str| tables.get(name).is_some_and(|t| t.access.select.is_some());
    // A constraint name is unique per table only, so two tables may each have
    // an fk_x pointing at different tables.
    let fk_key = |fk: &ForeignKey| format!("{}\0{}", fk.table, fk.constraint_name);

    let mut drafts: Vec<Draft> = Vec::new();
    let mut add_fk = |fk: &Arc<ForeignKey>, outgoing: bool| {
        let (target, local_cols, target_cols) = if outgoing {
            (&fk.ref_table, &fk.columns, &fk.ref_columns)
        } else {
            (&fk.table, &fk.ref_columns, &fk.columns)
        };
        // The parent row only holds readable columns, and the join needs its
        // local values, so those must be readable for this role.
        if !selectable(target) || !ti.readable(local_cols) {
            return;
        }
        let candidate = match fk.columns.as_slice() {
            // author_id -> author
            [col] if outgoing => match col.strip_suffix("_id") {
                Some(stem) if !stem.is_empty() => graphql_name(stem),
                _ => graphql_name(target),
            },
            _ => graphql_name(target),
        };
        let name = rel_field_name(&taken, candidate, &fk.columns);
        taken.insert(name.clone());
        let cols = fk.columns.join(", ");
        let mut rel = RelInfo {
            name,
            key: fk_key(fk),
            fk: Some(fk.clone()),
            outgoing,
            target: target.clone(),
            local_cols: local_cols.clone(),
            target_cols: target_cols.clone(),
            unenforced: false,
            description: if outgoing {
                format!("Row of {target} referenced by {cols}")
            } else {
                format!("Rows of {target} whose {cols} reference this row")
            },
            deprecated: String::new(),
            filterable: false,
            agg_name: Arc::default(),
        };
        let named = ti.model.fk_name(fk, outgoing);
        if let Some(n) = named {
            rel.name = n.name.clone();
            if !n.description.is_empty() {
                rel.description = n.description.clone();
            }
            rel.deprecated = n.deprecated.clone();
        }
        drafts.push(Draft { rel, name_cols: fk.columns.clone(), explicit: named.is_some() });
    };
    table.foreign_keys.iter().for_each(|fk| add_fk(fk, true));
    table.incoming_fks.iter().for_each(|fk| add_fk(fk, false));

    for d in &ti.model.declared {
        if !selectable(&d.target) || !ti.readable(&d.local_cols) {
            continue;
        }
        let description = if d.description.is_empty() {
            format!(
                "{} of {} whose {} match this row's {}",
                if d.object { "Row" } else { "Rows" },
                d.target,
                d.target_cols.join(", "),
                d.local_cols.join(", ")
            )
        } else {
            d.description.clone()
        };
        // A native query may share a table's name.
        let scope = if ti.native { "native" } else { "cfg" };
        let rel = RelInfo {
            name: d.name.clone(),
            key: format!("\0{scope}:{}.{}", table.name, d.name),
            fk: None,
            outgoing: d.object,
            target: d.target.clone(),
            local_cols: d.local_cols.clone(),
            target_cols: d.target_cols.clone(),
            unenforced: d.unenforced,
            description,
            deprecated: d.deprecated.clone(),
            filterable: false,
            agg_name: Arc::default(),
        };
        drafts.push(Draft { rel, name_cols: d.local_cols.clone(), explicit: true });
    }

    check_explicit_names(role, table.name.as_ref(), &drafts)?;

    // Array relationships also get <rel>_aggregate. Those names are assigned
    // only after every relationship is named, so adding them never renames an
    // existing relationship field; they are deconflicted against the columns,
    // the relationships and each other.
    taken.extend(drafts.iter().map(|d| d.rel.name.clone()));
    let finish = |mut d: Draft| {
        if !d.rel.outgoing {
            d.rel.agg_name = rel_field_name(&taken, format!("{}_aggregate", d.rel.name), &d.name_cols);
            taken.insert(d.rel.agg_name.clone());
        }
        d.rel
    };
    Ok(drafts.into_iter().map(finish).collect())
}

/// Rejects a name the config gives that another relationship already has.
fn check_explicit_names(role: &str, table: &str, drafts: &[Draft]) -> Result<(), String> {
    // Relationship name -> what owns it.
    let mut owners: HashMap<&str, String> = HashMap::new();
    for d in drafts.iter().filter(|d| !d.explicit) {
        let constraint = d.rel.fk.as_ref().map(|fk| &*fk.constraint_name).unwrap_or_default();
        owners.insert(&d.rel.name, format!("the foreign-key relationship {constraint}"));
    }
    // Every foreign key the config names comes before the declared ones.
    for d in drafts.iter().filter(|d| d.explicit) {
        let name = &*d.rel.name;
        if let Some(other) = owners.get(name) {
            return Err(format!(
                "table {}: relationship name {} from tables.{table}.relationships is already used by {other} for role \
                 {}; choose another name (or name that relationship with foreign_key:)",
                quote(table),
                quote(name),
                quote(role)
            ));
        }
        owners.insert(name, format!("tables.{table}.relationships.{name}"));
    }
    Ok(())
}

/// Decides which relationships appear in the table's bool_exp: the role must
/// be able to select the target, the relationship must pass
/// select.filter_relationships, every local join column must be filterable
/// with _eq (a relationship filter is an equality filter on them: `author:
/// {id: {_eq: 2}}` is `author_id = 2`), and the target's select row filter
/// must have been verified to resolve against its own table (see
/// `filter::validate_role_filter`) so it cannot bind to the outer query's
/// columns.
fn resolve_filter_rels(tables: &Tables, ti: &TableInfo, rels: &mut [RelInfo]) -> Result<(), String> {
    let Some(sel) = &ti.access.select else { return Ok(()) };
    let tn = &ti.table.name;
    let where_ = format!("table {}, select.filter_relationships:", quote(tn));
    if let Some(list) = &sel.filter_relationships {
        let unknown = list.iter().find(|n| !rels.iter().any(|r| *r.name == ***n));
        if let Some(n) = unknown.filter(|_| sel.explicit) {
            return Err(format!("{where_} {} is not a relationship of {tn} visible to this role", quote(n)));
        }
    }
    for r in rels {
        let listed = sel.filter_relationships.as_ref().map(|l| l.iter().any(|n| **n == *r.name));
        if listed == Some(false) || matches!(&*r.name, "_and" | "_or" | "_not") {
            continue;
        }
        if let Some(col) = r.local_cols.iter().find(|c| !ti.op_allowed(c, "_eq")) {
            // Naming the relationship explicitly while hiding its join column
            // is a contradiction worth failing on; under the default (every
            // relationship) it is just withheld.
            if listed.is_some() && sel.explicit {
                return Err(format!(
                    "{where_} {} filters on join column {}, which is not filterable with _eq for this role (add it to \
                     filterable_columns, or drop the relationship)",
                    quote(&r.name),
                    quote(col)
                ));
            }
            continue;
        }
        // The target's own filter; a self-reference finds the final state in
        // the map too.
        r.filterable = tables
            .get(&r.target)
            .is_some_and(|t| t.select_filter_ok || t.access.select.as_ref().is_some_and(|s| s.filter.is_none()));
    }
    Ok(())
}

/// Per table, the target columns of every relationship that ends there.
/// Together with a table's own keys and local join columns they are what
/// every projection of it must read (see [`always_columns`]).
pub(crate) fn incoming_join_columns<'a>(
    views: impl IntoIterator<Item = &'a TableInfo>,
) -> BTreeMap<Arc<str>, BTreeSet<Arc<str>>> {
    let mut out: BTreeMap<Arc<str>, BTreeSet<Arc<str>>> = BTreeMap::new();
    for r in views.into_iter().flat_map(|v| &v.rels) {
        out.entry(r.target.clone()).or_default().extend(r.target_cols.iter().cloned());
    }
    out
}

/// The readable columns every projection of `ti` keeps: its keys and the join
/// columns of all relationships that start or end at it. Loaders group rows
/// by them, cursors and mutation results are built from them.
pub(crate) fn always_columns(ti: &TableInfo, incoming: Option<&BTreeSet<Arc<str>>>) -> BTreeSet<Arc<str>> {
    let keys = ti.table.primary_key.iter().chain(&ti.model.read_key);
    let local = ti.rels.iter().flat_map(|r| &r.local_cols);
    keys.chain(local)
        .chain(incoming.into_iter().flatten())
        .filter(|c| ti.readable(std::slice::from_ref(*c)))
        .cloned()
        .collect()
}
