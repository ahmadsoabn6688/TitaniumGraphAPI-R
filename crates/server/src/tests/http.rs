use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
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

fn coded(code: &str, message: &str) -> String {
    format!("{{\"errors\":[{{\"message\":\"{message}\",\"extensions\":{{\"code\":\"{code}\"}}}}]}}\n")
}

fn bad(message: &str) -> String {
    coded("bad_request", message)
}

#[tokio::test]
async fn answers_queries_and_errors_like_the_go_gateway() {
    let f = Fixture::new("").await;
    let a = f.post(r#"{"query":"{ role }"}"#).await;
    assert_eq!(a.parts(), (200, JSON, "{\"data\":{\"role\":\"anonymous\"}}\n"));
    assert_eq!(a.header("content-length"), a.body.len().to_string());
    let auth = format!("Bearer {}", f.token("viewer"));
    let a = f.request("POST", "/graphql?x=1", &[("authorization", &auth), JSON_TYPE], r#"{"query":"{ role }"}"#).await;
    assert_eq!(a.body, "{\"data\":{\"role\":\"viewer\"}}\n");

    for (body, status, want) in [
        ("", 400, bad("invalid request body: EOF")),
        ("{", 400, bad("invalid request body: unexpected EOF")),
        ("nope", 400, bad("invalid request body: invalid character 'o' in literal null (expecting 'u')")),
        (
            r#"{"query":1}"#,
            400,
            bad(
                "invalid request body: json: cannot unmarshal number into Go struct field graphqlRequest.query of type string",
            ),
        ),
        ("{}", 400, bad("request has no query")),
        (r#"{"query":" \n "}"#, 400, bad("request has no query")),
        ("\"x\"", 400, bad("invalid request body: json: cannot unmarshal string into Go value of type server.graphqlRequest")),
        (r#" [{"query":"{ role }"}]"#, 400, bad("batched requests are not supported: send one operation per request")),
        ("[", 400, bad("batched requests are not supported: send one operation per request")),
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
    let a = f.request("POST", "/graphql", &[("Authorization", "Basic x"), JSON_TYPE], "{").await;
    assert_eq!(a.parts(), (401, JSON, &*error(401, "Authorization header is not a Bearer token")));
    let a = f.request("POST", "/graphql", &[("Authorization", "Bearer x"), JSON_TYPE], "{").await;
    assert_eq!(a.status, 401);
}

/// Only a body declared JSON is read: a browser sends the other kinds to
/// any site without a CORS preflight.
#[tokio::test]
async fn only_json_bodies_are_read() {
    let f = Fixture::new("").await;
    let query = r#"{"query":"{ role }"}"#;
    let unsupported = coded("unsupported_media_type", "Content-Type must be application/json");
    for content_type in [
        None,
        Some("text/plain"),
        Some("application/x-www-form-urlencoded"),
        Some("multipart/form-data; boundary=x"),
        Some("application/jsonp"),
        Some("application/graphql"),
        Some(""),
    ] {
        let headers: Vec<_> = content_type.map(|t| ("Content-Type", t)).into_iter().collect();
        let a = f.request("POST", "/graphql", &headers, query).await;
        assert_eq!(a.parts(), (415, JSON, &*unsupported), "{content_type:?}");
    }
    // Unauthenticated, too: nothing about the caller is looked at first.
    let a = f.request("POST", "/graphql", &[("Authorization", "Basic x")], query).await;
    assert_eq!(a.status, 415);
    for content_type in
        ["application/json", "Application/JSON", "application/json; charset=utf-8", " application/json ;x=y"]
    {
        let a = f.request("POST", "/graphql", &[("Content-Type", content_type)], query).await;
        assert_eq!(a.body, "{\"data\":{\"role\":\"anonymous\"}}\n", "{content_type}");
    }
}

/// Every response tells browsers not to sniff, cache, frame or refer to it.
#[tokio::test]
async fn sends_security_headers() {
    let f = Fixture::with(config("  graphiql: true\n", "")).await;
    let html = [("Accept", "text/html")];
    let answers = [
        f.post(r#"{"query":"{ role }"}"#).await,
        f.post("{").await,
        f.request("POST", "/graphql", &[], "{}").await,
        f.request("GET", "/graphql", &[], "").await,
        f.request("GET", "/healthz", &[], "").await,
        f.request("GET", "/nope", &[], "").await,
        f.request("GET", "/graphql", &html, "").await,
    ];
    for a in &answers {
        let headers =
            ["x-content-type-options", "cache-control", "referrer-policy", "x-frame-options"].map(|h| a.header(h));
        assert_eq!(headers, ["nosniff", "no-store", "no-referrer", "DENY"], "{}", a.body);
        assert_eq!(a.header("strict-transport-security"), "", "off by default");
    }
    for a in &answers[..6] {
        assert_eq!(a.header("content-security-policy"), "frame-ancestors 'none'");
    }
    // The GraphiQL page's own policy lets it load from esm.sh and connect
    // to this host only.
    let csp = answers[6].header("content-security-policy");
    assert!(csp.starts_with("default-src 'none'; script-src 'self' 'unsafe-inline' https://esm.sh;"), "{csp}");
    assert!(csp.contains("; connect-src 'self' https://esm.sh ws://gw.example wss://gw.example;"), "{csp}");
    assert!(csp.contains("; frame-ancestors 'none'"), "{csp}");

    let mut cfg = config("  hsts_max_age_seconds: 31536000\n", "");
    cfg.server.graphiql = true;
    f.reload(&cfg, SUB_FIELDS);
    assert_eq!(f.request("GET", "/healthz", &[], "").await.header("strict-transport-security"), "max-age=31536000");
}

#[test]
fn graphiql_csp_takes_only_plain_hosts() {
    let connect = |host| {
        let csp = crate::http::graphiql_csp(host);
        csp.split("; ").find(|d| d.starts_with("connect-src")).unwrap().to_owned()
    };
    assert_eq!(
        connect(Some("localhost:8080")),
        "connect-src 'self' https://esm.sh ws://localhost:8080 wss://localhost:8080"
    );
    assert_eq!(connect(Some("[::1]:80")), "connect-src 'self' https://esm.sh ws://[::1]:80 wss://[::1]:80");
    for bad in [None, Some(""), Some("x; script-src *"), Some("a b"), Some("évil")] {
        assert_eq!(connect(bad), "connect-src 'self' https://esm.sh", "{bad:?}");
    }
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
        [("OPTIONS", "/graphql", 204), ("OPTIONS", "/nope", 204), ("GET", "/nope", 404), ("POST", "/graphql", 415)]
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
    cfg.server.max_response_bytes = Some(40);
    let f = Fixture::with(cfg).await;
    let deep = "{ __schema { types { name } } }";
    // On a valid document (also when it is cached), and before validation.
    for query in [deep, deep, "{ a { b { nope } } }"] {
        let a = f.post(&format!(r#"{{"query":"{query}"}}"#)).await;
        let too_deep = coded("query_too_complex", "query depth 3 exceeds the configured maximum of 2");
        assert_eq!(a.parts(), (400, JSON, &*too_deep));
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
        assert_eq!(a.parts(), (400, JSON, &*bad("invalid request body: http: request body too large")));
        assert_eq!(a.header("connection"), "close");
    }
    assert_eq!(f.post(&(r#"{"query":"{ role }"}"#.to_string() + &" ".repeat(1 << 20))).await.status, 200);
}

/// server.max_operations and max_aliases (the test schemas read no
/// database, so they cost nothing: the e2e suite covers max_query_cost).
#[tokio::test]
async fn limits_operations_and_aliases() {
    let f = Fixture::with(config("  max_operations: 2\n  max_aliases: 2\n", "")).await;
    let too_complex = |message: &str| coded("query_too_complex", message);
    let a = f.post(r#"{"query":"query A { role } query B { role } query C { role }","operationName":"A"}"#).await;
    assert_eq!(a.parts(), (400, JSON, &*too_complex("document has 3 operations, more than server.max_operations (2)")));
    let a = f.post(r#"{"query":"query A { role } query B { a: role }","operationName":"A"}"#).await;
    assert_eq!(a.body, "{\"data\":{\"role\":\"anonymous\"}}\n");

    let three = r#"{"query":"{ ...F c: role } fragment F on Query { a: role b: role }"}"#;
    let want = too_complex("query has 3 aliased fields, more than server.max_aliases (2)");
    for _ in 0..2 {
        assert_eq!(f.post(three).await.parts(), (400, JSON, &*want), "also once the document is cached");
    }
    // Only the operation that runs counts.
    let a =
        f.post(r#"{"query":"query A { a: role b: role } query B { a: role b: role c: role }","operationName":"A"}"#);
    assert_eq!(a.await.status, 200);
    // Over a WebSocket too.
    let mut cfg = config("  max_aliases: 2\n", "");
    cfg.server.subscriptions.enabled = Some(true);
    let f = Fixture::with(cfg).await;
    let mut w = f.init(&f.token("viewer")).await;
    w.subscribe("1", "{ a: role b: role c: role }").await;
    assert_error(&w.read().await, "1", r#""extensions":{"code":"query_too_complex"}"#);
}

/// server.max_concurrent_requests: one more is refused at once.
#[tokio::test]
async fn limits_concurrent_requests() {
    let mut cfg = config("  max_concurrent_requests: 1\n", "");
    cfg.database.query_timeout_seconds = 2;
    let f = Fixture::with(cfg).await;
    let hanging = f.post(r#"{"query":"{ hang }"}"#);
    let (hung, ()) = tokio::join!(hanging, async {
        eventually(|| f.probe.hanging.load(SeqCst) == 1, || "not running".into()).await;
        let a = f.post(r#"{"query":"{ role }"}"#).await;
        let busy =
            coded("too_many_requests", "too many requests at once (server.max_concurrent_requests); retry shortly");
        assert_eq!((a.parts(), a.header("retry-after")), ((503, JSON, &*busy), "1"));
        // Health checks are not GraphQL requests.
        assert_eq!(f.request("GET", "/healthz", &[], "").await.status, 200);
    });
    assert!(hung.body.contains("context deadline exceeded"));
    assert_eq!(f.post(r#"{"query":"{ role }"}"#).await.status, 200, "the slot is free again");
}

/// server.read_timeout_seconds: a body that does not arrive in time.
#[tokio::test]
async fn slow_bodies_time_out() {
    let f = Fixture::with(config("  read_timeout_seconds: 1\n", "")).await;
    let mut s = TcpStream::connect(f.addr).await.unwrap();
    let head = "POST /graphql HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{";
    s.write_all(head.as_bytes()).await.unwrap();
    let start = Instant::now();
    let mut out = String::new();
    timeout(Duration::from_secs(5), s.read_to_string(&mut out)).await.expect("not answered").unwrap();
    assert!((900..3000).contains(&start.elapsed().as_millis()), "{:?}", start.elapsed());
    let a = Answer::parse(&out);
    let late = coded("request_timeout", "the request body did not arrive within 1s (server.read_timeout_seconds)");
    assert_eq!((a.parts(), a.header("connection")), ((408, JSON, &*late), "close"));
}

/// server.max_connections: further clients wait until a connection ends.
#[tokio::test]
async fn limits_connections() {
    let f = Fixture::with(config("  max_connections: 1\n", "")).await;
    let mut first = TcpStream::connect(f.addr).await.unwrap();
    first.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
    assert!(first.read(&mut [0; 1024]).await.unwrap() > 0);
    let second = tokio::spawn({
        let addr = f.addr;
        async move {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await.unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
            out
        }
    });
    sleep(Duration::from_millis(300)).await;
    assert!(!second.is_finished(), "served beyond the limit");
    drop(first);
    let out = timeout(Duration::from_secs(5), second).await.expect("never served").unwrap();
    assert!(out.starts_with("HTTP/1.1 200 OK"), "{out}");
}

/// server.introspection off: no __schema or __type, no names in "Did you
/// mean", over HTTP and WebSocket; a role can turn it back on.
#[tokio::test]
async fn introspection_can_be_turned_off() {
    let mut cfg = config("  introspection: false\n", "");
    cfg.roles.get_mut("viewer").unwrap().get_or_insert_default().introspection = Some(true);
    let f = Fixture::with(cfg).await;
    let disabled = coded("introspection_disabled", "introspection (__schema, __type) is disabled for this role");
    for query in [
        "{ __schema { queryType { name } } }",
        r#"{ __type(name: \"Query\") { name } }"#,
        "{ role ...F } fragment F on Query { __schema { types { name } } }",
    ] {
        for _ in 0..2 {
            let a = f.post(&format!(r#"{{"query":"{query}"}}"#)).await;
            assert_eq!(a.parts(), (400, JSON, &*disabled), "{query}");
        }
    }
    assert_eq!(
        f.post(r#"{"query":"{ __typename role }"}"#).await.body,
        "{\"data\":{\"__typename\":\"Query\",\"role\":\"anonymous\"}}\n"
    );
    let a = f.post(r#"{"query":"{ rol }"}"#).await;
    assert!(a.body.contains(r#"Cannot query field \"rol\" on type \"Query\".""#), "{}", a.body);

    // The viewer role may.
    let auth = format!("Bearer {}", f.token("viewer"));
    let viewer = async |query: &str| {
        let body = format!(r#"{{"query":"{query}"}}"#);
        f.request("POST", "/graphql", &[("Authorization", &auth), JSON_TYPE], &body).await.body
    };
    assert!(viewer("{ __schema { queryType { name } } }").await.starts_with("{\"data\":{\"__schema\""));
    assert!(viewer("{ rol }").await.contains(r#"Did you mean \"role\"?"#));
    // A reload that turns it off for the viewer is not bypassed by the
    // cached response.
    let mut cfg = config("  introspection: false\n", "");
    cfg.server.subscriptions.enabled = Some(true);
    f.reload(&cfg, SUB_FIELDS);
    let a = viewer("{ __schema { queryType { name } } }").await;
    assert!(a.contains("introspection_disabled"), "{a}");
    let mut w = f.init(&f.token("viewer")).await;
    w.subscribe("1", "{ __schema { queryType { name } } }").await;
    assert_error(&w.read().await, "1", "introspection_disabled");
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
    let request = format!(
        "POST /graphql HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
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
        let request = Request::post(uri).header(JSON_TYPE.0, JSON_TYPE.1).body(body).unwrap();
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
    let request = Request::post("/graphql").header(JSON_TYPE.0, JSON_TYPE.1).body(body).unwrap();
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
        let head = format!(
            "POST /graphql HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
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
