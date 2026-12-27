//! The per-request context resolvers see.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

type AnyMap = HashMap<TypeId, Arc<dyn Any + Send + Sync>>;

/// Request-wide data (the caller's identity, response accounting, the
/// gateway handle) plus a *scope*: state shared by the resolvers that may
/// batch together, i.e. the whole query, or ONE root field of a mutation
/// (every mutation root field reads its results before the next one runs, so
/// loaders must not be shared across them).
#[derive(Clone)]
pub struct ExecContext {
    data: Arc<AnyMap>,
    scope: Arc<Mutex<AnyMap>>,
    io: Arc<Semaphore>,
}

#[derive(Default)]
pub struct ExecContextBuilder {
    data: AnyMap,
    parallelism: Option<usize>,
}

impl ExecContextBuilder {
    /// Attaches request data, retrievable with [`ExecContext::data`].
    pub fn data<T: Any + Send + Sync>(mut self, v: Arc<T>) -> Self {
        self.data.insert(TypeId::of::<T>(), v);
        self
    }
    /// How many database operations of the request may run at once: root
    /// fields of a query, and the batches below them (min 1).
    pub fn parallelism(mut self, n: usize) -> Self {
        self.parallelism = Some(n);
        self
    }
    pub fn build(self) -> ExecContext {
        ExecContext {
            data: Arc::new(self.data),
            scope: Default::default(),
            io: Arc::new(Semaphore::new(self.parallelism.unwrap_or(1).max(1))),
        }
    }
}

impl ExecContext {
    pub fn builder() -> ExecContextBuilder {
        ExecContextBuilder::default()
    }

    pub fn data<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.data.get(&TypeId::of::<T>())?.clone().downcast().ok()
    }

    /// The current scope's `T`, created on first use.
    pub fn scoped<T: Any + Send + Sync + Default>(&self) -> Arc<T> {
        let mut scope = self.scope.lock();
        let v = scope.entry(TypeId::of::<T>()).or_insert_with(|| Arc::new(T::default()));
        v.clone().downcast().expect("keyed by type id")
    }

    /// The same request with a fresh scope.
    pub fn new_scope(&self) -> Self {
        Self { data: self.data.clone(), scope: Default::default(), io: self.io.clone() }
    }

    /// Waits for one of the request's I/O slots; hold the permit while a
    /// batch runs. The executor already holds one around every root field's
    /// future, so code running directly in a root resolver must NOT take
    /// another (with a parallelism of 1 it would wait for itself).
    pub async fn io_permit(&self) -> OwnedSemaphorePermit {
        self.io.clone().acquire_owned().await.expect("never closed")
    }
}
