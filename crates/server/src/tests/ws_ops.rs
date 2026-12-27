//! Operation lifecycle and fairness: re-checks inside the execution limiter,
//! ids reused after complete, slow clients, and shutdown with clients that
//! never finish the close handshake.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering::SeqCst};
use std::time::{Duration, Instant};

use tokio::time::{sleep, timeout};

use super::support::*;
use crate::ws::Timings;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A query sent over a socket takes one slot per root field (capped at
/// max_parallel_root_fields), and waits for slots no longer than the query
/// timeout: then it ends with a "server busy" error instead of hanging.
#[tokio::test]
async fn test_ws_query_weight_and_busy() {
    let mut cfg = config("", "    max_concurrent_polls: 2\n");
    cfg.server.max_parallel_root_fields = 4;
    cfg.database.query_timeout_seconds = 1;
    let f = Fixture::with(cfg).await;
    let mut w = f.init(&f.token("viewer")).await;
    // Hold one of the two slots: a one-field query (weight 1) still runs.
    let held = f.server.hub.polls.acquire(1).await;
    w.subscribe("q1", "{ role }").await;
    assert_eq!(message_for(&w.read().await, "q1").0, "next");
    w.read().await; // complete
    // A two-field query needs both slots: it waits, then gives up.
    let start = Instant::now();
    w.subscribe("q2", "{ a: role b: role }").await;
    let want = "server busy: no free execution slot within 1s (server.subscriptions.max_concurrent_polls); try again";
    assert_error(&w.read().await, "q2", want);
    assert!((900..4000).contains(&start.elapsed().as_millis()), "busy after {:?}", start.elapsed());
    drop(held);
    w.subscribe("q3", "{ a: role b: role }").await;
    assert_eq!(message_for(&w.read().await, "q3").0, "next");
}

/// A re-check that looks the role up takes a max_concurrent_polls slot, so a
/// reload cannot make every socket hit the database at once; a re-check that
/// times out is retried (nothing runs meanwhile) instead of closing the
/// socket.
#[tokio::test]
async fn test_ws_reauth_inside_limiter() {
    let calls = Arc::new(AtomicI64::new(0));
    let resolver = {
        let calls = calls.clone();
        Arc::new(Lookup(move |_| {
            calls.fetch_add(1, SeqCst);
            std::future::ready(())
        }))
    };
    let cfg = config("", "    max_concurrent_polls: 1\n");
    let timings = Timings { auth: ms(300), ..Default::default() };
    let f = Fixture::start(cfg.clone(), Some(resolver), timings, ms(10_000)).await;
    let mut w = f.init(&f.token("viewer")).await;
    w.subscribe("s", "subscription { tick }").await;
    w.read().await;
    let before = calls.load(SeqCst);

    // Take the only slot, then reload: the re-check cannot look the role up
    // until the slot is free.
    let held = f.server.hub.polls.acquire(1).await;
    f.reload(&cfg, SUB_FIELDS);
    f.probe.counter.fetch_add(1, SeqCst);
    w.quiet(ms(800)).await; // more than one auth timeout: retried, not closed
    assert_eq!(calls.load(SeqCst), before, "role lookups ran without a slot");
    // An operation started meanwhile is told so.
    w.subscribe("q", "{ role }").await;
    assert_error(&w.read().await, "q", "the connection could not be re-authenticated just now");
    drop(held);
    assert_eq!(w.read().await, next_message("s", r#"{"data":{"tick":1}}"#));
    assert!(calls.load(SeqCst) > before, "the re-check never looked the role up");
}

/// Re-checks that keep timing out close the connection after all.
#[tokio::test]
async fn reauthentication_does_not_time_out_forever() {
    let cfg = config("", "    max_concurrent_polls: 1\n    reauth_interval_seconds: 1\n");
    let timings = Timings { auth: ms(100), reauth_grace: ms(300), ..Default::default() };
    let f = Fixture::start(cfg.clone(), None, timings, ms(10_000)).await;
    let mut w = f.init(&f.token("viewer")).await;
    w.subscribe("s", "subscription { tick }").await;
    w.read().await;
    let _held = f.server.hub.polls.acquire(1).await;
    f.reload(&cfg, SUB_FIELDS);
    assert_eq!(w.wait_close().await, (4403, "Forbidden: context deadline exceeded".into()));
}

/// A role lookup that now yields another role ends the connection.
#[tokio::test]
async fn a_changed_role_closes_the_connection() {
    let f = Fixture::new("    reauth_interval_seconds: 1\n").await;
    let mut w = f.init(&f.token("viewer")).await;
    let cfg = f.state().cfg.clone();
    w.subscribe("s", "subscription { tick }").await;
    w.read().await;
    let conn = f.server.hub.connections().pop().unwrap();
    conn.pretend_role("editor").await;
    f.reload(&cfg, SUB_FIELDS);
    let want = "Forbidden: the role changed from editor to viewer; reconnect";
    assert_eq!(w.wait_close().await, (4403, want.into()));
}

/// Once the server has processed a client's complete, nothing more is sent
/// under that id, even when a message of the old operation was being written
/// at that moment and the client reuses the id at once.
#[tokio::test]
async fn test_ws_no_send_after_complete() {
    let f = Fixture::new("").await;
    let mut w = f.init(&f.token("viewer")).await;
    w.subscribe("x", "subscription { tick }").await;
    w.read().await;
    let conn = f.server.hub.connections().pop().unwrap();
    // The old operation is mid-write: complete must wait for it.
    let writer = conn.hold_writer().await;
    f.probe.counter.fetch_add(1, SeqCst);
    sleep(ms(100)).await; // it has a new result to send
    w.complete("x").await;
    w.subscribe("x", "subscription { other }").await;
    sleep(ms(100)).await;
    assert!(!conn.ops.lock().by_id.contains_key("x"), "the id was reused before the old write finished");
    assert_eq!(conn.ops.lock().running, 1);
    drop(writer);
    assert_eq!(w.read().await, next_message("x", r#"{"data":{"tick":1}}"#));
    assert_eq!(w.read().await, next_message("x", r#"{"data":{"other":1}}"#));
    f.probe.counter.fetch_add(1, SeqCst);
    w.quiet(ms(150)).await; // the old tick subscription is gone
}

/// An operation holds its place in max_subscriptions_per_connection until its
/// task has ended, and `complete` ends it, whatever it is waiting for: here a
/// slow re-authentication, then a hanging execution. A subscribe/complete
/// loop can therefore neither pile up tasks nor lock itself out.
#[tokio::test]
async fn test_ws_per_connection_counts_running_ops() {
    let limits = "    max_subscriptions_per_connection: 1\n    max_subscriptions_per_identity: -1\n";
    let f = Fixture::new(limits).await;
    let mut w = f.init(&f.token("viewer")).await;
    let conn = f.server.hub.connections().pop().unwrap();
    let auth = conn.auth.lock().await; // new operations wait on it
    w.subscribe("a", "subscription { tick }").await;
    w.subscribe("b", "subscription { tick }").await;
    assert_error(&w.read().await, "b", "max_subscriptions_per_connection");
    for _ in 0..50 {
        w.complete("a").await;
        w.subscribe("a", "subscription { tick }").await;
    }
    w.complete("a").await;
    w.quiet(ms(100)).await;
    assert_eq!((conn.ops.lock().running, conn.tasks.len()), (0, 0));
    drop(auth);

    w.subscribe("h", "{ hang }").await;
    eventually(|| f.probe.hanging.load(SeqCst) == 1, || "not running".into()).await;
    w.complete("h").await;
    w.subscribe("c", "subscription { tick }").await;
    assert_eq!(message_for(&w.read().await, "c").0, "next");
    assert_eq!(f.probe.dropped.load(SeqCst), 1, "the execution must be stopped");
}

/// A client that does not read slows its own subscription down: nothing piles
/// up, and in the end the connection is given up.
#[tokio::test]
async fn slow_clients_get_backpressure() {
    let timings = Timings { write: ms(1500), close: ms(300), ..Default::default() };
    let mut cfg = config("", "");
    cfg.server.subscriptions.poll_interval_ms = 1;
    let f = Fixture::start(cfg, None, timings, ms(10_000)).await;
    let mut w = f.init(&f.token("viewer")).await;
    w.subscribe("l", "subscription { large }").await; // 1 MiB per result
    sleep(ms(1000)).await;
    let polls = f.probe.counter.load(SeqCst);
    sleep(ms(300)).await;
    assert_eq!(f.probe.counter.load(SeqCst), polls, "polling must wait for the client");
    // (The socket buffers of the kernel take a few.)
    assert!(polls < 30, "{polls} results of 1 MiB were made for a client that does not read");
    f.wait_usage((0, 0, 0, 0)).await;
}

/// Shutdown honours its timeout even when clients never answer the close
/// handshake: it cuts their sockets, stops their operations and returns
/// promptly, with nothing left running.
#[tokio::test]
async fn test_ws_shutdown_cuts_stuck_clients() {
    let f = Fixture::new("").await;
    let mut clients = Vec::new();
    for _ in 0..3 {
        let mut c = f.init(&f.token("viewer")).await;
        c.subscribe("s", "subscription { tick }").await;
        c.subscribe("h", "subscription { hang }").await;
        clients.push(c); // ...and never read again.
    }
    eventually(|| f.probe.hanging.load(SeqCst) == 3, || "not running".into()).await;
    let start = Instant::now();
    let in_time = timeout(ms(2500), f.server.shutdown(ms(500))).await.expect("shutdown took too long");
    assert!(!in_time && start.elapsed() >= ms(500));
    assert_eq!(f.server.hub.usage(), (0, 0, 0, 0), "connections still running after shutdown");
    assert_eq!(f.probe.dropped.load(SeqCst), 3);
}
