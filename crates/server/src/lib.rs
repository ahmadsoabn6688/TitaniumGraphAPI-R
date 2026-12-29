//! The HTTP and WebSocket front of the gateway: the per-role GraphQL schemas
//! on one path, an embedded GraphiQL for development, and `/healthz`.
//!
//! The live parts (config, per-role schemas, JWT verifier) are read through a
//! [`State`] accessor on every request, so a hot reload swaps them atomically
//! without dropping connections.

#![forbid(unsafe_code)]

mod auth;
mod http;
mod introspection;
mod limits;
mod mux;
mod request;
mod respond;
mod serve;
mod ws;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use gqlgate_auth::Verifier;
use gqlgate_config::Config;
use gqlgate_graphql::Schema;
use gqlgate_graphql::exec::{DocumentCache, ExecContextBuilder};
use gqlgate_schema::Built;
use tokio::sync::Semaphore;

pub use http::PeerAddr;

/// Caps request bodies and WebSocket messages; GraphQL documents are small.
const MAX_BODY_BYTES: usize = 1 << 20;

/// Bounds of one role's cache of parsed documents. The source text is the
/// smaller part of an entry (its AST takes a multiple of it), so the byte
/// bound is what limits the memory anonymous callers can fill.
const CACHED_DOCUMENTS: usize = 1000;
const CACHED_DOCUMENT_BYTES: usize = 1 << 20;

/// The hot-swappable serving state of one config generation.
///
/// The accessor given to [`Server::new`] must return the same `Arc` for as
/// long as the generation lives: WebSocket connections recognise a reload by
/// the pointer.
pub struct State {
    pub cfg: Arc<Config>,
    pub roles: BTreeMap<Arc<str>, RoleSchema>,
    pub verifier: Arc<Verifier>,
}

/// What serves one role.
pub struct RoleSchema {
    pub schema: Schema,
    /// Belongs to this schema: validation depends on it.
    pub documents: DocumentCache,
    /// Encoded introspection responses of this schema.
    pub(crate) introspection: introspection::ResponseCache,
    /// Whether the role may select `__schema` and `__type`
    /// (server.introspection, roles.<name>.introspection).
    pub introspectable: bool,
    /// Subscription root field to its polling interval.
    pub poll_intervals: BTreeMap<Arc<str>, Duration>,
}

impl State {
    pub fn new(cfg: Arc<Config>, built: Built, verifier: Arc<Verifier>) -> Self {
        let mut intervals = built.poll_intervals;
        let roles = built.schemas.into_iter().map(|(role, schema)| {
            let poll_intervals = intervals.remove(&role).unwrap_or_default();
            let introspectable = cfg.introspection(&role);
            let documents = DocumentCache::new(CACHED_DOCUMENTS, CACHED_DOCUMENT_BYTES);
            // "Did you mean" would show the names introspection hides.
            let documents = if introspectable { documents } else { documents.without_suggestions() };
            let introspection = Default::default();
            (role, RoleSchema { schema, documents, introspection, introspectable, poll_intervals })
        });
        let roles = roles.collect();
        Self { cfg, roles, verifier }
    }
}

/// Reads the current [`State`].
pub type CurrentState = Arc<dyn Fn() -> Arc<State> + Send + Sync>;

/// Lets the host attach its own data (the gate) to every request context.
pub type ContextExt = Arc<dyn Fn(ExecContextBuilder) -> ExecContextBuilder + Send + Sync>;

/// The gateway's HTTP handler plus its WebSocket (subscription) connections,
/// which outlive a request and so need their own [`Server::shutdown`].
pub struct Server {
    current: CurrentState,
    ext: ContextExt,
    mux: mux::Mux,
    cors: Option<http::Cors>,
    hub: Arc<ws::Hub>,
    requests: http::InFlight,
    /// One permit per open connection (server.max_connections); `None` =
    /// no limit.
    connections: Option<Arc<Semaphore>>,
}

impl Server {
    /// Routing (path, CORS) and server.max_connections are fixed from
    /// `static_cfg`; the config, schemas and verifier used per request come
    /// from `current()`, so a reload that swaps the state takes effect on the
    /// next request.
    pub fn new(static_cfg: &Config, current: CurrentState, ext: ContextExt) -> Arc<Self> {
        Self::with_timings(static_cfg, current, ext, ws::Timings::default())
    }

    fn with_timings(static_cfg: &Config, current: CurrentState, ext: ContextExt, timings: ws::Timings) -> Arc<Self> {
        let s = &static_cfg.server;
        Arc::new(Self {
            mux: mux::Mux::new(&s.path),
            cors: s.cors.enabled.then(|| http::Cors::new(&s.cors, &static_cfg.jwt.role_header)),
            hub: ws::Hub::new(&s.cors, current.clone(), timings),
            current,
            ext,
            requests: Default::default(),
            connections: usize::try_from(s.max_connections).ok().map(|n| Arc::new(Semaphore::new(n))),
        })
    }

    /// Closes every open WebSocket connection (close code 1001, going away),
    /// refuses new ones, and waits until they and their operations have
    /// ended. Connections whose client does not finish the close handshake
    /// within `timeout` are cut. True when all of them ended in time.
    pub async fn shutdown(&self, timeout: Duration) -> bool {
        self.hub.shutdown(timeout).await
    }
}
