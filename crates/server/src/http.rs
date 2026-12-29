//! The HTTP side: routing, CORS, GraphiQL and GraphQL over POST.

use std::fmt::Display;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes};
use gqlgate_graphql::exec::write_json_str;
use http_body_util::{BodyExt, Full};
use hyper::body::Body;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode, Version};

use crate::mux::Route;
use crate::request::GraphqlRequest;
use crate::respond::{self, Operation, Rejected};
use crate::{MAX_BODY_BYTES, Server, auth, ws};

pub(crate) type Reply = Response<Full<Bytes>>;

static GRAPHIQL: &[u8] = include_bytes!("graphiql.html");

/// The Content-Security-Policy of the GraphiQL page, which loads its
/// scripts, styles and fonts from esm.sh (an import map and inline scripts
/// and styles of its own), runs Monaco's web workers from blob: URLs or
/// esm.sh, and talks to this server only: `fetch` to the page's origin, the
/// WebSocket to its host (added per request, see [`graphiql_csp`]).
const GRAPHIQL_CSP: &[&str] = &[
    "default-src 'none'",
    "script-src 'self' 'unsafe-inline' https://esm.sh",
    "style-src 'self' 'unsafe-inline' https://esm.sh",
    "font-src https://esm.sh data:",
    "img-src 'self' data: blob:",
    "worker-src blob: https://esm.sh",
    "connect-src 'self' https://esm.sh",
    "frame-ancestors 'none'",
    "base-uri 'none'",
    "form-action 'none'",
];

/// The Content-Security-Policy of every other response: data, which no page
/// may frame (clickjacking).
const DEFAULT_CSP: &str = "frame-ancestors 'none'";

/// `extensions.code` of requests that are not well-formed GraphQL requests.
const CODE_BAD_REQUEST: &str = "bad_request";

/// The client's address, as a request extension: a host that embeds
/// [`Server::handle`] sets it so that anonymous WebSocket callers are counted
/// per address (server.subscriptions.max_connections_per_identity).
#[derive(Clone, Copy, Debug)]
pub struct PeerAddr(pub SocketAddr);

impl Server {
    /// Serves one request: GraphQL over HTTP and WebSocket, GraphiQL and
    /// /healthz. A WebSocket runs on a task of its own, which
    /// [`Server::shutdown`] ends; upgrading needs a hyper connection served
    /// with upgrades.
    pub async fn handle<B>(self: &Arc<Self>, req: Request<B>) -> Reply
    where
        B: Body,
        B::Error: Display,
    {
        let peer = req.extensions().get::<PeerAddr>().map(|p| p.0);
        self.handle_from(req, peer).await
    }

    pub(crate) async fn handle_from<B>(self: &Arc<Self>, req: Request<B>, peer: Option<SocketAddr>) -> Reply
    where
        B: Body,
        B::Error: Display,
    {
        let mut reply = self.answer(req, peer).await;
        // A switch to WebSocket has no content to protect.
        if reply.status() != StatusCode::SWITCHING_PROTOCOLS {
            secure(reply.headers_mut(), (self.current)().cfg.server.hsts_max_age_seconds);
        }
        reply
    }

    /// The answer, with the CORS headers it needs.
    async fn answer<B>(self: &Arc<Self>, req: Request<B>, peer: Option<SocketAddr>) -> Reply
    where
        B: Body,
        B::Error: Display,
    {
        let Some(cors) = &self.cors else { return self.route(req, peer).await };
        let allowed = cors.allowed_origin(req.headers());
        let mut reply =
            if req.method() == Method::OPTIONS { status(StatusCode::NO_CONTENT) } else { self.route(req, peer).await };
        if let Some(origin) = allowed {
            cors.allow(origin, reply.headers_mut());
        }
        reply
    }

    async fn route<B>(self: &Arc<Self>, req: Request<B>, peer: Option<SocketAddr>) -> Reply
    where
        B: Body,
        B::Error: Display,
    {
        let path = req.uri().path();
        if path == "*" {
            let mut reply = status(StatusCode::BAD_REQUEST);
            close_after(req.version(), &mut reply);
            return reply;
        }
        match self.mux.route(path) {
            Route::GraphQl => {}
            Route::Health => return with_type(StatusCode::OK, "text/plain", "ok"),
            Route::Redirect(to) => return redirect(req.method(), to, req.uri().query()),
            Route::NotFound => return plain_error(StatusCode::NOT_FOUND, "404 page not found"),
        }
        if req.method() == Method::POST {
            return self.execute(req).await;
        }
        if req.method() == Method::GET {
            // A WebSocket upgrade wins over GraphiQL (a browser's upgrade
            // request may well accept text/html).
            if ws::is_upgrade(req.headers()) {
                return ws::upgrade(self, req, peer);
            }
            let wants_html = first(req.headers(), header::ACCEPT).is_some_and(|v| contains(v, b"text/html"));
            if wants_html && (self.current)().cfg.server.graphiql {
                let mut reply = with_type(StatusCode::OK, "text/html; charset=utf-8", GRAPHIQL);
                let host = req.uri().authority().map(|a| a.as_str());
                let host = host.or_else(|| first(req.headers(), header::HOST).and_then(|h| h.to_str().ok()));
                if let Ok(csp) = HeaderValue::from_str(&graphiql_csp(host)) {
                    reply.headers_mut().insert(header::CONTENT_SECURITY_POLICY, csp);
                }
                return reply;
            }
        }
        json_error(StatusCode::METHOD_NOT_ALLOWED, "use POST for GraphQL requests")
    }

    async fn execute<B>(&self, req: Request<B>) -> Reply
    where
        B: Body,
        B::Error: Display,
    {
        // A browser sends a form or text/plain to any site without asking
        // it first (no CORS preflight): only a body declared JSON is read.
        if !is_json(req.headers()) {
            let message = "Content-Type must be application/json";
            return coded_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type", message);
        }
        let st = (self.current)();
        let (head, body) = req.into_parts();

        // Authenticate with the current verifier and resolve the role.
        let id = match auth::identify(&st, &head.headers).await {
            Ok(id) => Arc::new(id),
            Err(e) => return json_error(e.status, &e.message),
        };
        let Some(role) = st.roles.get(&id.role) else {
            return json_error(StatusCode::FORBIDDEN, &format!("no schema for role {}", id.role));
        };

        let bad = |message: &str| coded_error(StatusCode::BAD_REQUEST, CODE_BAD_REQUEST, message);
        let read = read_body(body);
        let read = match u64::try_from(st.cfg.server.read_timeout_seconds) {
            Ok(seconds) => match tokio::time::timeout(Duration::from_secs(seconds), read).await {
                Ok(read) => read,
                // The rest of the body is never read: the connection cannot
                // carry another request.
                Err(_) => {
                    let message =
                        format!("the request body did not arrive within {seconds}s (server.read_timeout_seconds)");
                    let mut reply = coded_error(StatusCode::REQUEST_TIMEOUT, "request_timeout", &message);
                    close_after(head.version, &mut reply);
                    return reply;
                }
            },
            Err(_) => read.await,
        };
        let (body, truncated) = match read {
            Ok(b) => b,
            Err(e) => return bad(&format!("invalid request body: {e}")),
        };
        let request = if body.iter().find(|c| !b" \t\r\n".contains(c)) == Some(&b'[') {
            Err("batched requests are not supported: send one operation per request".to_owned())
        } else {
            GraphqlRequest::from_body(&body, truncated).map_err(|e| format!("invalid request body: {e}"))
        };
        let request = match request {
            Ok(r) => r,
            Err(e) => {
                let mut reply = bad(&e);
                if truncated {
                    close_after(head.version, &mut reply);
                }
                return reply;
            }
        };
        drop(body);
        if request.query.trim().is_empty() {
            return bad("request has no query");
        }

        // Refused at once rather than queued: a waiting request would only
        // wait for the pooled connections the running ones hold.
        let Some(_running) = self.requests.enter(st.cfg.server.max_concurrent_requests) else {
            let message = "too many requests at once (server.max_concurrent_requests); retry shortly";
            let mut reply = coded_error(StatusCode::SERVICE_UNAVAILABLE, "too_many_requests", message);
            reply.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            return reply;
        };
        let started = Instant::now();
        let mut out = Vec::with_capacity(1024);
        match respond::prepare(&st, role, &request) {
            Ok(document) => {
                let op = Operation {
                    st: &st,
                    role,
                    id: &id,
                    document,
                    name: &request.operation_name,
                    variables: Arc::unwrap_or_clone(request.variables),
                };
                respond::run(op, &self.ext, &mut out).await;
            }
            Err(Rejected::Refused { code, message }) => return coded_error(StatusCode::BAD_REQUEST, code, &message),
            Err(Rejected::Invalid(errors)) => {
                respond::reject(&st, &id.role, &request.operation_name, started, errors, &mut out);
            }
        }
        out.push(b'\n');
        with_type(StatusCode::OK, "application/json", out)
    }
}

/// How much more of an oversized body is read (and dropped) before the
/// answer, and for how long: a client still sending would otherwise see its
/// connection reset instead of the error.
const DRAIN_BYTES: usize = 16 << 20;
const DRAIN_TIME: Duration = Duration::from_millis(500);

/// Reads the body, up to the limit; true when it goes on beyond that.
async fn read_body<B>(body: B) -> Result<(Bytes, bool), String>
where
    B: Body,
    B::Error: Display,
{
    let mut body = std::pin::pin!(body);
    // A body in one piece (the usual case) is not copied.
    let mut read = Bytes::new();
    let mut rest = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(mut data) = frame.map_err(|e| e.to_string())?.into_data() else { continue };
        let len = read.len() + rest.len();
        let room = MAX_BODY_BYTES - len;
        let truncated = data.remaining() > room;
        let chunk = data.copy_to_bytes(data.remaining().min(room));
        if len == 0 {
            read = chunk;
        } else {
            rest.extend_from_slice(&chunk);
        }
        if truncated {
            let drain = async {
                let mut left = DRAIN_BYTES;
                while let Some(Ok(frame)) = body.frame().await {
                    let n = frame.data_ref().map_or(0, Buf::remaining);
                    left = left.saturating_sub(n);
                    if left == 0 {
                        break;
                    }
                }
            };
            let _ = tokio::time::timeout(DRAIN_TIME, drain).await;
            return Ok((join(read, rest), true));
        }
    }
    Ok((join(read, rest), false))
}

fn join(first: Bytes, rest: Vec<u8>) -> Bytes {
    if rest.is_empty() { first } else { [&first[..], &rest].concat().into() }
}

/// The GraphQL requests being worked on (server.max_concurrent_requests).
#[derive(Default)]
pub(crate) struct InFlight(AtomicUsize);

impl InFlight {
    /// Counts one more request, unless `max` (below 0 = no limit) are
    /// running already.
    fn enter(&self, max: i64) -> Option<Entered<'_>> {
        let running = self.0.fetch_add(1, Relaxed);
        let entered = Entered(&self.0);
        usize::try_from(max).ok().is_none_or(|max| running < max).then_some(entered)
    }
}

/// One request of an [`InFlight`] count, until dropped.
pub(crate) struct Entered<'a>(&'a AtomicUsize);

impl Drop for Entered<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

/// Whether the body is declared JSON: `application/json` in any case, with
/// parameters (a charset) or without.
fn is_json(headers: &HeaderMap) -> bool {
    let Some(value) = first(headers, header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) else { return false };
    value.split(';').next().is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("application/json"))
}

/// The headers every response gets (a Content-Security-Policy already set
/// is kept): browsers must neither guess its type, keep it, frame it nor
/// tell other sites where it came from; with `hsts_max_age` (seconds, 0 =
/// none) also use only HTTPS from now on.
fn secure(headers: &mut HeaderMap, hsts_max_age: i64) {
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers.entry(header::CONTENT_SECURITY_POLICY).or_insert(HeaderValue::from_static(DEFAULT_CSP));
    if hsts_max_age > 0
        && let Ok(hsts) = HeaderValue::from_str(&format!("max-age={hsts_max_age}"))
    {
        headers.insert(header::STRICT_TRANSPORT_SECURITY, hsts);
    }
}

/// [`GRAPHIQL_CSP`] for a page served from `host`: the WebSocket goes to
/// the same host, over ws: or wss: (TLS may end at a proxy in front). A host
/// that is not a plain host[:port] is left out, so that it cannot add to the
/// policy.
pub(crate) fn graphiql_csp(host: Option<&str>) -> String {
    let plain = |h: &&str| !h.is_empty() && h.bytes().all(|c| c.is_ascii_alphanumeric() || b".-:[]".contains(&c));
    let sockets = host.filter(plain).map(|h| format!(" ws://{h} wss://{h}")).unwrap_or_default();
    let directives = GRAPHIQL_CSP
        .iter()
        .map(|d| if d.starts_with("connect-src ") { format!("{d}{sockets}") } else { (*d).to_owned() });
    directives.collect::<Vec<_>>().join("; ")
}

/// The CORS headers. The role header (jwt.role_header, fixed at startup like
/// the rest of the routing) is an allowed request header so browser clients
/// can select a role.
pub(crate) struct Cors {
    origins: Origins,
    allow_headers: HeaderValue,
}

impl Cors {
    pub fn new(cfg: &gqlgate_config::Cors, role_header: &str) -> Self {
        const HEADERS: &str = "Authorization, Content-Type";
        let with_role = format!("{HEADERS}, {role_header}");
        let allow_headers = HeaderValue::from_str(&with_role).ok().filter(|_| !role_header.is_empty());
        Self { origins: Origins::new(cfg), allow_headers: allow_headers.unwrap_or(HeaderValue::from_static(HEADERS)) }
    }

    fn allowed_origin(&self, headers: &HeaderMap) -> Option<HeaderValue> {
        first(headers, header::ORIGIN).filter(|o| !o.is_empty() && self.origins.contains(o)).cloned()
    }

    fn allow(&self, origin: HeaderValue, headers: &mut HeaderMap) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
        headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, self.allow_headers.clone());
        headers.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("POST, GET, OPTIONS"));
    }
}

/// server.cors.allowed_origins, compared as whole origins (scheme, host and
/// port), "*" allowing any.
pub(crate) struct Origins {
    all: bool,
    allowed: Vec<String>,
}

impl Origins {
    pub fn new(cfg: &gqlgate_config::Cors) -> Self {
        Self { all: cfg.allowed_origins.iter().any(|o| o == "*"), allowed: cfg.allowed_origins.clone() }
    }
    pub fn contains(&self, origin: &HeaderValue) -> bool {
        self.all || self.allowed.iter().any(|o| o.as_bytes() == origin.as_bytes())
    }
}

/// The first value of a header, the one Go's `Header.Get` returns.
pub(crate) fn first(headers: &HeaderMap, name: HeaderName) -> Option<&HeaderValue> {
    headers.get(name)
}

fn contains(v: &HeaderValue, part: &[u8]) -> bool {
    v.as_bytes().windows(part.len()).any(|w| w == part)
}

/// A response without a body.
pub(crate) fn status(code: StatusCode) -> Reply {
    let mut reply = Reply::default();
    *reply.status_mut() = code;
    reply
}

fn with_type(code: StatusCode, content_type: &'static str, body: impl Into<Bytes>) -> Reply {
    let mut reply = Response::new(Full::new(body.into()));
    *reply.status_mut() = code;
    reply.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    reply
}

/// A GraphQL-shaped error body, so clients can handle these failures with
/// the same code path as query errors.
pub(crate) fn json_error(status: StatusCode, message: &str) -> Reply {
    error_body(status, message, &status_code(status))
}

/// [`json_error`] with a more specific `extensions.code` than the status's.
pub(crate) fn coded_error(status: StatusCode, code: &str, message: &str) -> Reply {
    error_body(status, message, code)
}

fn error_body(status: StatusCode, message: &str, code: &str) -> Reply {
    let mut out = br#"{"errors":[{"message":"#.to_vec();
    write_json_str(message, &mut out);
    out.extend_from_slice(br#","extensions":{"code":"#);
    write_json_str(code, &mut out);
    out.extend_from_slice(
        b"}}]}
",
    );
    with_type(status, "application/json", out)
}

/// The `extensions.code` of a request refused before execution, when nothing
/// more specific applies: the status's reason phrase in snake case
/// ("bad_request", "unauthorized", "forbidden"). A WebSocket operation
/// refused for the same reason gets the same code.
pub(crate) fn status_code(status: StatusCode) -> String {
    let reason = status.canonical_reason().unwrap_or("error");
    reason
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == ' ')
        .map(|c| c.to_ascii_lowercase())
        .collect::<String>()
        .replace(' ', "_")
}

/// What Go's `http.Error` sends (its `X-Content-Type-Options: nosniff`
/// every response gets).
pub(crate) fn plain_error(code: StatusCode, message: &str) -> Reply {
    with_type(code, "text/plain; charset=utf-8", format!("{message}\n"))
}

fn redirect(method: &Method, mut to: String, query: Option<&str>) -> Reply {
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        to.push('?');
        to.push_str(q);
    }
    let mut reply = if method == Method::GET {
        let mut href = String::with_capacity(to.len());
        for c in to.chars() {
            match c {
                '&' => href.push_str("&amp;"),
                '<' => href.push_str("&lt;"),
                '>' => href.push_str("&gt;"),
                '"' => href.push_str("&#34;"),
                '\'' => href.push_str("&#39;"),
                c => href.push(c),
            }
        }
        let body = format!("<a href=\"{href}\">Temporary Redirect</a>.\n\n");
        with_type(StatusCode::TEMPORARY_REDIRECT, "text/html; charset=utf-8", body)
    } else if method == Method::HEAD {
        with_type(StatusCode::TEMPORARY_REDIRECT, "text/html; charset=utf-8", "")
    } else {
        status(StatusCode::TEMPORARY_REDIRECT)
    };
    if let Ok(to) = HeaderValue::from_str(&to) {
        reply.headers_mut().insert(header::LOCATION, to);
    }
    reply
}

/// Ends the connection after this response (HTTP/1 only: HTTP/2 has no such
/// header).
fn close_after(version: Version, reply: &mut Reply) {
    if version < Version::HTTP_2 {
        reply.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
}
