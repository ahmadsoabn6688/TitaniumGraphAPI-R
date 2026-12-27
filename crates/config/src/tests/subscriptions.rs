use std::time::Duration;

use super::*;
use crate::{ROOT_AGGREGATE, ROOT_BY_PK, ROOT_CONNECTION, SUBSCRIPTION_UNIQUE, SubscriptionPolling, Subscriptions};

#[test]
fn subscription_defaults() {
    let cfg = parse(MINIMAL);
    let want = Subscriptions {
        enabled: None,
        poll_interval_ms: 1000,
        min_poll_interval_ms: 250,
        max_poll_interval_ms: 60000,
        max_connections: 1000,
        max_pending_connections: 100,
        max_connections_per_identity: 25,
        max_per_connection: 100,
        max_per_identity: 200,
        max_concurrent_polls: 5, // half the pool
        connection_init_timeout_seconds: 10,
        keep_alive_seconds: 30,
        ping_timeout_seconds: 10,
        reauth_interval_seconds: 10,
    };
    assert_eq!(cfg.server.subscriptions, want);
    assert!(cfg.server.subscriptions.on());
    // `select: true` does not grant subscribe.
    assert!(!select(&cfg).subscribe);
}

#[test]
fn polling_intervals() {
    let cfg = parse(&format!(
        "{}server:
  subscriptions: {{enabled: false, poll_interval_ms: 500}}
tables:
  posts:
    subscriptions:
      poll_interval_ms: 2000
      root_fields: {{aggregate: 10000, unique: 300}}
",
        with_perms("select: {allow: true, subscribe: true}")
    ));
    assert!(!cfg.server.subscriptions.on());
    assert_eq!(cfg.server.subscriptions.poll_interval(), Duration::from_millis(500));
    assert!(select(&cfg).subscribe);

    let polling = cfg.tables["posts"].as_ref().unwrap().subscriptions.as_ref();
    let default = Duration::from_secs(1);
    for (kind, want) in
        [(ROOT_AGGREGATE, 10_000), (SUBSCRIPTION_UNIQUE, 300), (ROOT_CONNECTION, 2000), (ROOT_BY_PK, 2000)]
    {
        assert_eq!(SubscriptionPolling::interval_or(polling, kind, default), Duration::from_millis(want), "{kind}");
    }
    assert_eq!(SubscriptionPolling::interval_or(None, ROOT_BY_PK, default), default);
}

#[test]
fn subscription_settings_rejected() {
    let server = |settings: &str| format!("{MINIMAL}server:\n  subscriptions: {{{settings}}}\n");
    for (settings, want) in [
        ("poll_interval_ms: 100", "server.subscriptions.poll_interval_ms (100) must be between"),
        ("min_poll_interval_ms: 5000, max_poll_interval_ms: 1000", "is below min_poll_interval_ms"),
        ("max_connections: -2", "max_connections"),
        ("max_subscriptions_per_connection: -1", "max_subscriptions_per_connection"),
        ("max_pending_connections: -2", "max_pending_connections"),
        ("max_connections_per_identity: -2", "max_connections_per_identity"),
        ("max_subscriptions_per_identity: -2", "max_subscriptions_per_identity"),
        ("max_concurrent_polls: 10", "max_concurrent_polls (10) must be less than database.max_open_conns (10)"),
        ("keepalive_seconds: -5", "keepalive_seconds"),
    ] {
        assert_rejected(&server(settings), want);
    }
    for (polling, want) in [
        ("poll_interval_ms: 70000", "tables.posts.subscriptions.poll_interval_ms (70000)"),
        ("root_fields: {nearest: 1000}", "unknown field kind \"nearest\""),
        ("root_fields: {by_pk: 10}", "root_fields.by_pk (10)"),
    ] {
        assert_rejected(&format!("{MINIMAL}tables:\n  posts:\n    subscriptions: {{{polling}}}\n"), want);
    }
    assert_rejected(
        &with_perms("update: {allow: true, subscribe: true}"),
        "subscribe applies to select only, not update",
    );
    // -1 lifts a limit or turns pings off; one poll at a time fits any pool.
    parse(&server(
        "max_connections: -1, keepalive_seconds: -1, max_pending_connections: -1, max_connections_per_identity: -1, \
         max_subscriptions_per_identity: -1, max_concurrent_polls: -1",
    ));
    parse(&server("max_concurrent_polls: 1"));
}
