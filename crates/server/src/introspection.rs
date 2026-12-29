//! Finished responses of introspection queries, per role schema.
//!
//! An operation that selects nothing but `__schema`, `__type` and
//! `__typename` at its root answers the same for every caller of the role
//! until the schema changes, yet it is the most expensive query a client
//! usually sends (GraphiQL and code generators send it again and again). Its
//! encoded response is kept with the role's schema, so a reload, which builds
//! new schemas, drops it.

use std::collections::HashSet;
use std::sync::Arc;

use gqlgate_graphql::ast::{Definition, Document, OperationType, Selection, SelectionSet};
use gqlgate_graphql::exec::to_json_string;
use gqlgate_graphql::{Map, Value};
use parking_lot::Mutex;

/// Bounds of one role's cache. Introspection documents are few per client
/// (one or two per tool), and a response is the size of the schema.
const MAX_ENTRIES: usize = 32;
const MAX_BYTES: usize = 16 << 20;

/// What makes two requests the same introspection: the document (the
/// document cache hands out one per query text; holding it keeps its address
/// from being reused), the operation and the variables (`__type(name: $t)`,
/// `@include(if: $x)`).
#[derive(Clone)]
pub(crate) struct Key {
    document: Arc<Document>,
    operation: Box<str>,
    variables: Box<str>,
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.document, &other.document)
            && self.operation == other.operation
            && self.variables == other.variables
    }
}

impl Key {
    /// The key of a request whose operation only introspects; None otherwise.
    pub(crate) fn of(document: &Arc<Document>, operation: &str, variables: &Map) -> Option<Self> {
        introspection_only(document, operation).then(|| Key {
            document: document.clone(),
            operation: operation.into(),
            variables: to_json_string(&Value::map(variables.clone())).into(),
        })
    }
}

#[derive(Default)]
pub(crate) struct ResponseCache {
    /// Oldest first; a handful of entries, so a scan is the fastest lookup.
    entries: Mutex<Vec<(Key, Arc<[u8]>)>>,
}

impl ResponseCache {
    pub(crate) fn get(&self, key: &Key) -> Option<Arc<[u8]>> {
        self.entries.lock().iter().find(|(k, _)| k == key).map(|(_, body)| body.clone())
    }

    pub(crate) fn put(&self, key: Key, body: &[u8]) {
        if body.len() > MAX_BYTES / 4 {
            return;
        }
        let mut entries = self.entries.lock();
        if entries.iter().any(|(k, _)| *k == key) {
            return;
        }
        entries.push((key, body.into()));
        let mut bytes: usize = entries.iter().map(|(_, b)| b.len()).sum();
        while entries.len() > MAX_ENTRIES || bytes > MAX_BYTES {
            bytes -= entries.remove(0).1.len();
        }
    }
}

/// Whether the operation that runs is a query whose root fields, fragments
/// included, are all introspection fields. An operation the name does not
/// pick out is not (execution reports that, and errors are not cached).
fn introspection_only(document: &Document, operation: &str) -> bool {
    let mut operations = document.definitions.iter().filter_map(|d| match d {
        Definition::Operation(op) => Some(op),
        _ => None,
    });
    let op = if operation.is_empty() {
        match (operations.next(), operations.next()) {
            (Some(op), None) => op,
            _ => return false,
        }
    } else {
        match operations.find(|op| op.name.as_ref().is_some_and(|n| &*n.value == operation)) {
            Some(op) => op,
            None => return false,
        }
    };
    op.operation == OperationType::Query && only_introspection(document, &op.selection_set, &mut HashSet::new())
}

/// Whether any selection of the document, in any operation or fragment, is
/// `__schema` or `__type` (`__typename` reveals no more than a response
/// does anyway).
pub(crate) fn selects_schema(document: &Document) -> bool {
    let mut sets: Vec<&SelectionSet> = document
        .definitions
        .iter()
        .filter_map(|d| match d {
            Definition::Operation(op) => Some(&*op.selection_set),
            Definition::Fragment(f) => Some(&*f.selection_set),
            Definition::TypeSystem { .. } => None,
        })
        .collect();
    while let Some(set) = sets.pop() {
        for s in &set.selections {
            match s {
                Selection::Field(f) if matches!(&*f.name.value, "__schema" | "__type") => return true,
                Selection::Field(f) => sets.extend(f.selection_set.as_deref()),
                Selection::InlineFragment(f) => sets.push(&f.selection_set),
                Selection::FragmentSpread(_) => {}
            }
        }
    }
    false
}

fn only_introspection<'d>(document: &'d Document, set: &'d SelectionSet, seen: &mut HashSet<&'d str>) -> bool {
    set.selections.iter().all(|s| match s {
        Selection::Field(f) => matches!(&*f.name.value, "__schema" | "__type" | "__typename"),
        Selection::InlineFragment(f) => only_introspection(document, &f.selection_set, seen),
        Selection::FragmentSpread(spread) => {
            let name = &*spread.name.value;
            if !seen.insert(name) {
                return true;
            }
            document.definitions.iter().any(|d| match d {
                Definition::Fragment(f) if &*f.name.value == name => {
                    only_introspection(document, &f.selection_set, seen)
                }
                _ => false,
            })
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(query: &str, operation: &str) -> Option<Key> {
        Key::of(&Arc::new(gqlgate_graphql::parse(query).unwrap()), operation, &Map::new())
    }

    #[test]
    fn only_pure_introspection_is_cached() {
        for (query, operation) in [
            ("{ __schema { types { name } } }", ""),
            ("query Q { __type(name: \"posts\") { name } __typename }", "Q"),
            ("query A { posts { id } } query B { __schema { queryType { name } } }", "B"),
            ("{ ...F ... on Query { __typename } } fragment F on Query { __schema { types { name } } }", ""),
            ("{ ...F } fragment F on Query { ...F2 } fragment F2 on Query { __typename }", ""),
        ] {
            assert!(key(query, operation).is_some(), "{query}");
        }
        for (query, operation) in [
            ("{ __schema { types { name } } posts { id } }", ""),
            ("{ ...F } fragment F on Query { __typename posts { id } }", ""),
            ("query A { __typename } query B { __typename }", ""),
            ("query A { __typename }", "Missing"),
            ("mutation { __typename }", ""),
            ("subscription { __typename }", ""),
        ] {
            assert!(key(query, operation).is_none(), "{query}");
        }
    }

    #[test]
    fn finds_schema_selections_anywhere() {
        let selects = |q: &str| selects_schema(&gqlgate_graphql::parse(q).unwrap());
        for q in [
            "{ __schema { types { name } } }",
            "{ posts { __type(name: \"x\") { name } } }",
            "query A { __typename } query B { a { ... on T { b { __schema { queryType { name } } } } } }",
            "{ ...F } fragment F on Query { x { __type(name: \"y\") { name } } }",
            "fragment Unused on Query { __schema { types { name } } } { a }",
        ] {
            assert!(selects(q), "{q}");
        }
        for q in ["{ __typename a { __typename } }", "{ a { __schemas b: __types } }", "{ ...F } fragment F on Q { a }"]
        {
            assert!(!selects(q), "{q}");
        }
    }

    #[test]
    fn entries_are_found_by_document_operation_and_variables() {
        let doc = Arc::new(gqlgate_graphql::parse("query($t: String!) { __type(name: $t) { name } }").unwrap());
        let vars = |t: &str| Map::from([("t".into(), t.into())]);
        let cache = ResponseCache::default();
        let a = Key::of(&doc, "", &vars("posts")).unwrap();
        cache.put(a.clone(), b"posts");
        assert_eq!(cache.get(&a).as_deref(), Some(&b"posts"[..]));
        assert!(cache.get(&Key::of(&doc, "", &vars("users")).unwrap()).is_none(), "other variables");
        let same_text = Arc::new(gqlgate_graphql::parse("query($t: String!) { __type(name: $t) { name } }").unwrap());
        assert!(cache.get(&Key::of(&same_text, "", &vars("posts")).unwrap()).is_none(), "another document");
        for i in 0..MAX_ENTRIES + 5 {
            cache.put(Key::of(&doc, "", &vars(&i.to_string())).unwrap(), b"x");
        }
        assert_eq!(cache.entries.lock().len(), MAX_ENTRIES);
        assert!(cache.get(&a).is_none(), "the oldest goes first");
    }
}
