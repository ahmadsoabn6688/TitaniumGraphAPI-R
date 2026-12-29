use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};

use super::support::*;
use crate::ws::Timings;

const JSON: &str = "application/json";
const PLAIN: &str = "text/plain; charset=utf-8";

/// The body of a request refused with `status`.
fn error(status: u16, message: &str) -> String {
    let code = crate::http::status_code(hyper::StatusCode::from_u16(status).unwrap());
    format!("{{\"errors\":[{{\"message\":\"{message}\",\"extensions\":{{\"code\":\"{code}\"}}}}]}}\n")
}

#[tokio::test]
async fn answers_queries_and_errors_like_the_go_gateway() {
    let f = Fixture::new("").await;
    let a = f.post(r#"{"query":"{ role }"}"#).await;
    assert_eq!(a.parts(), (200, JSON, "{\"data\":{\"role\":\"anonymous\"}}\n"));
    assert_eq!(a.header("content-length"), a.body.len().to_string());
    let auth = format!("Bearer {}", f.token("viewer"));
    let a = f.request("POST", "/graphql?x=1", &[("authorization", &auth)], r#"{"query":"{ role }"}"#).await;
    assert_eq!(a.body, "{\"data\":{\"role\":\"viewer\"}}\n");

    for (body, status, want) in [
        ("", 400, error(400, "invalid request body: EOF")),
        ("{", 400, error(400, "invalid request body: unexpected EOF")),
        ("nope", 400, error(400, "invalid request body: invalid character 'o' in literal null (expecting 'u')")),
        (
            r#"{"query":1}"#,
            400,
            error(
                400,
                "invalid request body: json: cannot unmarshal number into Go struct field graphqlRequest.query of type string",
            ),
        ),
        ("{}", 400, error(400, "request has no query")),
        (r#"{"query":" \n "}"#, 400, error(400, "request has no query")),
        (
            r#"{"query":"query($n: Int) { echo(n: $n) }","variables":{"n":7}} ignored"#,
            200,
            "{\"data\":{\"echo\":7}}\n".into(),
        ),
        (
            r#"{"query":"query A { echo(n: 1) } query B { echo(n: 2) }","operationName":"B"}"#,
            200,
            "{\"data\":{\"echo\":2}}\n".into(),
        ),
        (
            r#"{"query":"query A { role } query B { role }"}"#,
            200,
            "{\"data\":null,\"errors\":[{\"message\":\"Must provide operation name if query contains multiple operations.\",\"locations\":[],\"extensions\":{\"code\":\"validation_failed\"}}]}\n".into(),
        ),
        (
            r#"{"query":"{ fail }"}"#,
            200,
            "{\"data\":{\"fail\":null},\"errors\":[{\"message\":\"try <again> & again\",\"locations\":[{\"line\":1,\"column\":3}],\"path\":[\"fail\"],\"extensions\":{\"code\":\"conflict\"}}]}\n".into(),
        ),
    ] {
        assert_eq!(f.post(body).await.parts(), (status, JSON, &*want), "{body}");
    }
    // Syntax and validation errors are results, not HTTP errors.
    for (query, want) in [("{ role", "Syntax Error"), ("{ nope }", "Cannot query field")] {
        for _ in 0..2 {
            let a = f.post(&format!(r#"{{"query":"{query}"}}"#)).await;
            assert!(a.status == 200 && a.body.starts_with("{\"data\":null,\"errors\":["), "{}", a.body);
            assert!(a.body.contains(want) && a.body.ends_with("}]}\n"), "{}", a.body);
        }
    }
    // Authentication comes before the body is looked at.
    let a = f.request("POST", "/graphql", &[("Authorization", "Basic x")], "{").await;
    assert_eq!(a.parts(), (401, JSON, &*error(401, "Authorization header is not a Bearer token")));
    let a = f.request("POST", "/graphql", &[("Authorization", "Bearer x")], "{").await;
    assert_eq!(a.status, 401);
}

#[tokio::test]
async fn routes_and_methods() {
    let f = Fixture::with(config("  graphiql: true\n", "")).await;
    assert_eq!(f.request("GET", "/healthz", &[], "").await.parts(), (200, "text/plain", "ok"));
    assert_eq!(f.request("POST", "/healthz", &[], "x").await.parts(), (200, "text/plain", "ok"));
    let a = f.request("HEAD", "/healthz", &[], "").await;
    assert_eq!((a.parts(), a.header("content-length")), ((200, "text/plain", ""), "2"));
    for path in ["/", "/nope", "/graphql/", "/graphql/x"] {
        let a = f.request("GET", path, &[], "").await;
        assert_eq!(a.parts(), (404, PLAIN, "404 page not found\n"), "{path}");
        assert_eq!(a.header("x-content-type-options"), "nosniff");
    }
    let a = f.request("GET", "/x/../graphql?a=1&b=2", &[], "").await;
    assert_eq!(a.header("location"), "/graphql?a=1&b=2");
    let link = "<a href=\"/graphql?a=1&amp;b=2\">Temporary Redirect</a>.\n\n";
    assert_eq!(a.parts(), (307, "text/html; charset=utf-8", link));
    let a = f.request("POST", "//graphql", &[], "{}").await;
    assert_eq!((a.parts(), a.header("location")), ((307, "", ""), "/graphql"));

    let not_allowed = error(405, "use POST for GraphQL requests");
    for method in ["GET", "PUT", "DELETE", "OPTIONS", "PATCH"] {
        let a = f.request(method, "/graphql", &[], "").await;
        assert_eq!(a.parts(), (405, JSON, &*not_allowed), "{method}");
        assert_eq!(a.header("vary"), "");
    }
    let html = [("Accept", "text/html,application/xhtml+xml")];
    let a = f.request("GET", "/graphql", &html, "").await;
    assert_eq!((a.status, a.header("content-type")), (200, "text/html; charset=utf-8"));
    assert!(a.body.contains("<title>GQL Gate</title>") && a.body.trim_end().ends_with("</html>"));
    // GraphiQL follows a reload.
    f.reload(&config("", ""), SUB_FIELDS);
    assert_eq!(f.request("GET", "/graphql", &html, "").await.status, 405);
}

/// With `jwt.role_header` set, that header selects the role and the default
/// `X-Gqlgate-Role` means nothing (Go: TestIdentifyRoleHeaderCustomName).
#[tokio::test]
async fn test_custom_role_header_replaces_the_default() {
    let mut cfg = config("", "");
    cfg.jwt.role_header = "X-Role".into();
    cfg.jwt.allowed_roles_claim = "roles".into();
    let f = Fixture::with(cfg).await;
    let claims = [("role", "viewer"), ("roles", "editor, anonymous"), ("sub", "1")];
    let token =
        gqlgate_auth::sign_token(&f.state().cfg.jwt, claims.into_iter().map(|(k, v)| (k.into(), v.into())).collect())
            .unwrap();
    let bearer = format!("Bearer {token}");
    let role = async |headers: &[(&str, &str)]| {
        let mut all = vec![("Authorization", bearer.as_str()), ("Content-Type", "application/json")];
        all.extend_from_slice(headers);
        f.request("POST", "/graphql", &all, r#"{"query": "{ role }"}"#).await.body.trim_end().to_owned()
    };
    assert_eq!(role(&[("X-Role", "anonymous")]).await, r#"{"data":{"role":"anonymous"}}"#);
    assert_eq!(role(&[("X-Gqlgate-Role", "anonymous")]).await, r#"{"data":{"role":"viewer"}}"#);
    assert_eq!(role(&[]).await, r#"{"data":{"role":"viewer"}}"#);
}

/// The role header must pass a CORS preflight, or browser clients could not
/// select a role.
#[tokio::test]
async fn test_cors_allows_role_header() {
    let mut cfg = config("  cors:\n    enabled: true\n    allowed_origins: [\"https://app.example\"]\n", "");
    cfg.jwt.role_header = "X-Role".into();
    let f = Fixture::with(cfg).await;
    let app = [("Origin", "https://app.example")];
    for (method, path, status) in
        [("OPTIONS", "/graphql", 204), ("OPTIONS", "/nope", 204), ("GET", "/nope", 404), ("POST", "/graphql", 400)]
    {
        let a = f.request(method, path, &app, "").await;
        assert_eq!(a.status, status);
        assert_eq!(a.header("access-control-allow-headers"), "Authorization, Content-Type, X-Role");
        assert_eq!(a.header("access-control-allow-origin"), "https://app.example");
        assert_eq!(a.header("access-control-allow-methods"), "POST, GET, OPTIONS");
        assert_eq!(a.header("vary"), "Origin");
    }
    for origin in ["https://evil.example", "http://app.example", ""] {
        let a = f.request("OPTIONS", "/graphql", &[("Origin", origin)], "").await;
        assert_eq!((a.status, a.header("access-control-allow-origin"), a.header("vary")), (204, "", ""));
    }
    let any = Fixture::with(config("  cors:\n    enabled: true\n    allowed_origins: [\"*\"]\n", "")).await;
    let a = any.request("OPTIONS", "/graphql", &[("Origin", "https://x.example")], "").await;
    assert_eq!(a.header("access-control-allow-origin"), "https://x.example");
}

#[tokio::test]
async fn limits_depth_body_and_response_size() {
    let mut cfg = config("  max_query_depth: 2\n", "");
    cfg.server.max_response_bytes = 40;
    let f = Fixture::with(cfg).await;
    let deep = "{ __schema { types { name } } }";
    // On a valid document (also when it is cached), and before validation.
    for query in [deep, deep, "{ a { b { nope } } }"] {
        let a = f.post(&format!(r#"{{"query":"{query}"}}"#)).await;
        assert_eq!(a.parts(), (400, JSON, &*error(400, "query depth 3 exceeds the configured maximum of 2")));
    }
    assert_eq!(f.post(r#"{"query":"{ role }"}"#).await.body, "{\"data\":{\"role\":\"anonymous\"}}\n");
    let a = f.post(r#"{"query":"{ role a: role b: role }"}"#).await;
    assert!(a.body.contains("bytes exceeds server.max_response_bytes (40)"), "{}", a.body);

    // The body limit is 1 MiB, wherever the JSON ends.
    let fits = format!(r#"{{"query":"{{ role }}{}"}}"#, " ".repeat((1 << 20) - 21));
    assert_eq!(fits.len(), (1 << 20) - 1);
    assert_eq!(f.post(&fits).await.status, 200);
    for extra in [100, 3 << 20] {
        let a = f.post(&format!(r#"{{"query":"{}"}}"#, " ".repeat((1 << 20) + extra))).await;
        assert_eq!(a.parts(), (400, JSON, &*error(400, "invalid request body: http: request body too large")));
        assert_eq!(a.header("connection"), "close");
    }
    assert_eq!(f.post(&(r#"{"query":"{ role }"}"#.to_string() + &" ".repeat(1 << 20))).await.status, 200);
}

#[tokio::test]
async fn repeated_queries_are_parsed_once() {
    let f = Fixture::new("").await;
    for _ in 0..3 {
        f.post(r#"{"query":"{ role }"}"#).await;
        f.post(r#"{"query":"{ nope }"}"#).await;
    }
    let st = f.state();
    assert_eq!(st.roles["anonymous"].documents.len(), 1);
    assert_eq!(st.roles["viewer"].documents.len(), 0);
}

#[tokio::test]
async fn the_query_timeout_bounds_the_execution() {
    let mut cfg = config("", "");
    cfg.database.query_timeout_seconds = 1;
    let f = Fixture::with(cfg).await;
    let start = Instant::now();
    let a = f.post(r#"{"query":"{ role hang }"}"#).await;
    let want = "{\"data\":null,\"errors\":[{\"message\":\"context deadline exceeded\",\"locations\":[],\"extensions\":{\"code\":\"timeout\"}}]}\n";
    assert_eq!(a.parts(), (200, JSON, want));
    assert!((900..3000).contains(&start.elapsed().as_millis()), "{:?}", start.elapsed());
    assert_eq!(f.probe.dropped.load(SeqCst), 1, "the execution must be stopped");
}

#[tokio::test]
async fn a_client_that_goes_away_stops_its_request() {
    let f = Fixture::new("").await;
    let mut s = TcpStream::connect(f.addr).await.unwrap();
    let body = r#"{"query":"{ hang }"}"#;
    let request = format!("POST /graphql HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    s.write_all(request.as_bytes()).await.unwrap();
    eventually(|| f.probe.hanging.load(SeqCst) == 1, || "not running".into()).await;
    drop(s);
    eventually(|| f.probe.dropped.load(SeqCst) == 1, || "running".into()).await;
}

#[tokio::test]
async fn slow_headers_time_out_but_idle_connections_do_not() {
    let f = Fixture::start(config("", ""), None, Timings::default(), Duration::from_millis(400)).await;
    let closed = async |s: &mut TcpStream| {
        let start = Instant::now();
        let n = timeout(Duration::from_secs(5), s.read(&mut [0; 16])).await.expect("not closed").unwrap_or(0);
        assert_eq!(n, 0);
        assert!(start.elapsed() < Duration::from_secs(2));
    };
    // Nothing sent at all, and a header that never ends.
    closed(&mut TcpStream::connect(f.addr).await.unwrap()).await;
    let mut s = TcpStream::connect(f.addr).await.unwrap();
    s.write_all(b"GET /healthz HTTP/1.1\r\nHost:").await.unwrap();
    closed(&mut s).await;

    // Kept alive, idle for longer than the limit, then used again.
    let mut s = TcpStream::connect(f.addr).await.unwrap();
    for _ in 0..3 {
        s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        let mut buf = [0; 1024];
        let n = timeout(Duration::from_secs(5), s.read(&mut buf)).await.unwrap().unwrap();
        assert!(buf[..n].starts_with(b"HTTP/1.1 200 OK") && buf[..n].ends_with(b"ok"));
        sleep(Duration::from_millis(700)).await;
    }
    s.write_all(b"GET /hea").await.unwrap();
    closed(&mut s).await;
}

/// HTTP/2 with prior knowledge, several requests on one connection.
#[tokio::test]
async fn speaks_h2c() {
    let f = Fixture::start(config("", ""), None, Timings::default(), Duration::from_millis(300)).await;
    let io = hyper_util::rt::TokioIo::new(TcpStream::connect(f.addr).await.unwrap());
    let exec = hyper_util::rt::TokioExecutor::new();
    let (mut client, connection) = hyper::client::conn::http2::handshake(exec, io).await.unwrap();
    tokio::spawn(connection);
    for _ in 0..3 {
        let body = Full::new(Bytes::from_static(br#"{"query":"{ role }"}"#));
        let uri = format!("http://{}/graphql", f.addr);
        let request = Request::builder().method(Method::POST).uri(uri).body(body).unwrap();
        let reply = client.send_request(request).await.unwrap();
        assert_eq!(reply.status(), 200);
        let body = reply.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, "{\"data\":{\"role\":\"anonymous\"}}\n");
        sleep(Duration::from_millis(400)).await; // idle beyond the header timeout
    }
}

/// `handle` works without a socket, for embedding.
#[tokio::test]
async fn handles_requests_without_a_connection() {
    let f = Fixture::new("").await;
    let body = Full::new(Bytes::from_static(br#"{"query":"{ role }"}"#));
    let request = Request::builder().method(Method::POST).uri("/graphql").body(body).unwrap();
    assert_eq!(f.server.handle(request).await.status(), 200);
    let upgrade = Request::get("/graphql")
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(f.server.handle(upgrade).await.status(), 501);
    assert_eq!(f.server.hub.usage(), (0, 0, 0, 0));
}

/// Shutdown lets requests in flight finish and refuses new connections.
#[tokio::test]
async fn shuts_down_gracefully() {
    let mut cfg = config("", "");
    cfg.database.query_timeout_seconds = 1;
    let mut f = Fixture::with(cfg).await;
    let mut idle = TcpStream::connect(f.addr).await.unwrap();
    idle.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
    assert!(idle.read(&mut [0; 1024]).await.unwrap() > 0);
    let serving = f.serving.take().unwrap();
    let (answer, ()) = tokio::join!(f.post(r#"{"query":"{ hang }"}"#), async {
        eventually(|| f.probe.hanging.load(SeqCst) == 1, || "not running".into()).await;
    });
    assert_eq!(answer.status, 200);
    let start = Instant::now();
    let probe = f.probe.clone();
    let addr = f.addr;
    let request = tokio::spawn(async move {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let body = r#"{"query":"{ hang }"}"#;
        let head = format!("POST /graphql HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n", body.len());
        s.write_all((head + body).as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    });
    eventually(|| probe.hanging.load(SeqCst) == 2, || "not running".into()).await;
    f.stop();
    timeout(Duration::from_secs(4), serving).await.expect("shutdown took too long").unwrap().unwrap();
    assert!(start.elapsed() > Duration::from_millis(800), "the request in flight was cut");
    assert!(request.await.unwrap().contains("context deadline exceeded"));
    assert_eq!(idle.read(&mut [0; 16]).await.unwrap_or(0), 0, "an idle connection is closed");
    assert!(TcpStream::connect(f.addr).await.is_err());
}

#[test]
fn refusals_are_coded_by_their_status() {
    for (status, code) in [
        (400, "bad_request"),
        (401, "unauthorized"),
        (403, "forbidden"),
        (405, "method_not_allowed"),
        (413, "payload_too_large"),
        (429, "too_many_requests"),
        (503, "service_unavailable"),
    ] {
        assert_eq!(crate::http::status_code(hyper::StatusCode::from_u16(status).unwrap()), code);
    }
}
