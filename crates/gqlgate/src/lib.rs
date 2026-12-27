//! GQL Gate generates a role-aware GraphQL API (with GraphiQL in dev) from
//! the tables of one TiDB/MySQL schema, driven entirely by a YAML config that
//! defines the JWT verification rules and per-role RBAC.
//!
//! As a standalone server:
//!
//! ```no_run
//! # async fn f() -> Result<(), gqlgate::GateError> {
//! let ctrl_c = async { _ = tokio::signal::ctrl_c().await };
//! gqlgate::run("gqlgate.yaml".as_ref(), gqlgate::Registry::default(), ctrl_c).await
//! # }
//! ```
//!
//! Or embedded into an existing application (next to your own signup or
//! token-issuing endpoints): [`Gate::open`], then hand requests to
//! [`Gate::server`]'s `handle`, or a listener to [`Gate::serve`].

#![forbid(unsafe_code)]

mod error;
mod gate;
mod hooks;
mod logging;
mod lookup;
mod register;

pub use error::GateError;
pub use gate::{Gate, GateOptions, run};
pub use logging::init_logging;
pub use register::Registry;

// The layers below, for embedding applications and tools.
pub use gqlgate_auth as auth;
pub use gqlgate_config as config;
pub use gqlgate_db as db;
pub use gqlgate_graphql as graphql;
pub use gqlgate_schema as schema;
pub use gqlgate_server as server;

/// Everything a file in `hooks/` usually needs: `use gqlgate::prelude::*;`.
pub mod prelude {
    pub use std::sync::Arc;

    pub use async_trait::async_trait;
    pub use gqlgate_auth::RoleResolver;
    pub use gqlgate_db::{Db, DbError, Rows, Tx};
    pub use gqlgate_graphql::{
        Args, EnumDef, EnumValueDef, ExecContext, FieldDef, FieldError, FieldResult, Fields, InputObjectDef,
        InputValueDef, Map, ObjectDef, ResolveParams, Resolved, Resolver, Row, TypeDef, TypeRef, Value,
    };
    pub use gqlgate_schema::{
        CustomField, MutationEvent, MutationHook, MutationOp, ObjectField, ObjectFieldParams, ObjectFieldResolver,
        Operation, hook_fn,
    };

    pub use crate::{Gate, Registry};
}
