//! Turns a catalog plus resolved RBAC rules into executable GraphQL schemas,
//! one per role, so introspection (and GraphiQL) only ever shows what the
//! role may touch.

mod aggregate;
mod builder;
mod cursor;
mod errors;
mod filter;
mod hooks;
mod jsontyped;
mod limits;
mod loader;
mod model;
mod mutate;
mod mutation_fields;
mod names;
mod native;
mod objectfield;
mod projection;
mod read;
mod relations;
mod runtime;
mod scalars;
mod sql;
mod subscription;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod testutil;
mod vector;

pub use builder::{Built, Options, build};
pub use errors::*;
pub use hooks::{
    BatchObjectFieldFn, CustomField, Hooks, MutationEvent, MutationHook, MutationOp, ObjectField, ObjectFieldParams,
    ObjectFieldResolver, Operation, RowObjectFieldFn, hook_fn,
};
pub use limits::ResponseTracker;
pub use objectfield::validate_object_fields;
