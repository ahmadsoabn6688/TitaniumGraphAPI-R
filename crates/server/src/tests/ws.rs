//! Protocol tests for the graphql-transport-ws endpoint: a Subscription root
//! whose `tick` field reads a counter the test controls.

use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};

use futures::SinkExt;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;

use super::support::*;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[tokio::test]
async fn test_ws_live_query_pushes_only_changes() {
    let f = Fixture::new("    poll_interval_ms: 1000\n").await;
    let mut w = f.init(&f.token("viewer")).await;
    w.subscribe("s", "subscription { tick }").await;
    assert_eq!(w.read().await, next_message("s", r#"{"data":{"tick":0}}"#));
    w.quiet(ms(200)).await; // ~10 polls, nothing changed
    f.probe.counter.store(7, SeqCst);
    assert_eq!(w.read().await, next_message("s", r#"{"data":{"tick":7}}"#));
    w.complete("s").await;
    sleep(ms(50)).await;
    f.probe.counter.store(8, SeqCst);
    w.quiet(ms(200)).await;

    // A query runs once: next + complete.
    w.subscribe("q", "{ role }").await;
    assert_eq!(w.read().await, next_message("q", r#"{"data":{"role":"viewer"}}"#));
    assert_eq!(w.read().await, r#"{"id":"q","type":"complete"}"#);
    // Validation errors end the operation with an error message.
    for (query, want) in [
        ("subscription { tick other }", "a subscription must select exactly one root field (got 2)"),
        ("subscription { nope }", "nope"),
        ("subscription { tick", "Syntax Error"),
        ("mutation { x }", "role viewer has no mutations"),
        (" ", "request has no query"),
        ("query A { role } query B { role }", "Must provide operation name"),
    ] {
        w.subscribe("bad", query).await;
        assert_error(&w.read().await, "bad", want);
    }
    // ping -> pong.
    w.send(r#"{"type":"ping","payload":{"x":1}}"#).await;
    assert_eq!(w.read().await, r#"{"type":"pong"}"#);
    // Execution errors are results.
    w.subscribe("e", "{ fail }").await;
    assert!(w.read().await.contains(r#""payload":{"data":{"fail":null},"errors":["#));
    w.read().await; // complete
    // Variables and the operation name.
    w.send(r#"{"id":"v","type":"subscribe","payload":{"query":"query A { role } query B($n: Int) { echo(n: $n) }","operationName":"B","variables":{"n":3}}}"#).await;
    assert_eq!(w.read().await, next_message("v", r#"{"data":{"echo":3}}"#));
}

#[tokio::test]
async fn test_ws_authentication() {
    let f = Fixture::new("").await;
    // The viewer runs queries over the socket too.
    let mut w = f.init(&f.token("viewer")).await;
    w.subscribe("q", "{ role }").await;
    assert_eq!(w.read().await, next_message("q", r#"{"data":{"role":"viewer"}}"#));

    // No token: the anonymous role, which has no Subscription root, so
    // nothing to hold a socket for: refused like a bad token (4403).
    for (token, want) in [
        (String::new(), "Forbidden: role anonymous has no subscriptions"),
        ("garbage".into(), "Forbidden: invalid token: "),
        (f.token_for("viewer", "1", -3_600_000), "Forbidden: invalid token: "),
        (f.token("root"), "Forbidden: role \"root\" is not configured"),
    ] {
        let mut w = f.dial().await;
        w.send_init(&token).await;
        let (code, reason) = w.wait_close().await;
        assert!(code == 4403 && reason.starts_with(want), "{token}: {code} {reason}");
    }

    // subscribe before connection_init: 4401.
    let mut w = f.dial().await;
    w.subscribe("s", "subscription { tick }").await;
    assert_eq!(w.wait_close().await, (4401, "Unauthorized".into()));

    // The token expires while the socket is open: 4401.
    let mut w = f.init(&f.token_for("viewer", "1", 2500)).await;
    w.subscribe("s", "subscription { tick }").await;
    w.read().await;
    let start = Instant::now();
    assert_eq!(w.wait_close().await, (4401, "Token expired".into()));
    assert!(start.elapsed() > ms(1000), "closed after {:?}, before the token expired", start.elapsed());
}

/// Non-browser clients may authenticate with the upgrade request.
#[tokio::test]
async fn upgrade_headers_authenticate_too() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let f = Fixture::new("").await;
    let mut r = format!("ws://{}/graphql", f.addr).into_client_request().unwrap();
    r.headers_mut().insert("authorization", format!("Bearer {}", f.token("viewer")).parse().unwrap());
    r.headers_mut().insert("sec-websocket-protocol", "graphql-transport-ws".parse().unwrap());
    let mut w = f.dial_request(r).await.unwrap();
    w.send(r#"{"type":"connection_init"}"#).await;
    assert_eq!(w.read().await, r#"{"type":"connection_ack"}"#);
}

#[tokio::test]
async fn test_ws_protocol_violations() {
    let f = Fixture::new("    connection_init_timeout_seconds: 1\n    max_subscriptions_per_connection: 1\n").await;
    let token = f.token("viewer");

    let mut w = f.dial().await; // never initialises
    assert_eq!(w.wait_close().await, (4408, "Connection initialisation timeout".into()));

    for (message, want) in [
        (r#"{"type":"connection_init"}"#, (4429, "Too many initialisation requests")),
        (r#"{"type":"bogus"}"#, (4400, "Invalid message received: unknown type bogus")),
        ("nope", (4400, "Invalid message received")),
        ("{}", (4400, "Invalid message received")),
        ("[]", (4400, "Invalid message received")),
        (r#"{"type":"subscribe","id":5}"#, (4400, "Invalid message received")),
        (r#"{"type":"subscribe","payload":{}}"#, (4400, "Invalid message received: subscribe without id")),
        (r#"{"type":"subscribe","id":"a"}"#, (4400, "Invalid message received: unexpected end of JSON input")),
    ] {
        let mut w = f.init(&token).await;
        w.send(message).await;
        assert_eq!(w.wait_close().await, (want.0, want.1.into()), "{message}");
    }
    let mut w = f.dial().await;
    w.send(r#"{"type":"connection_init","payload":[1]}"#).await;
    let want = "Invalid message received: connection_init payload must be an object";
    assert_eq!(w.wait_close().await, (4400, want.into()));
    let mut w = f.init(&token).await;
    w.ws.send(Message::binary(vec![1])).await.unwrap();
    assert_eq!(w.wait_close().await, (4400, "Invalid message received: binary frames are not supported".into()));

    let mut w = f.init(&token).await;
    w.subscribe("a", "subscription { tick }").await;
    w.read().await;
    w.subscribe("b", "subscription { tick }").await;
    let want = "too many operations on this connection (server.subscriptions.max_subscriptions_per_connection is 1)";
    assert_error(&w.read().await, "b", want);
    w.subscribe("a", "subscription { tick }").await;
    assert_eq!(w.wait_close().await, (4409, "Subscriber for a already exists".into()));
}

/// Raw upgrade requests: what the handshake answers.
#[tokio::test]
async fn upgrade_responses() {
    let f = Fixture::new("").await;
    let upgrade = |extra: &str| {
        format!(
            "GET /graphql HTTP/1.1\r\nHost: x\r\nConnection: keep-alive, Upgrade\r\nUpgrade: WebSocket\r\n\
             Accept: text/html\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{extra}\r\n"
        )
    };
    let answer = |raw: String| {
        let (head, rest) = raw.split_once("\r\n\r\n").unwrap();
        (Answer::parse(&format!("{head}\r\n\r\n")), rest.to_string())
    };
    // The legacy protocol is not spoken: 4406 after the upgrade. (The client
    // never answers the close frame, so the socket is cut after a while.)
    let legacy = "Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: graphql-ws\r\n";
    let raw = {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(f.addr).await.unwrap();
        s.write_all(upgrade(legacy).as_bytes()).await.unwrap();
        let mut out = Vec::new();
        while !out.ends_with(b"acceptable") {
            assert!(timeout(ms(5000), s.read_buf(&mut out)).await.unwrap().unwrap() > 0);
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    let (a, frames) = answer(raw);
    assert_eq!((a.status, a.header("upgrade"), a.header("connection")), (101, "websocket", "Upgrade"));
    // The close frame: 0x88 (read lossily as U+FFFD), the payload length,
    // code 4406 (0x11 0x36) and the reason.
    let reason = "Subprotocol not acceptable";
    let length = char::from(u8::try_from(2 + reason.len()).unwrap());
    assert!(frames.ends_with(&format!("\u{fffd}{length}\u{11}6{reason}")), "close frame: {:?}", frames.as_bytes());
    assert_eq!(a.header("sec-websocket-accept"), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    assert_eq!(a.header("sec-websocket-protocol"), "");
    // Not a proper handshake.
    let close = "Connection: close\r\n";
    let (a, body) = answer(f.raw(upgrade(close)).await);
    assert_eq!((a.status, a.header("sec-websocket-version")), (400, "13"));
    assert_eq!(body, "unsupported WebSocket protocol version (only 13 is supported): \"\"\n");
    f.wait_usage((0, 0, 0, 0)).await;
}

#[tokio::test]
async fn test_ws_hot_reload_revalidates() {
    let f = Fixture::new("").await;
    let mut w = f.init(&f.token("viewer")).await;
    w.subscribe("s", "subscription { tick }").await;
    w.read().await;
    w.subscribe("o", "subscription { other }").await;
    w.read().await;
    // The new generation drops tick: that subscription ends with an error,
    // the other keeps running (and, unchanged, stays silent).
    let mut cfg = (*f.state().cfg).clone();
    f.reload(&cfg, &["other"]);
    assert_error(&w.read().await, "s", "tick");
    w.quiet(ms(1500)).await;
    // A generation whose verifier no longer accepts the token closes the
    // socket with 4403.
    cfg.jwt.secret = "x".repeat(40);
    f.reload(&cfg, &["other"]);
    let (code, reason) = w.wait_close().await;
    assert!(code == 4403 && reason.starts_with("Forbidden: "), "{code} {reason}");
}

#[tokio::test]
async fn test_ws_disabled_and_shutdown() {
    let f = Fixture::new("    enabled: false\n").await;
    assert_eq!(f.try_dial("graphql-transport-ws", "").await.err(), Some(400));

    let mut f = Fixture::new("").await;
    let mut w = f.init(&f.token("viewer")).await;
    w.subscribe("s", "subscription { tick }").await;
    w.read().await;
    let mut pending = f.dial().await;
    let server = f.server.clone();
    let shutdown = tokio::spawn(async move { server.shutdown(ms(5000)).await });
    assert_eq!(w.wait_close().await, (1001, "server shutting down".into()));
    assert_eq!(pending.wait_close().await, (1001, "server shutting down".into()));
    assert!(shutdown.await.unwrap(), "all connections ended in time");
    assert_eq!(f.server.hub.usage(), (0, 0, 0, 0));
    assert_eq!(f.try_dial("graphql-transport-ws", "").await.err(), Some(503));
    // The listener's shutdown is the same one.
    f.stop();
    timeout(ms(4000), f.serving.take().unwrap()).await.unwrap().unwrap().unwrap();
}

/// A client that stops answering WebSocket pings is disconnected; one that
/// answers them stays.
#[tokio::test]
async fn test_ws_ping_timeout() {
    let f = Fixture::new("    keepalive_seconds: 1\n    ping_timeout_seconds: 1\n").await;
    let mut good = f.init(&f.token("viewer")).await;
    let mut w = f.init(&f.token("viewer")).await;
    // Not reading means pings go unanswered.
    good.quiet(ms(3500)).await;
    assert_eq!(w.wait_close().await, (1008, "ping timeout".into()));
    good.quiet(ms(100)).await;
}

/// The client's own close is answered, and everything it held is freed.
#[tokio::test]
async fn the_client_closes() {
    let f = Fixture::new("").await;
    let mut w = f.init(&f.token("viewer")).await;
    w.subscribe("h", "subscription { hang }").await;
    eventually(|| f.probe.hanging.load(SeqCst) == 1, || "not running".into()).await;
    let frame = tokio_tungstenite::tungstenite::protocol::CloseFrame { code: 1000.into(), reason: "bye".into() };
    w.ws.close(Some(frame)).await.unwrap();
    assert_eq!(w.wait_close().await, (1000, "bye".into()));
    f.wait_usage((0, 0, 0, 0)).await;
    assert_eq!(f.probe.dropped.load(SeqCst), 1);

    // Vanishing without a word is noticed as well.
    let mut w = f.init(&f.token("viewer")).await;
    w.subscribe("h", "subscription { hang }").await;
    eventually(|| f.probe.hanging.load(SeqCst) == 2, || "not running".into()).await;
    drop(w);
    f.wait_usage((0, 0, 0, 0)).await;
    assert_eq!(f.probe.dropped.load(SeqCst), 2);
}

/// Messages are limited to 1 MiB like HTTP bodies.
#[tokio::test]
async fn messages_have_a_size_limit() {
    let f = Fixture::new("").await;
    let mut w = f.init(&f.token("viewer")).await;
    let query = format!("{{ role }}{}", " ".repeat(1_000_000));
    w.subscribe("big", &query).await;
    assert_eq!(w.read().await, next_message("big", r#"{"data":{"role":"viewer"}}"#));
    w.read().await; // complete
    w.subscribe("big", &query.repeat(2)).await;
    assert_eq!(w.close_code().await, 1009);
}
