//! The WebSocket endpoint's limits and its reactions to a reload: pending vs
//! initialised connection caps, per-caller caps, the concurrent poll cap, the
//! Origin check, the init timeout and disabling by reload.

use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use tokio::time::sleep;

use super::support::*;
use crate::ws::Timings;

const HOUR: i64 = 3_600_000;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// The handshake compares the whole Origin with server.cors.allowed_origins:
/// an http page is not let in where only the https one is configured.
#[tokio::test]
async fn test_ws_origin_scheme_enforced() {
    let cors = "  cors:\n    enabled: true\n    allowed_origins: [\"https://app.example.com\"]\n";
    let f = Fixture::with(config(cors, "")).await;
    let own = format!("http://{}", f.addr);
    for (origin, want) in [
        ("https://app.example.com", None),
        ("http://app.example.com", Some(403)),
        ("https://evil.com", Some(403)),
        (&own, None), // same origin
        ("", None),   // not a browser
    ] {
        assert_eq!(f.try_dial("graphql-transport-ws", origin).await.err(), want, "Origin {origin:?}");
    }
}

/// Unauthenticated sockets count towards max_pending_connections only; the
/// max_connections cap is taken at connection_init, so they cannot lock
/// authenticated callers out.
#[tokio::test]
async fn test_ws_connection_limits() {
    let f = Fixture::new("    max_connections: 1\n    max_pending_connections: 2\n").await;
    let token = |sub: &str| f.token_for("viewer", sub, HOUR);
    let mut a = f.dial().await;
    let mut b = f.dial().await;
    // A third socket that has not initialised is one too many.
    assert_eq!(f.try_dial("graphql-transport-ws", "").await.err(), Some(503));
    a.send_init(&token("1")).await;
    assert_eq!(a.read().await, r#"{"type":"connection_ack"}"#);
    // a left the pending pool: a new socket may upgrade again.
    let mut c = f.dial().await;
    // max_connections (1) is taken by a: b's init is turned away with 1013.
    b.send_init(&token("2")).await;
    let want = "too many WebSocket connections (server.subscriptions.max_connections)";
    assert_eq!(b.wait_close().await, (1013, want.into()));
    // An anonymous socket never gets that far (no Subscription root).
    c.send_init("").await;
    assert_eq!(c.close_code().await, 4403);
    f.wait_usage((0, 1, 1, 1)).await;
    // Closing a frees its slot.
    a.ws.close(None).await.unwrap();
    f.wait_usage((0, 0, 0, 0)).await;
    f.init(&token("2")).await;
}

#[tokio::test]
async fn test_ws_per_identity_limits() {
    let f = Fixture::new("    max_connections_per_identity: 1\n    max_subscriptions_per_identity: 1\n").await;
    let mut one = f.init(&f.token_for("viewer", "1", HOUR)).await;
    // Another socket of the same caller: 1013.
    let mut w = f.dial().await;
    w.send_init(&f.token_for("viewer", "1", HOUR)).await;
    let (code, reason) = w.wait_close().await;
    assert!(code == 1013 && reason.contains("max_connections_per_identity"), "{code} {reason}");
    let mut two = f.init(&f.token_for("viewer", "2", HOUR)).await; // another caller is fine

    one.subscribe("a", "subscription { tick }").await;
    assert_eq!(message_for(&one.read().await, "a").0, "next");
    one.subscribe("b", "subscription { other }").await;
    let want = "too many operations for this caller (server.subscriptions.max_subscriptions_per_identity is 1)";
    assert_error(&one.read().await, "b", want);
    two.subscribe("b", "subscription { other }").await;
    assert_eq!(message_for(&two.read().await, "b").0, "next");
    // Completing frees the caller's slot, at once.
    one.complete("a").await;
    one.subscribe("c", "subscription { other }").await;
    assert_eq!(message_for(&one.read().await, "c").0, "next");
}

/// max_concurrent_polls bounds the executions running at once.
#[tokio::test]
async fn test_ws_concurrent_polls() {
    // -1 is the control: the test does see overlap.
    for (limit, want_max) in [("1", 1..=1), ("-1", 2..=4)] {
        let f = Fixture::new(&format!("    max_concurrent_polls: {limit}\n")).await;
        let mut w = f.init(&f.token("viewer")).await;
        for i in 0..4 {
            w.subscribe(&format!("s{i}"), "subscription { slow }").await;
        }
        for _ in 0..4 {
            assert!(w.read().await.contains(r#""type":"next""#));
        }
        let n = f.probe.max_inflight.load(SeqCst);
        assert!(want_max.contains(&n), "max_concurrent_polls {limit}: {n} executions at once");
    }
}

/// Disabling GraphQL over WebSocket by a reload closes the open sockets, idle
/// ones included, instead of letting them keep running operations.
#[tokio::test]
async fn test_ws_disabled_by_reload() {
    let f = Fixture::new("").await;
    let token = f.token("viewer");
    let on = f.state();
    let mut busy = f.init(&token).await;
    busy.subscribe("s", "subscription { tick }").await;
    busy.read().await;
    let mut idle = f.init(&token).await;

    f.reload(&config("", "    enabled: false\n"), SUB_FIELDS);
    let off = f.state();
    let disabled = (1001, "GraphQL over WebSocket is disabled (server.subscriptions.enabled)".to_string());
    assert_eq!(busy.wait_close().await, disabled);
    assert_eq!(idle.wait_close().await, disabled);

    // A query sent right after the reload on a socket opened before it gets
    // no data.
    f.set(on);
    let mut w = f.init(&token).await;
    f.set(off);
    w.subscribe("q", "{ role }").await;
    assert_eq!(w.next().await, Err(disabled));
}

/// A connection_init that arrived in time is not cut off by the init timeout
/// while its role lookup is still running.
#[tokio::test]
async fn test_ws_init_timeout_while_authenticating() {
    let slow = Arc::new(Lookup(|_| sleep(ms(1500))));
    let cfg = config("", "    connection_init_timeout_seconds: 1\n");
    let f = Fixture::start(cfg, Some(slow), Timings::default(), ms(10_000)).await;
    let mut w = f.dial().await;
    sleep(ms(500)).await;
    w.send_init(&f.token("viewer")).await;
    assert_eq!(w.read().await, r#"{"type":"connection_ack"}"#);
    // Without connection_init the timeout still applies.
    assert_eq!(f.dial().await.close_code().await, 4408);
}
