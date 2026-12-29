//! Subscriptions (live queries over graphql-transport-ws): per-role
//! Subscription roots gated by select.subscribe, change-only pushes, RBAC on
//! every poll, relationship batching inside live selections, token expiry and
//! role re-checks closing the socket, limits, hot reload and shutdown.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

use crate::harness::{DEFAULT_CONFIG_TEMPLATE, Env, Setup};
use crate::helpers::*;
use crate::modeling::checks::*;
use crate::wsclient::{GOING_AWAY, TRY_AGAIN_LATER, WsClient, auth_payload};

const WAIT: Duration = Duration::from_secs(10);
/// Several poll intervals: long enough to notice a push that must not come.
const QUIET: Duration = Duration::from_millis(700);

/// The default config with fast polling and re-checks, plus extra lines under
/// server.subscriptions.
fn subs_template(extra: &str) -> String {
    let subscriptions = format!(
        "  graphiql: false\n  subscriptions:\n    poll_interval_ms: 100\n    min_poll_interval_ms: 50\n    reauth_interval_seconds: 1\n{extra}"
    );
    replace_once(DEFAULT_CONFIG_TEMPLATE, "  graphiql: false\n", &subscriptions)
}

const SUBS_ROLES_YAML: &str = r#"roles:
  admin:
    tables:
      "*":
        select: {allow: true, subscribe: true}
        insert: true
        update: true
        delete: true
  author:
    tables:
      users:
        select: {allow: true, columns: [id, name]}
      posts:
        select:
          allow: true
          columns: [id, author_id, title, published]
          filter: "author_id = :jwt.sub"
          subscribe: true
        update:
          allow: true
          columns: [title]
          filter: "author_id = :jwt.sub"
      comments:
        select: true
  anonymous:
    tables:
      posts:
        select:
          allow: true
          columns: [id, title]
          filter: "published = 1"
          filterable_columns: [id, title]
          subscribe: true
      users:
        select: {allow: true, columns: [id, name]}
"#;

fn subs_setup(extra: &str) -> Setup {
    Setup::default().config_template(subs_template(extra)).roles_yaml(SUBS_ROLES_YAML)
}

const COUNT: &str = "subscription { posts_aggregate { count } }";

/// The next push of operation `id` is a posts_aggregate count of `want`.
async fn want_count(ws: &WsClient, id: &str, want: i64) {
    let r = ws.next(id, WAIT).await.result().must_ok();
    want_int(&r, "posts_aggregate.count", want);
}

/// Operation `id` ends with an error message whose payload contains `want`.
async fn want_error(ws: &WsClient, id: &str, want: &str) {
    let m = ws.next(id, WAIT).await;
    assert_eq!(m.typ, "error", "{id}: {m:?}");
    assert!(m.errors().iter().any(|e| e.message.contains(want)), "{id}: no error contains {want:?}: {}", m.payload);
}

async fn dial_raw(env: &Env, headers: &[(&str, &str)]) -> WsClient {
    env.dial_ws_raw(headers, "").await.unwrap_or_else(|e| panic!("dial {}: {}", env.ws_url(), e.message))
}

/// Dials, sends connection_init with `payload` and expects the socket to
/// close with `code` and a reason containing `substr`.
async fn expect_init_refused(env: &Env, payload: Value, code: i32, substr: &str) {
    let ws = dial_raw(env, &[]).await;
    ws.send(json!({"type": "connection_init", "payload": payload})).await;
    let (got, reason) = ws.wait_close(WAIT).await;
    assert!(got == code && reason.contains(substr), "init: close {got} {reason:?}, want {code} {substr:?}");
}

const PUBLISH: &str = "mutation($id: BigInt!) { update_posts_by_pk(id: $id, _set: {published: true}) { id } }";
const RENAME: &str = "mutation($id: BigInt!, $t: String!) { update_posts_by_pk(id: $id, _set: {title: $t}) { id } }";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_subscription_live_queries_per_role() {
    let Some(env) = Env::new(subs_setup("")).await else { return };
    let (admin, grace) = (env.token("admin", 4), env.token("author", 2));

    // Author 2 sees only her own posts, with the author relationship (batched
    // per poll): users is readable but not subscribable.
    let author = env.dial_ws(auth_payload(&grace)).await;
    let q = "subscription { posts_connection { nodes { id title author { name } } } }";
    author.subscribe("feed", q, json!({})).await;
    let r = author.next("feed", WAIT).await.result().must_ok();
    want_ids("author's first push", r.ids("posts_connection.nodes"), &[3]);
    want_string(&r, "posts_connection.nodes.0.author.name", "Grace Hopper");

    // Anonymous: a live count of published posts.
    let anon = env.dial_ws(auth_payload("")).await;
    anon.subscribe("count", COUNT, json!({})).await;
    want_count(&anon, "count", 3).await;

    // A draft by author 2: pushed to her, not to anonymous (its count did not
    // change, and nothing is pushed when nothing changed).
    let q = r#"mutation { insert_posts_one(object: {author_id: 2, title: "Draft", published: false}) { id } }"#;
    env.must_gql(&admin, q, json!({})).await;
    let r = author.next("feed", WAIT).await.result().must_ok();
    want_len(&r, "posts_connection.nodes", 2);
    let draft = r.int("posts_connection.nodes.1.id");
    anon.quiet(QUIET).await;

    // Publishing it changes the anonymous count; the author's selection (id,
    // title, author) is unchanged, so she gets nothing.
    env.must_gql(&admin, PUBLISH, json!({"id": draft})).await;
    want_count(&anon, "count", 4).await;
    author.quiet(QUIET).await;

    // A write through the author's own mutation shows up in her by-pk
    // subscription.
    let q = "subscription($id: BigInt!) { posts_by_pk(id: $id) { title } }";
    author.subscribe("one", q, json!({"id": draft})).await;
    want_string(&author.next("one", WAIT).await.result().must_ok(), "posts_by_pk.title", "Draft");
    env.must_gql(&grace, RENAME, json!({"id": draft, "t": "Final"})).await;
    // Both of her subscriptions see the new title, in either order.
    let mut seen = Vec::new();
    while !(seen.contains(&"one".to_owned()) && seen.contains(&"feed".to_owned())) {
        let m = author.read(WAIT).await;
        let r = m.result().must_ok();
        match m.id.as_str() {
            "one" => want_string(&r, "posts_by_pk.title", "Final"),
            "feed" => want_string(&r, "posts_connection.nodes.1.title", "Final"),
            _ => panic!("unexpected message {m:?}"),
        }
        seen.push(m.id);
    }

    // complete stops an operation: no more pushes for it.
    author.complete("one").await;
    author.complete("feed").await;
    env.must_gql(&admin, RENAME, json!({"id": draft, "t": "Again"})).await;
    author.quiet(QUIET).await;

    // Queries over the socket: next + complete.
    anon.subscribe("q", "{ posts_connection(first: 1) { nodes { id } } }", json!({})).await;
    let r = anon.next("q", WAIT).await.result().must_ok();
    want_ids("query over websocket", r.ids("posts_connection.nodes"), &[1]);
    let m = anon.next("q", WAIT).await;
    assert_eq!(m.typ, "complete", "{m:?}");
    // Mutations over the socket, as the admin.
    let admin_ws = env.dial_ws(auth_payload(&admin)).await;
    let q = r#"mutation { insert_posts_one(object: {author_id: 1, title: "Via socket", published: true}) { title } }"#;
    admin_ws.subscribe("m", q, json!({})).await;
    want_string(&admin_ws.next("m", WAIT).await.result().must_ok(), "insert_posts_one.title", "Via socket");
    want_count(&anon, "count", 5).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_subscription_rbac_negative() {
    let Some(env) = Env::new(subs_setup("")).await else { return };
    let anon = env.dial_ws(auth_payload("")).await;
    let author = env.dial_ws(auth_payload(&env.token("author", 2))).await;

    for (ws, id, query, want) in [
        // A hidden column, in the selection and in where.
        (&anon, "col", "subscription { posts_connection { nodes { id published } } }", "published"),
        (&anon, "where", "subscription { posts_aggregate(where: {author_id: {_eq: 1}}) { count } }", "author_id"),
        // Readable but not subscribable tables have no subscription field.
        (&anon, "users", "subscription { users_connection { nodes { id } } }", "users_connection"),
        (&author, "comments", "subscription { comments_aggregate { count } }", "comments_aggregate"),
        // No mutations for anonymous, over the socket either.
        (&anon, "mut", "mutation { delete_posts(where: {}) { affected_rows } }", "no mutations"),
        // One root field per subscription.
        (
            &anon,
            "two",
            "subscription { a: posts_aggregate { count } b: posts_connection { nodes { id } } }",
            "exactly one root field",
        ),
    ] {
        ws.subscribe(id, query, json!({})).await;
        want_error(ws, id, want).await;
    }

    // The author's live query never shows another author's rows, even through
    // where.
    let q = "subscription { posts_connection(where: {author_id: {_eq: 1}}) { nodes { id } } }";
    author.subscribe("others", q, json!({})).await;
    want_len(&author.next("others", WAIT).await.result().must_ok(), "posts_connection.nodes", 0);
    // Anonymous never sees the unpublished post 2, even by key.
    anon.subscribe("draft", "subscription { posts_by_pk(id: 2) { id title } }", json!({})).await;
    want_null(&anon.next("draft", WAIT).await.result().must_ok(), "posts_by_pk");
    // A role without any subscribable table has no Subscription root, and so
    // cannot hold a socket at all: its connection_init is refused.
    let Some(plain) = Env::new(Setup::default().config_template(subs_template(""))).await else { return };
    expect_init_refused(&plain, auth_payload(""), 4403, "no subscriptions").await;
    let r = plain.must_gql("", "{ __schema { subscriptionType { name } } }", json!({})).await;
    want_null(&r, "__schema.subscriptionType");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_subscription_protocol_errors() {
    let Some(env) = Env::new(subs_setup("")).await else { return };

    // subscribe before connection_init: 4401.
    let ws = dial_raw(&env, &[]).await;
    ws.subscribe("1", COUNT, json!({})).await;
    assert_eq!(ws.wait_close(WAIT).await.0, 4401, "subscribe before ack");

    // A bad token in connection_init, and a token for an unknown role: 4403.
    expect_init_refused(&env, json!({"Authorization": "Bearer not.a.jwt"}), 4403, "").await;
    expect_init_refused(&env, auth_payload(&env.token("superuser", 9)), 4403, "").await;

    // A duplicate operation id: 4409.
    let ws = env.dial_ws(auth_payload("")).await;
    ws.subscribe("dup", COUNT, json!({})).await;
    ws.next("dup", WAIT).await;
    ws.subscribe("dup", COUNT, json!({})).await;
    assert_eq!(ws.wait_close(WAIT).await.0, 4409, "duplicate id");

    // ping is answered with pong; a second connection_init: 4429.
    let ws = env.dial_ws(auth_payload("")).await;
    ws.send(json!({"type": "ping"})).await;
    let m = ws.read(WAIT).await;
    assert_eq!(m.typ, "pong", "ping: {m:?}");
    ws.send(json!({"type": "connection_init"})).await;
    assert_eq!(ws.wait_close(WAIT).await.0, 4429, "second init");

    // Garbage: 4400. Wrong subprotocol: 4406 (or a refused upgrade).
    let ws = env.dial_ws(auth_payload("")).await;
    ws.send_text("{nope").await;
    assert_eq!(ws.wait_close(WAIT).await.0, 4400, "invalid JSON");
    match env.dial_ws_raw(&[], "graphql-ws").await {
        Ok(ws) => assert_eq!(ws.wait_close(WAIT).await.0, 4406, "legacy subprotocol"),
        // Status 0 is a broken connection or a malformed handshake.
        Err(e) => assert_ne!(e.status, 0, "legacy subprotocol: {}", e.message),
    }

    // The token may come from the upgrade request's headers instead (for
    // non-browser clients), and from a nested headers object.
    let bearer = format!("Bearer {}", env.token("author", 2));
    let upgraded = dial_raw(&env, &[("Authorization", &bearer)]).await;
    upgraded.send(json!({"type": "connection_init"})).await;
    let m = upgraded.read(WAIT).await;
    assert_eq!(m.typ, "connection_ack", "upgrade header auth: {m:?}");
    let nested = env.dial_ws(json!({"headers": {"authorization": bearer}})).await;
    for ws in [&upgraded, &nested] {
        ws.subscribe("q", "{ _role }", json!({})).await;
        want_string(&ws.next("q", WAIT).await.result().must_ok(), "_role", "author");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_subscription_token_expiry_closes_socket() {
    let Some(env) = Env::new(subs_setup("")).await else { return };
    // The harness verifies with leeway_seconds: 5, so the token stops being
    // accepted 5s after exp.
    let now = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_secs();
    let token = env.token_with("author", 2, json!({"exp": now + 1}));
    let ws = env.dial_ws(auth_payload(&token)).await;
    ws.subscribe("feed", COUNT, json!({})).await;
    want_count(&ws, "feed", 1).await;
    let start = Instant::now();
    let (code, reason) = ws.wait_close(Duration::from_secs(15)).await;
    assert!(code == 4401 && reason.contains("expired"), "expired token: close {code} {reason:?}");
    let open = start.elapsed();
    assert!(open >= Duration::from_secs(3), "closed too early ({open:?}): the leeway was not honoured");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_subscription_role_lookup_recheck() {
    let lookup = "  role_lookup:\n    table: users\n    active_column: is_active\n";
    let template = replace_once(&subs_template(""), "  role_claim: role\n", lookup);
    let setup = Setup::default().config_template(template).roles_yaml(SUBS_ROLES_YAML);
    let Some(env) = Env::new(setup).await else { return };
    // The role comes from users.role. Three sockets: the role of user 2 stops
    // existing, the one of user 1 changes to another valid role, and user 4
    // is deactivated.
    let banned = env.dial_ws(auth_payload(&env.token("", 2))).await;
    banned.subscribe("feed", COUNT, json!({})).await;
    want_count(&banned, "feed", 1).await;
    let promoted = env.dial_ws(auth_payload(&env.token("", 1))).await;
    promoted.subscribe("feed", COUNT, json!({})).await;
    promoted.next("feed", WAIT).await;
    let deactivated = env.dial_ws(auth_payload(&env.token("", 4))).await;
    deactivated.subscribe("feed", COUNT, json!({})).await;
    want_count(&deactivated, "feed", 4).await;

    env.exec("UPDATE users SET role = 'banned' WHERE id = 2", &[]).await;
    env.exec("UPDATE users SET role = 'admin' WHERE id = 1", &[]).await;
    env.exec("UPDATE users SET is_active = 0 WHERE id = 4", &[]).await;
    let (code, reason) = banned.wait_close(WAIT).await;
    assert_eq!(code, 4403, "role no longer valid: {reason:?}");
    let (code, reason) = promoted.wait_close(WAIT).await;
    assert!(code == 4403 && reason.contains("role changed"), "role changed: close {code} {reason:?}");
    let (code, reason) = deactivated.wait_close(WAIT).await;
    assert!(code == 4403 && reason.contains("no identity found"), "deactivated: close {code} {reason:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_subscription_hot_reload_revalidates() {
    let Some(mut env) = Env::new(subs_setup("")).await else { return };
    let anon = env.dial_ws(auth_payload("")).await;
    anon.subscribe("count", COUNT, json!({})).await;
    anon.next("count", WAIT).await;
    anon.subscribe("titles", "subscription { posts_connection { nodes { title } } }", json!({})).await;
    anon.next("titles", WAIT).await;

    // Reload: anonymous keeps subscribe on posts but loses the title column.
    let roles = replace_once(
        SUBS_ROLES_YAML,
        "          columns: [id, title]\n          filter: \"published = 1\"\n          filterable_columns: [id, title]\n",
        "          columns: [id]\n          filter: \"published = 1\"\n          filterable_columns: [id]\n",
    );
    want_ok("reload", env.reload(&roles).await);
    // The titles subscription is re-validated against the new schema and ends
    // with an error; the count keeps running (unchanged: no push).
    want_error(&anon, "titles", "title").await;
    anon.quiet(QUIET).await;
    let admin = env.token("admin", 4);
    env.must_gql(&admin, PUBLISH, json!({"id": 2})).await;
    want_count(&anon, "count", 4).await;

    // Revoking subscribe ends the remaining subscription too.
    let revoked = roles.replace("          subscribe: true\n", "");
    want_ok("reload without subscribe", env.reload(&revoked).await);
    want_error(&anon, "count", "no subscriptions").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_subscription_limits_and_shutdown() {
    let limits = "    max_connections: 2\n    max_subscriptions_per_connection: 2\n";
    let Some(env) = Env::new(subs_setup(limits)).await else { return };
    let ws = env.dial_ws(auth_payload("")).await;
    ws.subscribe("a", COUNT, json!({})).await;
    ws.next("a", WAIT).await;
    ws.subscribe("b", "subscription { posts_connection { nodes { id } } }", json!({})).await;
    ws.next("b", WAIT).await;
    let by_pk = "subscription { posts_by_pk(id: 1) { id } }";
    ws.subscribe("c", by_pk, json!({})).await;
    want_error(&ws, "c", "too many operations").await;
    // Completing one frees a slot.
    ws.complete("a").await;
    sleep(Duration::from_millis(200)).await;
    ws.subscribe("c", by_pk, json!({})).await;
    let m = ws.next("c", WAIT).await;
    assert_eq!(m.typ, "next", "after complete: {m:?}");

    let ws2 = env.dial_ws(auth_payload(&env.token("author", 2))).await;
    // max_connections counts initialised sockets: a third one upgrades but
    // its connection_init is turned away with 1013 (try again later).
    expect_init_refused(&env, auth_payload(&env.token("admin", 4)), TRY_AGAIN_LATER, "max_connections").await;

    // Shutdown closes every socket with 1001.
    let gate = env.gate.clone();
    let closing = tokio::spawn(async move { gate.close().await });
    for ws in [&ws, &ws2] {
        let (code, reason) = ws.wait_close(WAIT).await;
        assert_eq!(code, GOING_AWAY, "shutdown: {reason:?}");
    }
    timeout(WAIT, closing).await.expect("Gate::close did not return").expect("Gate::close panicked");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_subscription_poll_interval_override() {
    let extra = "tables:
  posts:
    subscriptions:
      poll_interval_ms: 60000
      root_fields:
        aggregate: 100
";
    let Some(env) = Env::new(subs_setup("    max_poll_interval_ms: 60000\n").extra_yaml(extra)).await else { return };
    let admin = env.token("admin", 4);
    let ws = env.dial_ws(auth_payload("")).await;
    ws.subscribe("agg", COUNT, json!({})).await;
    ws.next("agg", WAIT).await;
    ws.subscribe("conn", "subscription { posts_connection { nodes { id } } }", json!({})).await;
    ws.next("conn", WAIT).await;
    env.must_gql(&admin, PUBLISH, json!({"id": 2})).await;
    // The aggregate polls every 100ms; the connection only every minute.
    want_count(&ws, "agg", 4).await;
    ws.quiet(Duration::from_secs(1)).await;
    let q = r#"{ __type(name: "Subscription") { fields { name description } } }"#;
    let r = env.must_gql("", q, json!({})).await;
    for want in ["re-run every 1m0s", "re-run every 100ms"] {
        assert!(r.raw.contains(want), "no {want:?} in the descriptions: {}", r.raw);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_subscription_native_query() {
    let native = r#"native_queries:
  my_posts:
    sql: "SELECT p.id AS post_id, p.title, p.views FROM posts p WHERE p.author_id = :author"
    arguments:
      author: BigInt!
    key: [post_id]
    subscriptions: {poll_interval_ms: 100}
"#;
    let roles = r#"roles:
  admin:
    tables:
      "*": {select: true, update: true}
  author:
    tables:
      posts: {select: true}
    native_queries:
      my_posts:
        allow: true
        columns: [post_id, title]
        presets: {author: ":jwt.sub"}
        subscribe: true
  anonymous:
    tables:
      posts: {select: true}
    native_queries:
      my_posts: {allow: true, subscribe: false}
"#;
    let setup = Setup::default().config_template(subs_template("")).roles_yaml(roles).extra_yaml(native);
    let Some(env) = Env::new(setup).await else { return };
    let admin = env.token("admin", 4);
    let ws = env.dial_ws(auth_payload(&env.token("author", 1))).await;
    ws.subscribe("mine", "subscription { my_posts_connection { nodes { post_id title } } }", json!({})).await;
    want_len(&ws.next("mine", WAIT).await.result().must_ok(), "my_posts_connection.nodes", 2);
    env.must_gql(&admin, RENAME, json!({"id": 1, "t": "Renamed"})).await;
    want_string(&ws.next("mine", WAIT).await.result().must_ok(), "my_posts_connection.nodes.0.title", "Renamed");
    // The preset argument cannot be set by the client, and hidden result
    // columns stay hidden.
    for (id, q, want) in [
        ("args", "subscription { my_posts(args: {author: 2}) { post_id } }", "args"),
        ("views", "subscription { my_posts { views } }", "views"),
    ] {
        ws.subscribe(id, q, json!({})).await;
        want_error(&ws, id, want).await;
    }
    // Anonymous may query it but not subscribe to it: with nothing
    // subscribable it cannot even open a socket.
    expect_init_refused(&env, auth_payload(""), 4403, "no subscriptions").await;
}

/// Unauthenticated sockets only fill the pending pool, never the initialised
/// connections; one caller (a token's sub, or the anonymous role per client
/// address) cannot take every slot; polls still run with max_concurrent_polls
/// 1; and disabling subscriptions by a reload closes the open sockets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_subscription_caller_limits() {
    let limits = "    max_connections: 3\n    max_pending_connections: 2\n    max_connections_per_identity: 1\n    \
                  max_subscriptions_per_identity: 2\n    max_concurrent_polls: 1\n";
    let Some(mut env) = Env::new(subs_setup(limits)).await else { return };
    let (grace, admin) = (env.token("author", 2), env.token("admin", 4));

    // Two sockets that never send connection_init fill the pending pool.
    let idle = [dial_raw(&env, &[]).await, dial_raw(&env, &[]).await];
    let refused = env.dial_ws_raw(&[], "").await.expect_err("a third pending socket");
    assert_eq!(refused.status, 503, "third pending socket: {}", refused.message);
    for ws in &idle {
        ws.close().await;
    }
    // They never held one of the 3 initialised slots.
    let start = Instant::now();
    let author = loop {
        if let Ok(ws) = env.dial_ws_raw(&[], "").await {
            ws.send(json!({"type": "connection_init", "payload": auth_payload(&grace)})).await;
            if ws.read(WAIT).await.typ == "connection_ack" {
                break ws;
            }
        }
        assert!(start.elapsed() < WAIT, "pending slots not freed");
        sleep(Duration::from_millis(50)).await;
    };
    // One socket per caller: a second one of author 2 is turned away, other
    // callers are not.
    let per_identity = "max_connections_per_identity";
    expect_init_refused(&env, auth_payload(&grace), TRY_AGAIN_LATER, per_identity).await;
    let anon = env.dial_ws(auth_payload("")).await;
    // Anonymous callers share one identity per client address.
    expect_init_refused(&env, auth_payload(""), TRY_AGAIN_LATER, per_identity).await;
    let admin_ws = env.dial_ws(auth_payload(&admin)).await;
    // The 3 initialised slots are taken.
    let ada = auth_payload(&env.token("author", 1));
    expect_init_refused(&env, ada, TRY_AGAIN_LATER, "(server.subscriptions.max_connections)").await;

    // Two operations per caller (over all its sockets); with one poll at a
    // time they all still run, each with its own role's permissions.
    author.subscribe("a", "subscription { posts_connection { nodes { id } } }", json!({})).await;
    author.subscribe("b", COUNT, json!({})).await;
    for _ in 0..2 {
        // In either order.
        let m = author.read(WAIT).await;
        let r = m.result().must_ok();
        match m.id.as_str() {
            "a" => want_ids("author's own posts only", r.ids("posts_connection.nodes"), &[3]),
            "b" => want_int(&r, "posts_aggregate.count", 1),
            _ => panic!("unexpected message {m:?}"),
        }
    }
    author.subscribe("c", "subscription { posts_by_pk(id: 3) { id } }", json!({})).await;
    want_error(&author, "c", "max_subscriptions_per_identity").await;
    admin_ws.subscribe("a", COUNT, json!({})).await;
    want_count(&admin_ws, "a", 4).await;
    anon.subscribe("a", COUNT, json!({})).await;
    want_count(&anon, "a", 3).await;

    // A reload that disables subscriptions closes every open socket (idle
    // ones too) and the endpoint.
    env.template = subs_template(&format!("{limits}    enabled: false\n"));
    want_ok("reload with subscriptions disabled", env.reload(SUBS_ROLES_YAML).await);
    for ws in [&author, &admin_ws, &anon] {
        let (code, reason) = ws.wait_close(WAIT).await;
        assert_eq!(code, GOING_AWAY, "after disabling: {reason:?}");
    }
    let refused = env.dial_ws_raw(&[], "").await.expect_err("the disabled endpoint");
    assert_eq!(refused.status, 400, "disabled endpoint: {}", refused.message);
}

/// The upgrade's Origin must match server.cors.allowed_origins exactly,
/// scheme included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_subscription_origin_check() {
    let cors = "  graphiql: false\n  cors:\n    enabled: true\n    allowed_origins: [\"https://app.example.com\"]\n";
    let template = replace_once(&subs_template(""), "  graphiql: false\n", cors);
    let setup = Setup::default().config_template(template).roles_yaml(SUBS_ROLES_YAML);
    let Some(env) = Env::new(setup).await else { return };
    for origin in ["http://app.example.com", "https://evil.example"] {
        let refused = env.dial_ws_raw(&[("Origin", origin)], "").await.expect_err(origin);
        assert_eq!(refused.status, 403, "Origin {origin}: {}", refused.message);
    }
    let ws = dial_raw(&env, &[("Origin", "https://app.example.com")]).await;
    ws.send(json!({"type": "connection_init", "payload": auth_payload(&env.token("author", 1))})).await;
    let m = ws.read(WAIT).await;
    assert_eq!(m.typ, "connection_ack", "allowed origin: {m:?}");
}

/// A live query's filter condition whose variable was not sent is an error,
/// as in a query: it is not left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_subscription_unsent_filter_variable() {
    let Some(env) = Env::new(subs_setup("")).await else { return };
    let ws = env.dial_ws(auth_payload(&env.token("admin", 4))).await;
    let q = "subscription($id: BigInt) { posts_aggregate(where: {id: {_eq: $id}}) { count } }";
    ws.subscribe("s", q, json!({})).await;
    let r = ws.next("s", WAIT).await.result();
    let r = r.must_fail("where.id._eq: variable $id was not provided; send it or remove the condition");
    want_code(&r, "invalid_filter");
    ws.subscribe("sent", q, json!({"id": 1})).await;
    want_count(&ws, "sent", 1).await;
}
