//! One WebSocket connection: reading the client's messages, the timers that
//! watch it, authentication, and closing.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use gqlgate_graphql::Value;
use gqlgate_graphql::exec::parse_json;
use gqlgate_rbac::Identity;
use hyper::StatusCode;
use hyper::header::HeaderMap;
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Bytes, Error, Message};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::op::{Op, OpHandle};
use super::protocol::{self, AuthHeaders, identity_key, init_headers};
use super::{Slot, Timings};
use crate::http::status_code;
use crate::request::{GraphqlRequest, field};
use crate::{MAX_BODY_BYTES, Server, State, auth};

type Socket = WebSocketStream<TokioIo<Upgraded>>;
type Reader = SplitStream<Socket>;
type Writer = SplitSink<Socket, Message>;

pub(crate) struct Conn {
    pub(super) server: Arc<Server>,
    pub(super) slot: Slot,
    /// The upgrade request's headers (authentication fallback).
    upgrade: HeaderMap,
    peer: Option<SocketAddr>,

    /// `None` before the upgrade and once the socket is given up. Held while
    /// one message is written, so a slow client slows its operations down
    /// instead of piling messages up.
    writer: AsyncMutex<Option<Writer>>,
    /// Cancelled when the connection ends for whatever reason: nothing runs
    /// or is sent any more, except a close frame.
    pub(super) closing: CancellationToken,
    /// The close frame to end with; none when the client went away.
    close: Mutex<Option<(u16, String)>>,
    /// Cancelled to give up on the close handshake too.
    cut: CancellationToken,

    /// connection_init was received (it may still be authenticating).
    init_seen: AtomicBool,
    /// connection_ack was sent: operations are allowed.
    acked: AtomicBool,
    /// When the token expires, known once the connection is authenticated.
    expiry: OnceLock<Option<Instant>>,
    authenticated: Notify,
    /// Authentication state, refreshed by [`Conn::authorize`].
    pub(crate) auth: AsyncMutex<Option<AuthState>>,

    /// The number in the last ping answered.
    ponged: AtomicU64,
    pong: Notify,

    pub(crate) ops: Mutex<Ops>,
    pub(crate) tasks: TaskTracker,
}

/// The operations (subscribe messages) of a connection.
#[derive(Default)]
pub(crate) struct Ops {
    pub by_id: HashMap<Arc<str>, OpHandle>,
    /// The tasks that have not ended yet, including those of operations that
    /// just sent their last message: what max_subscriptions_per_connection
    /// limits.
    pub running: usize,
    pub next_serial: u64,
}

pub(crate) struct AuthState {
    /// What the caller was authenticated with.
    headers: AuthHeaders,
    st: Arc<State>,
    id: Arc<Identity>,
    at: Instant,
}

/// The outcome of [`Conn::authorize`].
pub(crate) enum Authorized {
    /// Run the next execution with these.
    Yes(Arc<State>, Arc<Identity>),
    /// The connection is closing (or was just closed: 4401/4403).
    Closed,
    /// The re-check could not complete in time; nothing may run now.
    Retry,
}

/// How a connection's read loop ended.
#[derive(PartialEq)]
enum Ended {
    /// The stream can still be read (for the client's close frame).
    Readable,
    /// It cannot be made sense of any more.
    Broken,
}

impl Conn {
    pub fn new(server: Arc<Server>, slot: Slot, upgrade: HeaderMap, peer: Option<SocketAddr>) -> Arc<Self> {
        Arc::new(Self {
            server,
            slot,
            upgrade,
            peer,
            writer: AsyncMutex::new(None),
            closing: CancellationToken::new(),
            close: Mutex::new(None),
            cut: CancellationToken::new(),
            init_seen: AtomicBool::new(false),
            acked: AtomicBool::new(false),
            expiry: OnceLock::new(),
            authenticated: Notify::new(),
            auth: AsyncMutex::new(None),
            ponged: AtomicU64::new(0),
            pong: Notify::new(),
            ops: Mutex::default(),
            tasks: TaskTracker::new(),
        })
    }

    fn timings(&self) -> &Timings {
        &self.server.hub.timings
    }

    /// Runs the connection until it is closed and its operations have ended.
    pub async fn run(self: &Arc<Self>, socket: Upgraded) {
        let config = WebSocketConfig::default()
            // Connections are many and mostly idle.
            .read_buffer_size(4 << 10)
            .write_buffer_size(0)
            .max_message_size(Some(MAX_BODY_BYTES))
            .max_frame_size(Some(MAX_BODY_BYTES));
        let socket = WebSocketStream::from_raw_socket(TokioIo::new(socket), Role::Server, Some(config)).await;
        let (writer, mut reader) = socket.split();
        *self.writer.lock().await = Some(writer);

        let ended = tokio::select! {
            biased;
            _ = self.closing.cancelled() => Ended::Readable,
            ended = self.read(&mut reader) => ended,
            _ = self.watch() => Ended::Readable,
        };
        // Every operation stops now.
        self.closing.cancel();
        tokio::select! {
            _ = self.cut.cancelled() => {}
            _ = self.finish(reader, ended) => {}
        }
        *self.writer.lock().await = None;
        self.tasks.close();
        self.tasks.wait().await;
    }

    /// Sends the close frame, if it is up to us, and completes the close
    /// handshake.
    async fn finish(&self, mut reader: Reader, ended: Ended) {
        let limit = self.timings().close;
        let close = self.close.lock().take();
        let by_us = close.is_some();
        if let Some((code, reason)) = close {
            let frame = CloseFrame { code: code.into(), reason: reason.into() };
            let write = async {
                match &mut *self.writer.lock().await {
                    Some(w) => w.send(Message::Close(Some(frame))).await.is_ok(),
                    None => false,
                }
            };
            if !timeout(limit, write).await.unwrap_or(false) {
                return;
            }
        }
        // Reading on also sends the answer to the client's close frame.
        let drain = async { while let Some(Ok(_)) = reader.next().await {} };
        let _ = timeout(limit, drain).await;
        if by_us && ended == Ended::Broken {
            // Closing a socket with unread data resets it, which can destroy
            // the close frame before the client reads it.
            let Some(writer) = self.writer.lock().await.take() else { return };
            let Ok(mut socket) = reader.reunite(writer) else { return };
            let raw = socket.get_mut();
            let mut buf = vec![0; 16 << 10];
            let drain = async { while raw.read(&mut buf).await.is_ok_and(|n| n > 0) {} };
            let _ = timeout(limit.min(Duration::from_secs(1)), drain).await;
        }
    }

    /// Starts closing the connection with a status code; only the first call
    /// counts. Every operation stops, the client gets the close frame.
    pub fn close_with(&self, code: u16, reason: &str) {
        {
            let mut close = self.close.lock();
            if self.closing.is_cancelled() {
                return;
            }
            close.get_or_insert_with(|| (code, protocol::close_reason(reason)));
        }
        self.closing.cancel();
    }

    /// Gives up on the connection without waiting for the client.
    pub fn cut(&self) {
        self.closing.cancel();
        self.cut.cancel();
    }

    /// Sends one message; false when the connection is gone.
    pub async fn send(&self, message: Vec<u8>) -> bool {
        // Everything the gateway writes is UTF-8.
        let Ok(text) = String::from_utf8(message) else { return false };
        let sent = self.write(Message::Text(text.into()), self.timings().write);
        match self.closing.run_until_cancelled(sent).await {
            Some(true) => true,
            Some(false) => {
                self.close_with(protocol::INTERNAL_ERROR, "write failed");
                false
            }
            None => false,
        }
    }

    /// Dropping this halfway is fine: a message once handed to the socket is
    /// completed by the next write.
    async fn write(&self, message: Message, limit: Duration) -> bool {
        let write = async {
            match &mut *self.writer.lock().await {
                Some(w) => w.send(message).await.is_ok(),
                None => false,
            }
        };
        timeout(limit, write).await.unwrap_or(false)
    }

    /// Reads messages until the connection ends.
    async fn read(self: &Arc<Self>, reader: &mut Reader) -> Ended {
        while !self.closing.is_cancelled() {
            match reader.next().await {
                Some(Ok(Message::Text(text))) => self.handle(text.as_bytes()).await,
                Some(Ok(Message::Binary(_))) => {
                    let reason = "Invalid message received: binary frames are not supported";
                    self.close_with(protocol::BAD_REQUEST, reason);
                }
                Some(Ok(Message::Pong(n))) => {
                    if let Some(n) = std::str::from_utf8(&n).ok().and_then(|n| n.parse().ok()) {
                        self.ponged.store(n, Relaxed);
                        self.pong.notify_one();
                    }
                }
                // The library answers pings and close frames.
                Some(Ok(Message::Ping(_) | Message::Frame(_))) => {}
                Some(Ok(Message::Close(_))) | None => return Ended::Readable,
                Some(Err(e)) => {
                    let (code, reason) = match &e {
                        Error::Capacity(_) => {
                            (protocol::MESSAGE_TOO_BIG, format!("read limited at {MAX_BODY_BYTES} bytes"))
                        }
                        Error::Utf8(_) => (protocol::INVALID_PAYLOAD, "text message is not UTF-8".into()),
                        Error::Protocol(p) if !is_reset(p) => (protocol::PROTOCOL_ERROR, p.to_string()),
                        // The client is gone.
                        _ => return Ended::Broken,
                    };
                    self.close_with(code, &reason);
                    return Ended::Broken;
                }
            }
        }
        Ended::Readable
    }

    /// The timers of the connection. Each closes it when its time comes.
    async fn watch(&self) {
        let st = (self.server.current)();
        let sc = &st.cfg.server.subscriptions;
        let init_timeout = seconds(sc.connection_init_timeout_seconds);
        let keep_alive =
            (sc.keep_alive_seconds > 0).then(|| (seconds(sc.keep_alive_seconds), seconds(sc.ping_timeout_seconds)));
        drop(st);
        tokio::select! {
            _ = self.watch_init(init_timeout) => {}
            _ = self.watch_enabled() => {}
            _ = self.watch_expiry() => {}
            _ = self.keep_alive(keep_alive) => {}
        }
    }

    /// 4408 means no connection_init arrived in time; one that did is still
    /// authenticating (bounded by [`Timings::auth`]) and settles the socket
    /// itself.
    async fn watch_init(&self, limit: Duration) {
        sleep(limit).await;
        if self.init_seen.load(Relaxed) {
            std::future::pending::<()>().await;
        }
        self.close_with(protocol::INIT_TIMEOUT, "Connection initialisation timeout");
    }

    /// Closes the connection (1001) once a reload disables GraphQL over
    /// WebSocket, idle sockets included.
    async fn watch_enabled(&self) {
        let every = self.timings().enabled_check;
        loop {
            sleep(every).await;
            if !(self.server.current)().cfg.server.subscriptions.on() {
                return self.close_with(protocol::GOING_AWAY, protocol::DISABLED);
            }
        }
    }

    async fn watch_expiry(&self) {
        self.authenticated.notified().await;
        match self.expiry.get().copied().flatten() {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
        self.close_with(protocol::UNAUTHORIZED, "Token expired");
    }

    /// Pings the client; an unanswered ping closes the connection.
    async fn keep_alive(&self, times: Option<(Duration, Duration)>) {
        let Some((every, limit)) = times else { return std::future::pending().await };
        let mut ticks = interval_at(Instant::now() + every, every);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        for n in 1u64.. {
            ticks.tick().await;
            let answered = async {
                if !self.write(Message::Ping(Bytes::from(n.to_string())), limit).await {
                    return false;
                }
                while self.ponged.load(Relaxed) != n {
                    self.pong.notified().await;
                }
                true
            };
            if !timeout(limit, answered).await.unwrap_or(false) {
                return self.close_with(protocol::POLICY_VIOLATION, "ping timeout");
            }
        }
    }

    /// Processes one client message.
    async fn handle(self: &Arc<Self>, data: &[u8]) {
        let bad = |what: &str| self.close_with(protocol::BAD_REQUEST, &format!("Invalid message received{what}"));
        let message = match parse_json(data) {
            Ok(Value::Map(m)) => m,
            _ => return bad(""),
        };
        let kind = match field(&message, "type") {
            Value::Str(t) if !t.is_empty() => t,
            _ => return bad(""),
        };
        let id: Arc<str> = match field(&message, "id") {
            Value::Null => Arc::default(),
            Value::Str(id) => id.clone(),
            _ => return bad(""),
        };
        match &**kind {
            "connection_init" => {
                if self.init_seen.swap(true, Relaxed) {
                    return self.close_with(protocol::TOO_MANY_INITS, "Too many initialisation requests");
                }
                self.connection_init(field(&message, "payload")).await;
            }
            "ping" => {
                self.send(br#"{"type":"pong"}"#.to_vec()).await;
            }
            "pong" => {}
            "subscribe" => {
                if !self.acked.load(Relaxed) {
                    return self.close_with(protocol::UNAUTHORIZED, "Unauthorized");
                }
                if id.is_empty() {
                    return bad(": subscribe without id");
                }
                let payload = message.iter().find(|(k, _)| k.eq_ignore_ascii_case("payload"));
                match payload.ok_or("unexpected end of JSON input".to_string()) {
                    Ok((_, p)) => match GraphqlRequest::from_value(p) {
                        Ok(request) => self.subscribe(id, request).await,
                        Err(e) => bad(&format!(": {e}")),
                    },
                    Err(e) => bad(&format!(": {e}")),
                }
            }
            "complete" => self.complete(&id).await,
            other => bad(&format!(": unknown type {other}")),
        }
    }

    /// Authenticates the connection from the connection_init payload and
    /// acknowledges it.
    async fn connection_init(&self, payload: &Value) {
        let st = (self.server.current)();
        let sc = &st.cfg.server.subscriptions;
        if !sc.on() {
            return self.close_with(protocol::GOING_AWAY, protocol::DISABLED);
        }
        let headers = match init_headers(payload, &self.upgrade, st.verifier.role_header()) {
            Ok(h) => h,
            Err(e) => return self.close_with(protocol::BAD_REQUEST, &format!("Invalid message received: {e}")),
        };
        let identify = auth::identify_with(&st, |name| headers.get(name));
        let identified = match timeout(self.timings().auth, identify).await {
            Ok(Ok(id)) => match st.roles.get(&id.role) {
                None => Err(format!("no schema for role {}", id.role)),
                // Nothing to subscribe to: such a caller has no reason to
                // hold a socket (its queries go over HTTP).
                Some(r) if r.schema.subscription_type().is_none() => {
                    Err(format!("role {} has no subscriptions", id.role))
                }
                Some(_) => Ok(id),
            },
            Ok(Err(e)) => Err(e.message),
            Err(_) => Err("context deadline exceeded".into()),
        };
        let id = match identified {
            Ok(id) => id,
            Err(e) => {
                tracing::debug!(err = %e, "websocket connection_init rejected");
                return self.close_with(protocol::FORBIDDEN, &format!("Forbidden: {e}"));
            }
        };
        if let Err((code, reason)) = self.server.hub.admit(&self.slot, identity_key(&id, self.peer).into(), sc) {
            tracing::debug!(reason, "websocket connection_init over a limit");
            return self.close_with(code, reason);
        }
        let expiry = auth::remaining(&st, &id).and_then(|left| Instant::now().checked_add(left));
        let _ = self.expiry.set(expiry);
        self.authenticated.notify_one();
        *self.auth.lock().await = Some(AuthState { headers, st, id: Arc::new(id), at: Instant::now() });
        self.acked.store(true, Relaxed);
        self.send(br#"{"type":"connection_ack"}"#.to_vec()).await;
    }

    /// Starts one operation.
    async fn subscribe(self: &Arc<Self>, id: Arc<str>, request: GraphqlRequest) {
        let Some(caller) = self.slot.caller.get() else { return };
        let st = (self.server.current)();
        let sc = &st.cfg.server.subscriptions;
        let started = {
            let mut ops = self.ops.lock();
            if ops.by_id.contains_key(&id) {
                drop(ops);
                let reason = format!("Subscriber for {id} already exists");
                return self.close_with(protocol::DUPLICATE_ID, &reason);
            }
            if usize::try_from(sc.max_per_connection).map_or(true, |max| ops.running >= max) {
                Err(format!(
                    "too many operations on this connection (server.subscriptions.max_subscriptions_per_connection is {})",
                    sc.max_per_connection
                ))
            } else if !self.server.hub.reserve_op(caller, sc.max_per_identity) {
                Err(format!(
                    "too many operations for this caller (server.subscriptions.max_subscriptions_per_identity is {})",
                    sc.max_per_identity
                ))
            } else {
                Ok(Op::start(self.clone(), &mut ops, caller.clone(), id.clone(), request))
            }
        };
        match started {
            Ok(op) => {
                self.tasks.spawn(op.run());
            }
            Err(e) => {
                let e = gqlgate_graphql::GqlError::new(e).or_code(&status_code(StatusCode::TOO_MANY_REQUESTS));
                self.send(protocol::error_message(&id, &[e])).await;
            }
        }
    }

    /// Ends an operation the client no longer wants. Once this returns, it
    /// has stopped: its place in the limits is free, and nothing more is
    /// ever sent under its id, even if the client reuses the id right away.
    async fn complete(&self, id: &str) {
        let op = self.ops.lock().by_id.remove(id);
        if let Some(op) = op {
            op.cancel.cancel();
            op.ended.cancelled().await;
        }
    }

    /// Returns the state and identity to run the next execution with. It
    /// re-authenticates when the serving state changed (hot reload) or the
    /// re-check interval passed, closing the connection when the caller is
    /// no longer accepted (4401 for an expired token, 4403 otherwise).
    ///
    /// A re-check runs its role lookups (jwt.role_lookup, allowed roles) in
    /// a max_concurrent_polls slot like an execution, so a hot reload that
    /// makes every socket re-authenticate cannot flood the database pool. A
    /// re-check that times out, waiting for that slot or in the lookup
    /// itself, is treated as transient (nothing runs until a later re-check
    /// succeeds); only when that keeps happening
    /// [`Timings::reauth_grace`] past the due re-check does the connection
    /// close with 4403.
    pub async fn authorize(&self) -> Authorized {
        let mut auth = self.auth.lock().await;
        let Some(known) = auth.as_mut().filter(|_| !self.closing.is_cancelled()) else {
            return Authorized::Closed;
        };
        let st = (self.server.current)();
        let sc = &st.cfg.server.subscriptions;
        if !sc.on() {
            self.close_with(protocol::GOING_AWAY, protocol::DISABLED);
            return Authorized::Closed;
        }
        let every = seconds(sc.reauth_interval_seconds);
        if Arc::ptr_eq(&st, &known.st) && known.at.elapsed() < every {
            return Authorized::Yes(st, known.id.clone());
        }
        let identified = timeout(self.timings().auth, async {
            let _slot = self.server.hub.polls.acquire(1).await;
            auth::identify_with(&st, |name| known.headers.get(name)).await
        });
        let forbidden = |why: &str| {
            tracing::debug!(err = why, "websocket re-authentication failed");
            self.close_with(protocol::FORBIDDEN, &format!("Forbidden: {why}"));
            Authorized::Closed
        };
        let id = match identified.await {
            Ok(Ok(id)) => id,
            Ok(Err(e)) if e.expired => {
                self.close_with(protocol::UNAUTHORIZED, "Token expired");
                return Authorized::Closed;
            }
            Ok(Err(e)) => return forbidden(&e.message),
            Err(_) if known.at.elapsed() < every + self.timings().reauth_grace => return Authorized::Retry,
            Err(_) => return forbidden("context deadline exceeded"),
        };
        if id.role != known.id.role {
            return forbidden(&format!("the role changed from {} to {}; reconnect", known.id.role, id.role));
        }
        if !st.roles.contains_key(&id.role) {
            return forbidden(&format!("no schema for role {}", id.role));
        }
        let id = Arc::new(id);
        (known.st, known.id, known.at) = (st.clone(), id.clone(), Instant::now());
        Authorized::Yes(st, id)
    }
}

#[cfg(test)]
impl Conn {
    /// Makes the connection believe it was authenticated as this role.
    pub async fn pretend_role(&self, role: &str) {
        if let Some(a) = &mut *self.auth.lock().await {
            a.id = Arc::new(Identity { role: role.into(), claims: a.id.claims.clone() });
        }
    }
    /// Nothing can be sent while the result lives.
    pub async fn hold_writer(&self) -> impl Drop + '_ {
        self.writer.lock().await
    }
}

fn is_reset(e: &tokio_tungstenite::tungstenite::error::ProtocolError) -> bool {
    use tokio_tungstenite::tungstenite::error::ProtocolError as P;
    matches!(e, P::ResetWithoutClosingHandshake | P::ReceivedAfterClosing | P::SendAfterClosing)
}

/// A number of seconds from the config, which has checked it.
fn seconds(n: i64) -> Duration {
    Duration::from_secs(u64::try_from(n).unwrap_or(0))
}
