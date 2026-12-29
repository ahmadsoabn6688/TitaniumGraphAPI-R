//! A server with test schemas, plus HTTP and WebSocket clients.

use std::collections::BTreeMap;
use std::future::pending;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering::SeqCst};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use gqlgate_auth::{RoleResolver, Verifier, sign_token};
use gqlgate_config::Config;
use gqlgate_graphql::exec::parse_json;
use gqlgate_graphql::*;
use gqlgate_rbac::Identity;
use gqlgate_schema::Built;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use crate::ws::Timings;
use crate::{Server, State};

const SECRET: &str = "0123456789abcdef0123456789abcdef";

/// The header every GraphQL POST needs.
pub const JSON_TYPE: (&str, &str) = ("Content-Type", "application/json");

pub fn field(ty: &str, f: impl Fn(ResolveParams<'_>) -> Resolved + Send + Sync + 'static) -> FieldDef {
    FieldDef::new(TypeRef::named(ty), Resolver::new(f))
}

/// The roots are the types named Query, Mutation and Subscription.
pub fn schema(types: Vec<(&str, Vec<(&str, FieldDef)>)>) -> Schema {
    let mut def = SchemaDef { query: "Query".into(), ..Default::default() };
    for (name, fields) in types {
        match name {
            "Mutation" => def.mutation = Some(name.into()),
            "Subscription" => def.subscription = Some(name.into()),
            _ => {}
        }
        let fields = fields.into_iter().map(|(n, f)| (n.into(), f)).collect();
        def.add(TypeDef::Object(ObjectDef { name: name.into(), fields, ..Default::default() }));
    }
    Schema::new(def).unwrap()
}

pub async fn run_query(schema: &Schema, query: &str) -> Response {
    let document = Arc::new(parse(query).unwrap());
    let context = ExecContext::builder().build();
    let (schema, variables) = (schema.clone(), Map::new());
    execute(ExecParams { schema, document, operation_name: None, variables, context }).await
}

/// What the resolvers of the test schemas share with a test.
#[derive(Default)]
pub struct Probe {
    /// What `tick` returns.
    pub counter: AtomicI64,
    /// Concurrent executions of `slow`.
    inflight: AtomicI64,
    pub max_inflight: AtomicI64,
    /// Executions of `hang` started and dropped.
    pub hanging: AtomicI64,
    pub dropped: AtomicI64,
}

struct Dropped(Arc<Probe>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.dropped.fetch_add(1, SeqCst);
    }
}

pub struct Fixture {
    pub server: Arc<Server>,
    pub addr: SocketAddr,
    pub probe: Arc<Probe>,
    current: Arc<Mutex<Arc<State>>>,
    resolver: Option<Arc<dyn RoleResolver>>,
    stop: Option<oneshot::Sender<()>>,
    pub serving: Option<JoinHandle<std::io::Result<()>>>,
}

/// `server` are lines below `server:`, `subs` below its `subscriptions:`.
pub fn config(server: &str, subs: &str) -> Config {
    let subs = if subs.is_empty() { "    poll_interval_ms: 1000\n" } else { subs };
    let yaml = format!(
        "
database:
  schema: appdb
jwt:
  algorithm: HS256
  secret: \"{SECRET}\"
  anonymous_role: anonymous
server:
{server}  subscriptions:
{subs}
roles:
  viewer:
    tables:
      \"*\": {{select: true}}
  anonymous:
    tables:
      \"*\": {{select: true}}
"
    );
    Config::parse(yaml).unwrap()
}

pub const SUB_FIELDS: &[&str] = &["tick", "other", "slow", "hang", "large"];

/// The viewer schema (with a Subscription root carrying the given fields) and
/// the anonymous one (queries only).
fn schemas(probe: &Arc<Probe>, sub_fields: &[&str]) -> BTreeMap<Arc<str>, Schema> {
    let role = || {
        field("String", |p| match p.ctx.data::<Identity>() {
            Some(id) => Resolved::ok(id.role.clone()),
            None => Resolved::err("no identity"),
        })
    };
    let hang = || {
        let probe = probe.clone();
        field("Int", move |_| {
            probe.hanging.fetch_add(1, SeqCst);
            let dropped = Dropped(probe.clone());
            Resolved::defer(async move {
                let _dropped = dropped;
                pending().await
            })
        })
    };
    let subscription = |name: &str| match name {
        "tick" => {
            let probe = probe.clone();
            field("Int", move |_| Resolved::ok(probe.counter.load(SeqCst)))
        }
        "slow" => {
            let probe = probe.clone();
            field("Int", move |_| {
                let probe = probe.clone();
                Resolved::defer(async move {
                    let n = probe.inflight.fetch_add(1, SeqCst) + 1;
                    probe.max_inflight.fetch_max(n, SeqCst);
                    sleep(Duration::from_millis(100)).await;
                    probe.inflight.fetch_sub(1, SeqCst);
                    Ok(1.into())
                })
            })
        }
        "hang" => hang(),
        // Never the same twice.
        "large" => {
            let probe = probe.clone();
            field("String", move |_| {
                let n = probe.counter.fetch_add(1, SeqCst);
                Resolved::ok(format!("{n}{}", "x".repeat(1 << 20)))
            })
        }
        _ => field("Int", |_| Resolved::ok(1)),
    };
    let echo = field("Int", |p| Resolved::ok(p.args.get("n").cloned().unwrap_or_default()))
        .arg("n", InputValueDef::new(TypeRef::named("Int")));
    let fail = field("Int", |_| Resolved::err(FieldError::coded("conflict", "try <again> & again")));
    let query = || vec![("role", role()), ("echo", echo.clone()), ("fail", fail.clone()), ("hang", hang())];
    let viewer =
        schema(vec![("Query", query()), ("Subscription", sub_fields.iter().map(|n| (*n, subscription(n))).collect())]);
    [("viewer".into(), viewer), ("anonymous".into(), schema(vec![("Query", query())]))].into()
}

/// A role lookup made of a closure.
pub struct Lookup<F>(pub F);
#[async_trait]
impl<F, R> RoleResolver for Lookup<F>
where
    F: Fn(String) -> R + Send + Sync,
    R: Future<Output = ()> + Send,
{
    async fn resolve(&self, claims: &Map) -> Result<String, String> {
        let role = claims.get("role").and_then(Value::as_str).unwrap_or_default().to_string();
        (self.0)(role.clone()).await;
        Ok(role)
    }
}

impl Fixture {
    pub async fn new(subs: &str) -> Self {
        Self::with(config("", subs)).await
    }
    pub async fn with(cfg: Config) -> Self {
        Self::start(cfg, None, Timings::default(), Duration::from_secs(10)).await
    }

    pub async fn start(
        cfg: Config,
        resolver: Option<Arc<dyn RoleResolver>>,
        timings: Timings,
        header_timeout: Duration,
    ) -> Self {
        let probe = Arc::new(Probe::default());
        let state = Self::build(&probe, &cfg, resolver.clone(), SUB_FIELDS);
        let current = Arc::new(Mutex::new(Arc::new(state)));
        let accessor = {
            let current = current.clone();
            Arc::new(move || current.lock().clone())
        };
        let server = Server::with_timings(&cfg, accessor, Arc::new(|b| b), timings);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let serving = tokio::spawn({
            let server = server.clone();
            async move { server.serve_with(listener, stopped, header_timeout).await }
        });
        Self { server, addr, probe, current, resolver, stop: Some(stop), serving: Some(serving) }
    }

    fn build(probe: &Arc<Probe>, cfg: &Config, resolver: Option<Arc<dyn RoleResolver>>, sub_fields: &[&str]) -> State {
        let roles = ["viewer".to_string(), "anonymous".to_string()];
        let verifier = Verifier::new(&cfg.jwt, &roles, resolver).unwrap();
        let tick = BTreeMap::from([("tick".into(), Duration::from_millis(20))]);
        let built = Built { schemas: schemas(probe, sub_fields), poll_intervals: [("viewer".into(), tick)].into() };
        State::new(Arc::new(cfg.clone()), built, Arc::new(verifier))
    }

    /// A new generation, as a hot reload makes it.
    pub fn reload(&self, cfg: &Config, sub_fields: &[&str]) {
        self.set(Arc::new(Self::build(&self.probe, cfg, self.resolver.clone(), sub_fields)));
    }
    pub fn state(&self) -> Arc<State> {
        self.current.lock().clone()
    }
    pub fn set(&self, st: Arc<State>) {
        *self.current.lock() = st;
    }
    pub fn stop(&mut self) {
        self.stop.take();
    }

    pub fn token(&self, role: &str) -> String {
        self.token_for(role, "1", 3_600_000)
    }
    /// Expires `ms` milliseconds from now, rounded down to a second.
    pub fn token_for(&self, role: &str, sub: &str, ms: i64) -> String {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
        let claims = [("role", role.into()), ("sub", sub.into()), ("exp", Value::Int((now + ms) / 1000))];
        sign_token(&self.state().cfg.jwt, claims.into_iter().map(|(k, v)| (k.into(), v)).collect()).unwrap()
    }

    /// Sends raw bytes and returns everything the server answers until it
    /// closes the connection.
    pub async fn raw(&self, request: impl AsRef<[u8]>) -> String {
        let mut s = TcpStream::connect(self.addr).await.unwrap();
        s.write_all(request.as_ref()).await.unwrap();
        let mut out = Vec::new();
        timeout(Duration::from_secs(20), s.read_to_end(&mut out)).await.expect("no end of the response").unwrap();
        String::from_utf8(out).unwrap()
    }

    pub async fn request(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Answer {
        let mut r = format!("{method} {path} HTTP/1.1\r\nHost: gw.example\r\nConnection: close\r\n");
        for (k, v) in headers {
            r += &format!("{k}: {v}\r\n");
        }
        if !body.is_empty() || method == "POST" {
            r += &format!("Content-Length: {}\r\n", body.len());
        }
        Answer::parse(&self.raw(r + "\r\n" + body).await)
    }
    pub async fn post(&self, body: &str) -> Answer {
        self.request("POST", "/graphql", &[JSON_TYPE], body).await
    }

    /// Fails with the HTTP status when the server does not upgrade.
    pub async fn try_dial(&self, subprotocol: &str, origin: &str) -> Result<WsClient, u16> {
        let mut r = format!("ws://{}/graphql", self.addr).into_client_request().unwrap();
        let h = r.headers_mut();
        if !subprotocol.is_empty() {
            h.insert("sec-websocket-protocol", subprotocol.parse().unwrap());
        }
        if !origin.is_empty() {
            h.insert("origin", origin.parse().unwrap());
        }
        self.dial_request(r).await
    }
    pub async fn dial_request(&self, r: hyper::Request<()>) -> Result<WsClient, u16> {
        match timeout(Duration::from_secs(5), connect_async(r)).await.expect("no answer to the upgrade") {
            Ok((ws, _)) => Ok(WsClient { ws }),
            Err(Error::Http(r)) => Err(r.status().as_u16()),
            // The client library refuses a server that does not take up its
            // subprotocol only after the upgrade.
            Err(e) => panic!("dial: {e}"),
        }
    }
    pub async fn dial(&self) -> WsClient {
        self.try_dial("graphql-transport-ws", "").await.expect("upgrade")
    }

    /// Dials, sends connection_init and expects the ack.
    pub async fn init(&self, token: &str) -> WsClient {
        let mut w = self.dial().await;
        w.send_init(token).await;
        assert_eq!(w.read().await, r#"{"type":"connection_ack"}"#);
        w
    }

    /// Waits until the hub's (pending, active, callers, tasks) are these.
    pub async fn wait_usage(&self, want: (usize, usize, usize, usize)) {
        eventually(|| self.server.hub.usage() == want, || format!("{:?}, want {want:?}", self.server.hub.usage()))
            .await;
    }
}

pub async fn eventually(mut done: impl FnMut() -> bool, what: impl Fn() -> String) {
    for _ in 0..500 {
        if done() {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("still {}", what());
}

pub struct Answer {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

impl Answer {
    pub fn parse(raw: &str) -> Self {
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or_else(|| panic!("no response: {raw:?}"));
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
        let headers = lines.map(|l| l.split_once(": ").unwrap()).map(|(k, v)| (k.to_lowercase(), v.to_string()));
        Self { status, headers: headers.collect(), body: body.to_string() }
    }
    pub fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v)
    }
    /// Status, content type and body.
    pub fn parts(&self) -> (u16, &str, &str) {
        (self.status, self.header("content-type"), &self.body)
    }
}

pub struct WsClient {
    pub ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl WsClient {
    pub async fn send(&mut self, message: &str) {
        self.ws.send(Message::text(message)).await.expect("write");
    }
    pub async fn send_init(&mut self, token: &str) {
        let payload = if token.is_empty() { String::new() } else { format!(r#""Authorization":"Bearer {token}""#) };
        self.send(&format!(r#"{{"type":"connection_init","payload":{{{payload}}}}}"#)).await;
    }
    pub async fn subscribe(&mut self, id: &str, query: &str) {
        self.send(&format!(r#"{{"id":"{id}","type":"subscribe","payload":{{"query":"{query}"}}}}"#)).await;
    }
    pub async fn complete(&mut self, id: &str) {
        self.send(&format!(r#"{{"id":"{id}","type":"complete"}}"#)).await;
    }

    /// The next message, or the close frame's code (0 for none) and reason.
    pub async fn next(&mut self) -> Result<String, (u16, String)> {
        loop {
            let m = timeout(Duration::from_secs(8), self.ws.next()).await.expect("no message within 8s");
            match m {
                Some(Ok(Message::Text(t))) => return Ok(t.to_string()),
                Some(Ok(Message::Close(Some(c)))) => {
                    let _ = self.ws.flush().await; // sends the answer
                    return Err((c.code.into(), c.reason.to_string()));
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return Err((0, String::new())),
            }
        }
    }
    pub async fn read(&mut self) -> String {
        self.next().await.unwrap_or_else(|(code, why)| panic!("socket closed ({code} {why}), expected a message"))
    }
    pub async fn quiet(&mut self, d: Duration) {
        if let Ok(m) = timeout(d, self.next()).await {
            panic!("expected silence, got {m:?}");
        }
    }
    /// Skips messages until the socket closes.
    pub async fn wait_close(&mut self) -> (u16, String) {
        loop {
            if let Err(closed) = self.next().await {
                return closed;
            }
        }
    }
    pub async fn close_code(&mut self) -> u16 {
        self.wait_close().await.0
    }
}

/// `{"id":..,"type":"next","payload":..}`
pub fn next_message(id: &str, payload: &str) -> String {
    format!(r#"{{"id":"{id}","type":"next","payload":{payload}}}"#)
}

/// The `type` of a message for `id`, and its payload as text.
#[track_caller]
pub fn message_for<'a>(message: &'a str, id: &str) -> (String, &'a str) {
    let v = parse_json(message.as_bytes()).unwrap();
    assert_eq!(v.key("id").as_str(), Some(id), "{message}");
    (v.key("type").as_str().unwrap().to_string(), message.split_once("\"payload\":").map_or("", |(_, p)| p))
}

#[track_caller]
pub fn assert_error(message: &str, id: &str, want: &str) {
    let (kind, payload) = message_for(message, id);
    assert!(kind == "error" && payload.contains(want), "{message}, want an error with {want:?}");
}
