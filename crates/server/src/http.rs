//! The HTTP side: routing, CORS, GraphiQL and GraphQL over POST.

use std::fmt::Display;
use std::net::SocketAddr;
use std::sync::Arc;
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
                return with_type(StatusCode::OK, "text/html; charset=utf-8", GRAPHIQL);
            }
        }
        json_error(StatusCode::METHOD_NOT_ALLOWED, "use POST for GraphQL requests")
    }

    async fn execute<B>(&self, req: Request<B>) -> Reply
    where
        B: Body,
        B::Error: Display,
    {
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

        let bad = |message: &str| json_error(StatusCode::BAD_REQUEST, message);
        let (body, truncated) = match read_body(body).await {
            Ok(b) => b,
            Err(e) => return bad(&format!("invalid request body: {e}")),
        };
        let request = match GraphqlRequest::from_body(&body, truncated) {
            Ok(r) => r,
            Err(e) => {
                let mut reply = bad(&format!("invalid request body: {e}"));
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

        let started = Instant::now();
        let mut out = Vec::with_capacity(1024);
        match respond::prepare(&st, role, &request.query) {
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
            Err(Rejected::TooDeep(e)) => return bad(&e),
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
pub(crate) fn json_error(code: StatusCode, message: &str) -> Reply {
    let mut out = br#"{"errors":[{"message":"#.to_vec();
    write_json_str(message, &mut out);
    out.extend_from_slice(br#","extensions":{"code":"#);
    write_json_str(&status_code(code), &mut out);
    out.extend_from_slice(b"}}]}\n");
    with_type(code, "application/json", out)
}

/// The `extensions.code` of a request refused before execution: the status's
/// reason phrase in snake case ("bad_request", "unauthorized", "forbidden").
/// A WebSocket operation refused for the same reason gets the same code.
pub(crate) fn status_code(status: StatusCode) -> String {
    let reason = status.canonical_reason().unwrap_or("error");
    reason
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == ' ')
        .map(|c| c.to_ascii_lowercase())
        .collect::<String>()
        .replace(' ', "_")
}

/// What Go's `http.Error` sends.
pub(crate) fn plain_error(code: StatusCode, message: &str) -> Reply {
    let mut reply = with_type(code, "text/plain; charset=utf-8", format!("{message}\n"));
    reply.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    reply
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
