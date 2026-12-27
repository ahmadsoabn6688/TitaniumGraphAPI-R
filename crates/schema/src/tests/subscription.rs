//! The Subscription root and its polling intervals.

use std::time::Duration;

use gqlgate_graphql::TypeDef;

use super::{assert_err, blog, blog_yaml, try_blog};
use crate::testutil::{Gate, field, field_names, has_query};

const SUBSCRIPTION: &str = "Subscription";

#[tokio::test]
async fn mirrors_the_granted_reads() {
    let tables = "
users:
  subscriptions:
    poll_interval_ms: 2000
    root_fields: {aggregate: 5000, unique: 700}
";
    let roles = "
  r:
    tables:
      users: {select: {allow: true, subscribe: true}}
      posts: {select: true, insert: true}
      events: {select: {allow: true, subscribe: true}}
  plain:
    tables:
      users: {select: true}
";
    let g = try_blog(tables, roles, "server: {subscriptions: {poll_interval_ms: 1500}}\n").await.expect("build");
    let s = g.schema("r");
    assert_eq!(
        field_names(s, SUBSCRIPTION),
        "events_aggregate events_list users_aggregate users_by_email users_by_pk users_connection"
    );
    // Queries are unchanged; posts (select without subscribe) is query-only.
    for f in ["posts_connection", "users_connection", "events_list"] {
        assert!(has_query(s, f), "query field {f} missing");
    }
    // The subscription field is the query field: same type, same arguments.
    let q = field(s, "Query", "users_connection").expect("query");
    let sub = field(s, SUBSCRIPTION, "users_connection").expect("subscription");
    assert_eq!((q.ty.to_string(), q.args.len()), (sub.ty.to_string(), sub.args.len()));
    assert!(sub.description.as_deref().is_some_and(|d| d.contains("Live query: re-run every 2s")), "{sub:?}");
    assert!(!q.description.as_deref().unwrap_or_default().contains("Live query"));
    let want = [
        ("events_aggregate", 1500), // no override: the server default
        ("events_list", 1500),
        ("users_aggregate", 5000),
        ("users_by_email", 700),
        ("users_by_pk", 2000),
        ("users_connection", 2000),
    ];
    let got: Vec<_> = g.roles["r"].poll_intervals.iter().map(|(f, d)| (&**f, *d)).collect();
    assert_eq!(got, want.map(|(f, ms)| (f, Duration::from_millis(ms))));
    // A role without subscribe has no Subscription root at all.
    assert!(g.schema("plain").subscription_type().is_none() && g.roles["plain"].poll_intervals.is_empty());
}

async fn users_role(select: &str) -> Gate {
    try_blog("", &format!("  r: {{tables: {{users: {{select: {select}}}}}}}\n"), "").await.expect("build")
}

#[tokio::test]
async fn respects_column_permissions() {
    let g = users_role("{allow: true, columns: [id, name], subscribe: true}").await;
    let s = g.schema("r");
    // email is not readable: no unique lookup by it, and no email field on the
    // row type the subscription returns.
    assert_eq!(field_names(s, SUBSCRIPTION), "users_aggregate users_by_pk users_connection");
    let row = field(s, SUBSCRIPTION, "users_by_pk").expect("by_pk").ty.base().clone();
    assert!(field(s, &row, "name").is_some() && field(s, &row, "email").is_none());
    // Without a readable key there is no by_pk/connection, only the list.
    let g = users_role("{allow: true, columns: [name], subscribe: true}").await;
    assert_eq!(field_names(g.schema("r"), SUBSCRIPTION), "users_aggregate users_list");
}

#[tokio::test]
async fn disabled_and_type_clash() {
    let roles = "
  r:
    tables:
      users: {select: {allow: true, subscribe: true}}
      posts: {select: true}
";
    let g = try_blog("", roles, "server: {subscriptions: {enabled: false}}\n").await.expect("build");
    assert!(g.schema("r").subscription_type().is_none());

    // A table type named Subscription only matters to roles that subscribe.
    let clash = "posts:\n  type_name: Subscription\n";
    assert_err("clash with a subscribing role", try_blog(clash, roles, "").await, "type name Subscription");
    let yaml = blog_yaml(clash, "  r: {tables: {posts: {select: true}}}\n", "");
    let g = Gate::offline(blog(), &yaml).await.expect("no subscribing role, no clash");
    assert!(matches!(g.schema("r").get_type(SUBSCRIPTION), Some(TypeDef::Object(_))));
}
