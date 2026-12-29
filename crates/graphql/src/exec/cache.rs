//! A cache of parsed and validated documents.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::RwLock;

use crate::ast::Document;
use crate::error::GqlError;
use crate::schema::Schema;

/// Remembers the documents that passed validation, least recently used out
/// first. Validation depends on the schema, so a cache belongs to one role's
/// schema of one configuration generation.
///
/// A hit takes a read lock and one atomic store, so concurrent requests do
/// not queue up; an insertion that exceeds a bound drops the oldest entries
/// down to 7/8 of it.
pub struct DocumentCache {
    max_entries: usize,
    max_bytes: usize,
    /// Whether validation errors suggest similar names.
    suggest: bool,
    clock: AtomicU64,
    inner: RwLock<Inner>,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<Arc<str>, Entry>,
    /// The total length of the keys.
    bytes: usize,
}

struct Entry {
    document: Arc<Document>,
    used: AtomicU64,
}

impl DocumentCache {
    /// `max_bytes` bounds the total source text. Either bound at 0 turns the
    /// cache off.
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self { max_entries, max_bytes, suggest: true, clock: AtomicU64::new(0), inner: Default::default() }
    }

    /// Leaves "Did you mean ...?" out of validation errors, which would show
    /// the names of a schema that is not to be introspected.
    pub fn without_suggestions(mut self) -> Self {
        self.suggest = false;
        self
    }

    pub fn len(&self) -> usize {
        self.inner.read().entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The cached document, or `query` parsed and validated against `schema`
    /// (always the same one for one cache). Failures are not cached.
    pub fn get_or_prepare(&self, schema: &Schema, query: &str) -> Result<Arc<Document>, Vec<GqlError>> {
        if let Some(e) = self.inner.read().entries.get(query) {
            e.used.store(self.tick(), Ordering::Relaxed);
            return Ok(e.document.clone());
        }
        let document = Arc::new(crate::parse(query).map_err(|e| vec![e])?);
        let errors = crate::validation::validate_with(schema, &document, self.suggest);
        if !errors.is_empty() {
            return Err(errors);
        }
        self.insert(query, document.clone());
        Ok(document)
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }

    fn insert(&self, query: &str, document: Arc<Document>) {
        // One huge document must not push everything else out.
        if self.max_entries == 0 || query.len() > self.max_bytes / 4 {
            return;
        }
        let entry = Entry { document, used: AtomicU64::new(self.tick()) };
        // Freed after the lock is released.
        let mut dropped = Vec::new();
        let mut inner = self.inner.write();
        if inner.entries.insert(query.into(), entry).is_none() {
            inner.bytes += query.len();
        }
        if inner.entries.len() > self.max_entries || inner.bytes > self.max_bytes {
            let (entries, bytes) = (self.max_entries.div_ceil(8) * 7, self.max_bytes / 8 * 7);
            let entries = entries.clamp(1, self.max_entries);
            let mut by_age: Vec<(u64, Arc<str>)> =
                inner.entries.iter().map(|(k, e)| (e.used.load(Ordering::Relaxed), k.clone())).collect();
            by_age.sort_unstable();
            for (_, key) in by_age {
                if inner.entries.len() <= entries && inner.bytes <= bytes {
                    break;
                }
                inner.bytes -= key.len();
                dropped.extend(inner.entries.remove(&key));
            }
        }
        drop(inner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::*;

    fn schema() -> Schema {
        let mut def = SchemaDef { query: "Query".into(), ..Default::default() };
        let f = FieldDef::key(TypeRef::named("Int"), "a");
        def.add(TypeDef::Object(ObjectDef {
            name: "Query".into(),
            fields: Fields::from_iter([("a".into(), f)]),
            ..Default::default()
        }));
        Schema::new(def).unwrap()
    }

    #[test]
    fn hits_share_the_document_and_failures_are_not_cached() {
        let (s, c) = (schema(), DocumentCache::new(8, 1000));
        let a = c.get_or_prepare(&s, "{ a }").unwrap();
        assert!(Arc::ptr_eq(&a, &c.get_or_prepare(&s, "{ a }").unwrap()));
        assert!(c.get_or_prepare(&s, "{ b }").is_err());
        assert!(c.get_or_prepare(&s, "{").is_err());
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn suggestions_can_be_left_out() {
        let s = schema();
        let message = |c: DocumentCache| c.get_or_prepare(&s, "{ aa(x: 1) }").unwrap_err()[0].message.clone();
        assert_eq!(
            message(DocumentCache::new(8, 1000)),
            r#"Cannot query field "aa" on type "Query". Did you mean "a"?"#
        );
        assert_eq!(
            message(DocumentCache::new(8, 1000).without_suggestions()),
            r#"Cannot query field "aa" on type "Query"."#
        );
    }

    #[test]
    fn evicts_the_least_recently_used() {
        let (s, c) = (schema(), DocumentCache::new(8, 1000));
        let q = |i: usize| format!("query q{i} {{ a }}");
        for i in 0..8 {
            c.get_or_prepare(&s, &q(i)).unwrap();
        }
        let first = c.get_or_prepare(&s, &q(0)).unwrap();
        c.get_or_prepare(&s, &q(8)).unwrap();
        assert_eq!(c.len(), 7);
        assert!(Arc::ptr_eq(&first, &c.get_or_prepare(&s, &q(0)).unwrap()));
        assert_eq!(c.len(), 7, "q0 was still there");
        c.get_or_prepare(&s, &q(1)).unwrap();
        assert_eq!(c.len(), 8, "q1 was not");
    }

    #[test]
    fn is_bounded_by_source_bytes() {
        let (s, c) = (schema(), DocumentCache::new(1000, 400));
        for i in 0..50 {
            c.get_or_prepare(&s, &format!("query q{i} {{ a }} {}", " ".repeat(60))).unwrap();
            assert!(c.inner.read().bytes <= 400);
        }
        let total: usize = c.inner.read().entries.keys().map(|k| k.len()).sum();
        assert_eq!(total, c.inner.read().bytes);
        assert!(!c.is_empty());
        let n = c.len();
        c.get_or_prepare(&s, &format!("{{ a }} {}", " ".repeat(200))).unwrap();
        assert_eq!(c.len(), n, "too big to cache");
        let off = DocumentCache::new(0, 400);
        off.get_or_prepare(&s, "{ a }").unwrap();
        assert!(off.is_empty());
    }
}
