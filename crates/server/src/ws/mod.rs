//! GraphQL over WebSocket: the graphql-transport-ws protocol (the one the
//! graphql-ws client library speaks; the legacy subscriptions-transport-ws
//! "graphql-ws" subprotocol is not supported) on the GraphQL path.
//!
//! ```text
//! client                         server
//! connection_init {payload} -->  verify the token in the payload -> role
//!                           <--  connection_ack            (or close 4403)
//! subscribe {id, payload}   -->  validate against the role's schema
//!                           <--  next {id, payload}        (each changed result)
//!                           <--  error {id, payload}       (invalid operation)
//! complete {id}             -->  stop that operation
//! ping / pong               <->  answered / ignored
//! ```
//!
//! A subscription operation is a live query: it is re-executed every polling
//! interval with a fresh request context and pushed only when the encoded
//! result differs from the last one sent (SHA-256 of the JSON). Query and
//! mutation operations run once (next + complete).
//!
//! Authentication comes from the connection_init payload (browsers cannot
//! set headers on a WebSocket) as `{"Authorization": "Bearer <jwt>"}` or
//! `{"headers": {"Authorization": ..}}`, plus the role header the same way;
//! the upgrade request's own headers are the fallback for non-browser
//! clients. The socket is closed with 4401 when the token expires and with
//! 4403 when a periodic re-check (reauth_interval_seconds) no longer accepts
//! the caller: the token stops verifying, the role lookup fails or yields
//! another role, or the role is gone after a reload.
//!
//! Limits: a socket counts towards max_pending_connections from the upgrade
//! until connection_init succeeds, and from then on towards max_connections
//! and its caller's max_connections_per_identity, so unauthenticated sockets
//! cannot crowd out authenticated ones. A role with no Subscription root is
//! refused at connection_init. Every execution (a poll, or a query or
//! mutation sent over a socket) and every re-check's role lookup takes a
//! slot of max_concurrent_polls (granted in arrival order), so live queries
//! cannot take every pooled connection from HTTP requests.
//!
//! Hot reload: every poll re-reads the serving state. When it changed, the
//! connection re-authenticates against the new verifier, and each operation
//! is re-validated against its role's new schema before it runs again (an
//! operation the new schema rejects ends with an error message; its interval
//! follows the new config). A subscription never keeps running on
//! permissions a reload has withdrawn.

mod conn;
mod limiter;
mod op;
mod prepare;
mod protocol;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use gqlgate_config::Subscriptions;
use gqlgate_graphql::gofmt::quote;
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::upgrade::OnUpgrade;
use hyper::{Request, StatusCode, Version};
use parking_lot::Mutex;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_util::task::TaskTracker;

use self::conn::Conn;
use self::limiter::Limiter;
use crate::http::{Origins, Reply, first, json_error, plain_error, status};
use crate::{CurrentState, Server};

const SUBPROTOCOL: &str = "graphql-transport-ws";

/// The limits that are not configurable, as values so tests can shorten them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Timings {
    /// Bounds one message write to a slow client.
    pub write: Duration,
    /// Bounds one (re-)authentication (role lookups).
    pub auth: Duration,
    /// How long past a due re-check transient failures (a role lookup timing
    /// out, no slot for it) are retried before the connection is closed with
    /// 4403 after all.
    pub reauth_grace: Duration,
    /// How often an open socket checks that a reload has not turned
    /// server.subscriptions.enabled off.
    pub enabled_check: Duration,
    /// Bounds sending the close frame, and then waiting for the client's.
    pub close: Duration,
    /// How long shutdown waits, after cutting the connections whose close
    /// handshake overran, for their operations to stop.
    pub shutdown_grace: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            write: Duration::from_secs(10),
            auth: Duration::from_secs(10),
            reauth_grace: Duration::from_secs(60),
            enabled_check: Duration::from_secs(1),
            close: Duration::from_secs(5),
            shutdown_grace: Duration::from_secs(3),
        }
    }
}

/// Owns the open WebSocket connections of one [`Server`].
pub(crate) struct Hub {
    /// The browser origins allowed besides the gateway's own; `None` when
    /// CORS is off.
    origins: Option<Origins>,
    inner: Mutex<HubState>,
    tasks: TaskTracker,
    /// max_concurrent_polls
    pub polls: Arc<Limiter>,
    pub timings: Timings,
}

#[derive(Default)]
struct HubState {
    conns: HashMap<u64, Weak<Conn>>,
    next_id: u64,
    /// Sockets not (yet) past connection_init, upgrades in progress included.
    pending: usize,
    /// Sockets past connection_init.
    active: usize,
    callers: HashMap<Arc<str>, Usage>,
    closing: bool,
}

/// What one caller (see [`protocol::identity_key`]) holds open.
#[derive(Default)]
struct Usage {
    /// Initialised sockets.
    conns: usize,
    /// Running operations over all of them.
    ops: usize,
}

/// `max` from the config: 0 or less = unlimited.
fn reached(n: usize, max: i64) -> bool {
    usize::try_from(max).is_ok_and(|max| max > 0 && n >= max)
}

/// Why no further socket is let in.
enum Full {
    Closing,
    Pending,
}

/// Why an authenticated connection is turned away: close code and reason.
type TurnedAway = (u16, &'static str);

impl Hub {
    pub fn new(cors: &gqlgate_config::Cors, current: CurrentState, timings: Timings) -> Arc<Self> {
        let limit = move || current().cfg.server.subscriptions.max_concurrent_polls;
        Arc::new(Self {
            origins: cors.enabled.then(|| Origins::new(cors)),
            inner: Mutex::default(),
            tasks: TaskTracker::new(),
            polls: Limiter::new(limit),
            timings,
        })
    }

    /// Whether an upgrade request's Origin may connect: no Origin (a
    /// non-browser client), an allowed origin, or the same host as the
    /// request (the gateway's own pages).
    fn allows_origin(&self, headers: &HeaderMap, host: &str) -> bool {
        let Some(origin) = first(headers, header::ORIGIN).filter(|o| !o.is_empty()) else { return true };
        self.origins.as_ref().is_some_and(|o| o.contains(origin))
            || origin.to_str().ok().and_then(protocol::origin_host).is_some_and(|h| h.eq_ignore_ascii_case(host))
    }

    fn reserve_socket(self: &Arc<Self>, max_pending: i64) -> Result<Slot, Full> {
        let mut h = self.inner.lock();
        if h.closing {
            return Err(Full::Closing);
        }
        if reached(h.pending, max_pending) {
            return Err(Full::Pending);
        }
        h.pending += 1;
        h.next_id += 1;
        Ok(Slot { hub: self.clone(), id: h.next_id, caller: OnceLock::new() })
    }

    /// Makes an upgraded connection known to shutdown.
    fn register(&self, conn: &Arc<Conn>) {
        let mut h = self.inner.lock();
        h.conns.insert(conn.slot.id, Arc::downgrade(conn));
        if h.closing {
            conn.close_with(protocol::GOING_AWAY, protocol::SHUTTING_DOWN);
        }
    }

    /// Moves an authenticated connection from the pending count to the
    /// initialised ones, unless that would exceed max_connections or its
    /// caller's max_connections_per_identity.
    fn admit(&self, slot: &Slot, caller: Arc<str>, sc: &Subscriptions) -> Result<(), TurnedAway> {
        let mut h = self.inner.lock();
        if h.closing {
            return Err((protocol::GOING_AWAY, protocol::SHUTTING_DOWN));
        }
        if reached(h.active, sc.max_connections) {
            return Err((
                protocol::TRY_AGAIN_LATER,
                "too many WebSocket connections (server.subscriptions.max_connections)",
            ));
        }
        if reached(h.callers.get(&caller).map_or(0, |u| u.conns), sc.max_connections_per_identity) {
            return Err((
                protocol::TRY_AGAIN_LATER,
                "too many WebSocket connections for this caller (server.subscriptions.max_connections_per_identity)",
            ));
        }
        if slot.caller.set(caller.clone()).is_ok() {
            h.callers.entry(caller).or_default().conns += 1;
            h.pending -= 1;
            h.active += 1;
        }
        Ok(())
    }

    /// Counts one more running operation for a caller unless that exceeds
    /// `max`.
    fn reserve_op(&self, caller: &Arc<str>, max: i64) -> bool {
        let mut h = self.inner.lock();
        let u = h.callers.entry(caller.clone()).or_default();
        if reached(u.ops, max) {
            return false;
        }
        u.ops += 1;
        true
    }

    fn release_op(&self, caller: &Arc<str>) {
        self.inner.lock().release(caller, |u| u.ops -= 1);
    }

    pub async fn shutdown(&self, timeout: Duration) -> bool {
        let conns: Vec<_> = {
            let mut h = self.inner.lock();
            h.closing = true;
            h.conns.values().filter_map(Weak::upgrade).collect()
        };
        for c in &conns {
            c.close_with(protocol::GOING_AWAY, protocol::SHUTTING_DOWN);
        }
        drop(conns);
        self.tasks.close();
        if tokio::time::timeout(timeout, self.tasks.wait()).await.is_ok() {
            return true;
        }
        // The close handshakes did not finish in time (clients that do not
        // read): cut the sockets. Wait (briefly) for the connections and
        // their operations to end, so the caller can release the database
        // pool without executions still running on it.
        let conns: Vec<_> = self.inner.lock().conns.values().filter_map(Weak::upgrade).collect();
        for c in &conns {
            c.cut();
        }
        drop(conns);
        let _ = tokio::time::timeout(self.timings.shutdown_grace, self.tasks.wait()).await;
        false
    }

    #[cfg(test)]
    pub fn connections(&self) -> Vec<Arc<Conn>> {
        self.inner.lock().conns.values().filter_map(Weak::upgrade).collect()
    }

    /// (pending, active, callers, tasks)
    #[cfg(test)]
    pub fn usage(&self) -> (usize, usize, usize, usize) {
        let h = self.inner.lock();
        (h.pending, h.active, h.callers.len(), self.tasks.len())
    }
}

impl HubState {
    fn release(&mut self, caller: &Arc<str>, what: impl FnOnce(&mut Usage)) {
        if let Some(u) = self.callers.get_mut(caller) {
            what(u);
            if u.conns == 0 && u.ops == 0 {
                self.callers.remove(caller);
            }
        }
    }
}

/// The place one socket takes in the limits, from the upgrade on. Dropping
/// it forgets the connection.
pub(crate) struct Slot {
    hub: Arc<Hub>,
    id: u64,
    /// Set by [`Hub::admit`]: whose limits the connection counts towards.
    caller: OnceLock<Arc<str>>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut h = self.hub.inner.lock();
        h.conns.remove(&self.id);
        match self.caller.get() {
            Some(caller) => {
                h.active -= 1;
                h.release(caller, |u| u.conns -= 1);
            }
            None => h.pending -= 1,
        }
    }
}

pub(crate) fn is_upgrade(headers: &HeaderMap) -> bool {
    first(headers, header::UPGRADE).is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"))
        && has_token(headers, header::CONNECTION, "upgrade")
}

/// Whether a comma-separated header names `token`, in any case.
fn has_token(headers: &HeaderMap, name: header::HeaderName, token: &str) -> bool {
    let mut lists = headers.get_all(name).iter().filter_map(|v| v.to_str().ok());
    lists.any(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
}

/// Upgrades one request and starts the task that runs the connection until
/// it closes.
pub(crate) fn upgrade<B>(server: &Arc<Server>, mut req: Request<B>, peer: Option<SocketAddr>) -> Reply {
    let st = (server.current)();
    let sc = &st.cfg.server.subscriptions;
    if !sc.on() {
        return json_error(StatusCode::BAD_REQUEST, protocol::DISABLED);
    }
    let headers = req.headers();
    let host = req.uri().authority().map(|a| a.as_str());
    let host = host.or_else(|| first(headers, header::HOST)?.to_str().ok()).unwrap_or_default();
    if !server.hub.allows_origin(headers, host) {
        return json_error(StatusCode::FORBIDDEN, "WebSocket Origin not allowed (server.cors.allowed_origins)");
    }
    let slot = match server.hub.reserve_socket(sc.max_pending_connections) {
        Ok(s) => s,
        Err(Full::Closing) => return json_error(StatusCode::SERVICE_UNAVAILABLE, "server is shutting down"),
        Err(Full::Pending) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "too many WebSocket connections awaiting connection_init (server.subscriptions.max_pending_connections)",
            );
        }
    };
    let key = match handshake_key(req.version(), headers) {
        Ok(k) => k,
        Err(reply) => return *reply,
    };
    let Some(socket) = req.extensions_mut().remove::<OnUpgrade>() else {
        return plain_error(StatusCode::NOT_IMPLEMENTED, "Not Implemented");
    };
    let headers = req.headers();
    let spoken = headers.get_all(header::SEC_WEBSOCKET_PROTOCOL).iter().filter_map(|v| v.to_str().ok());
    let accepted = spoken.flat_map(|v| v.split(',')).any(|p| p.trim() == SUBPROTOCOL);

    let conn = Conn::new(server.clone(), slot, headers.clone(), peer);
    server.hub.tasks.spawn(async move {
        // Fails when the client goes away before the response is sent.
        if let Ok(socket) = socket.await {
            if !accepted {
                conn.close_with(protocol::SUBPROTOCOL_NOT_ACCEPTABLE, "Subprotocol not acceptable");
            }
            conn.slot.hub.register(&conn);
            conn.run(socket).await;
        }
    });

    let mut reply = status(StatusCode::SWITCHING_PROTOCOLS);
    let h = reply.headers_mut();
    h.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    h.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    h.insert(header::SEC_WEBSOCKET_ACCEPT, key);
    if accepted {
        h.insert(header::SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(SUBPROTOCOL));
    }
    reply
}

/// Checks the opening handshake; the Sec-WebSocket-Accept value that answers
/// it.
fn handshake_key(version: Version, headers: &HeaderMap) -> Result<HeaderValue, Box<Reply>> {
    let bad = |message: &str| Box::new(plain_error(StatusCode::BAD_REQUEST, message));
    if version < Version::HTTP_11 {
        return Err(Box::new(plain_error(
            StatusCode::UPGRADE_REQUIRED,
            &format!("WebSocket protocol violation: handshake request must be at least HTTP/1.1: \"{version:?}\""),
        )));
    }
    let given = first(headers, header::SEC_WEBSOCKET_VERSION).map_or(&b""[..], HeaderValue::as_bytes);
    if given != b"13" {
        let given = String::from_utf8_lossy(given);
        let mut reply =
            bad(&format!("unsupported WebSocket protocol version (only 13 is supported): {}", quote(&given)));
        reply.headers_mut().insert(header::SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
        return Err(reply);
    }
    let mut keys = headers.get_all(header::SEC_WEBSOCKET_KEY).iter();
    let Some(key) = keys.next() else {
        return Err(bad("WebSocket protocol violation: missing Sec-WebSocket-Key"));
    };
    if keys.next().is_some() {
        return Err(bad("WebSocket protocol violation: multiple Sec-WebSocket-Key headers"));
    }
    let key = key.as_bytes().trim_ascii();
    if STANDARD.decode(key).is_ok_and(|k| k.len() == 16)
        && let Ok(accept) = HeaderValue::from_str(&derive_accept_key(key))
    {
        return Ok(accept);
    }
    let key = quote(&String::from_utf8_lossy(key));
    Err(bad(&format!(
        "WebSocket protocol violation: invalid Sec-WebSocket-Key {key}, must be a 16 byte base64 encoded string"
    )))
}

#[cfg(test)]
mod tests {
    use hyper::header::HeaderMap;

    use super::*;

    fn headers(h: &[(&'static str, &str)]) -> HeaderMap {
        h.iter().map(|(k, v)| (k.parse().unwrap(), v.parse().unwrap())).collect()
    }

    #[test]
    fn test_origin_patterns_and_upgrade() {
        let cors = |enabled, origins: &[&str]| gqlgate_config::Cors {
            enabled,
            allowed_origins: origins.iter().map(|o| o.to_string()).collect(),
        };
        let app: &[&str] = &["https://app.example.com"];
        for (cors, origin, want) in [
            // CORS off: same origin (or no Origin) only.
            (cors(false, &["*"]), "https://evil.example", false),
            (cors(false, &[]), "", true),
            (cors(false, &[]), "http://gw.example:8080", true),
            (cors(false, &[]), "http://GW.example:8080", true),
            (cors(false, &[]), "http://gw.example:9090", false),
            // Whole origins, compared exactly: the scheme and port count.
            (cors(true, app), "https://app.example.com", true),
            (cors(true, app), "http://app.example.com", false),
            (cors(true, app), "https://app.example.com:8443", false),
            (cors(true, app), "https://evil.com", false),
            // No glob matching.
            (cors(true, &["https://*.example.com"]), "https://a.example.com", false),
            (cors(true, &["https://a.example", "*"]), "http://anything.test", true),
            (cors(true, &["https://a.example"]), "null", false),
        ] {
            let hub = Hub::new(&cors, Arc::new(|| unreachable!()), Timings::default());
            let h = if origin.is_empty() { HeaderMap::new() } else { headers(&[("origin", origin)]) };
            assert_eq!(hub.allows_origin(&h, "gw.example:8080"), want, "{cors:?}, Origin {origin:?}");
        }
        assert!(is_upgrade(&headers(&[("connection", "keep-alive, Upgrade"), ("upgrade", "websocket")])));
        assert!(!is_upgrade(&headers(&[("connection", "keep-alive"), ("upgrade", "websocket")])));
        assert!(!is_upgrade(&headers(&[("connection", "upgrade")])));
    }

    #[test]
    fn checks_the_opening_handshake() {
        const KEY: (&str, &str) = ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
        const V13: (&str, &str) = ("sec-websocket-version", "13");
        let accept = handshake_key(Version::HTTP_11, &headers(&[KEY, V13])).unwrap();
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="); // RFC 6455, section 1.3
        for (version, h, want) in [
            (Version::HTTP_10, vec![KEY, V13], 426),
            (Version::HTTP_11, vec![KEY], 400),
            (Version::HTTP_11, vec![KEY, ("sec-websocket-version", "8")], 400),
            (Version::HTTP_11, vec![V13], 400),
            (Version::HTTP_11, vec![KEY, KEY, V13], 400),
            (Version::HTTP_11, vec![("sec-websocket-key", "c2hvcnQ="), V13], 400),
        ] {
            let mut map = HeaderMap::new();
            for (k, v) in &h {
                map.append(*k, v.parse().unwrap());
            }
            let reply = handshake_key(version, &map).unwrap_err();
            assert_eq!(reply.status(), want, "{h:?}");
        }
    }
}
