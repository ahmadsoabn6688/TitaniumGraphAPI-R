//! Column pruning: which columns of a table a document needs.
//!
//! One projection per table and operation, whatever the number of selection
//! sites, so relationship loaders can share batches between them. Selections
//! under a false @skip/@include count as selected (over-fetched, never
//! wrong).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Weak};

use gqlgate_graphql::ast::{Definition, OperationDefinition, OperationType, Selection, SelectionSet};
use gqlgate_graphql::{ExecContext, ResolveInfo, Schema};
use parking_lot::Mutex;

use crate::runtime::{Projection, RoleView, TableInfo};

/// How many operations a role remembers the projections of.
const MAX_CACHED: usize = 512;

/// Keyed by the document's address; the weak pointer tells a reused address apart.
type ProjectionEntries = HashMap<usize, (Weak<OperationDefinition>, Arc<Selections>)>;

/// The projections of recently executed operations. A parsed document is
/// shared by every request that sends it (and every tick of a subscription),
/// so its walk is done once, not once per request. Entries do not keep the
/// document alive.
#[derive(Default)]
pub(crate) struct ProjectionCache(Mutex<ProjectionEntries>);

/// What one operation selects.
struct Selections {
    /// Object type -> the fields selected on it anywhere.
    fields: HashMap<Arc<str>, HashSet<Arc<str>>>,
    /// Object type of a table or native query -> its projection.
    done: Mutex<HashMap<Arc<str>, Arc<Projection>>>,
}

impl ProjectionCache {
    fn selections(&self, info: &ResolveInfo<'_>) -> Arc<Selections> {
        // While the weak reference exists the address is not reused, so equal
        // addresses mean the same operation.
        let key = Arc::as_ptr(info.operation) as usize;
        if let Some((_, s)) = self.0.lock().get(&key) {
            return s.clone();
        }
        let s = Arc::new(Selections { fields: collect(info), done: Mutex::default() });
        let mut cache = self.0.lock();
        if cache.len() >= MAX_CACHED {
            cache.retain(|_, (op, _)| op.strong_count() > 0);
            if cache.len() >= MAX_CACHED {
                cache.clear();
            }
        }
        cache.insert(key, (Arc::downgrade(info.operation), s.clone()));
        s
    }
}

impl RoleView {
    /// The columns of `ti` the running operation reads: the selected column
    /// fields, what the selected object fields require, and `ti.always`.
    pub fn projection(&self, _ctx: &ExecContext, info: &ResolveInfo<'_>, ti: &TableInfo) -> Arc<Projection> {
        let s = self.projections.selections(info);
        if let Some(p) = s.done.lock().get(&ti.type_name) {
            return p.clone();
        }
        let p = self.project(s.fields.get(&ti.type_name), ti);
        s.done.lock().insert(ti.type_name.clone(), p.clone());
        p
    }

    fn project(&self, selected: Option<&HashSet<Arc<str>>>, ti: &TableInfo) -> Arc<Projection> {
        let mut needed: BTreeSet<&Arc<str>> = ti.always.iter().collect();
        for f in selected.into_iter().flatten() {
            needed.extend(ti.field_to_col.get(f).map(|c| &c.name));
        }
        let object_fields = self.object_fields.get(&ti.table.name).filter(|_| !ti.native);
        let requires = object_fields
            .into_iter()
            .flatten()
            .filter(|f| selected.is_some_and(|s| s.contains(f.name.as_str())))
            .flat_map(|f| &f.requires);
        needed.extend(requires.filter_map(|c| ti.table.column(c)).map(|c| &c.name));

        let cols: Vec<_> = ti.all.cols.iter().filter(|c| needed.contains(&c.name)).cloned().collect();
        if cols.len() == ti.all.cols.len() {
            return ti.all.clone();
        }
        if cols.is_empty() {
            // Only __typename or relationships-free object fields were asked
            // for: a SELECT needs some column.
            return Projection::new(ti.all.cols.iter().take(1).cloned().collect());
        }
        Projection::new(cols)
    }
}

/// Walks the operation and every fragment of its document once.
fn collect(info: &ResolveInfo<'_>) -> HashMap<Arc<str>, HashSet<Arc<str>>> {
    let schema = info.schema;
    let mut out: HashMap<Arc<str>, HashSet<Arc<str>>> = HashMap::new();
    let root = match info.operation.operation {
        OperationType::Query => Some(schema.query_type()),
        OperationType::Mutation => schema.mutation_type(),
        OperationType::Subscription => schema.subscription_type(),
    };
    let mut stack: Vec<(&Arc<str>, &SelectionSet)> = Vec::new();
    stack.extend(root.map(|r| (&r.name, &*info.operation.selection_set)));
    // A fragment's own type condition says what it selects on, so spreads
    // need not be followed.
    for d in &info.document.definitions {
        if let Definition::Fragment(f) = d {
            stack.push((&f.type_condition.name.value, &f.selection_set));
        }
    }
    while let Some((parent, set)) = stack.pop() {
        for s in &set.selections {
            match s {
                Selection::Field(f) => {
                    record(schema, &mut out, parent, &f.name.value);
                    if let Some(sub) = &f.selection_set
                        && let Some(def) = schema.field_def(parent, &f.name.value)
                    {
                        stack.push((def.ty.base(), sub));
                    }
                }
                Selection::InlineFragment(i) => {
                    let on = i.type_condition.as_ref().map_or(parent, |t| &t.name.value);
                    stack.push((on, &i.selection_set));
                }
                Selection::FragmentSpread(_) => {}
            }
        }
    }
    out
}

fn record(schema: &Schema, out: &mut HashMap<Arc<str>, HashSet<Arc<str>>>, parent: &Arc<str>, field: &Arc<str>) {
    // A field selected on an interface or union is selected on its members.
    let members = schema.possible_types(parent);
    for t in std::iter::once(parent).chain(members) {
        match out.get_mut(t) {
            Some(fields) => {
                if !fields.contains(field) {
                    fields.insert(field.clone());
                }
            }
            None => {
                out.insert(t.clone(), HashSet::from([field.clone()]));
            }
        }
    }
}
