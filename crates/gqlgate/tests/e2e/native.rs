//! Native queries: parameterized read-only SQL exposed as root query fields,
//! with per-role columns, row filters and argument presets, keyset
//! connections and relationships into tables.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::harness::{Env, Setup, demo_config, demo_modeling_sql};
use crate::helpers::*;
use crate::modeling::checks::*;

const NATIVE_YAML: &str = r#"native_queries:
  post_stats:
    sql: |
      SELECT p.id AS post_id, p.author_id, p.title, p.views, p.published,
             COUNT(c.id) AS comment_count   -- comments per post
      FROM posts p LEFT JOIN comments c ON c.post_id = p.id
      WHERE p.author_id = :author AND (:min_views IS NULL OR p.views >= :min_views)
      GROUP BY p.id, p.author_id, p.title, p.views, p.published
    arguments:
      author: BigInt!
      min_views: {type: Int, description: "Only posts with at least this many views"}
    columns:
      published: Boolean!
      comment_count: {type: BigInt!, name: commentCount, description: "Comments on the post"}
    key: [post_id]
    description: "Per-post statistics of one author."
    relationships:
      author: {type: object, target: users, mapping: {author_id: id}}
      comments: {type: array, target: comments, mapping: {post_id: post_id}}
  top_commenters:
    sql: |
      WITH counts AS (SELECT user_id, COUNT(*) AS n FROM comments GROUP BY user_id)
      SELECT u.id AS user_id, u.name, counts.n AS comment_count,
             RANK() OVER (ORDER BY counts.n DESC) AS rnk
      FROM counts JOIN users u ON u.id = counts.user_id
      WHERE counts.n >= :min_comments AND u.name <> 'x:y ?'
    arguments:
      min_comments: Int!
    root_fields:
      list: {name: topCommenters, description: "Commenters ranked by comment count"}
  titles_like:
    sql: "SELECT id, title FROM posts WHERE title LIKE :pattern"
    arguments:
      pattern: String!
    key: [id]
  logins:
    sql: "SELECT username AS login, CHAR_LENGTH(username) AS len FROM users"
    relationships:
      user: {type: object, target: users, mapping: {login: username}}
"#;

const NATIVE_ROLES: &str = r#"roles:
  admin:
    tables:
      "*": {select: true}
    native_queries:
      post_stats: true
      top_commenters: true
      titles_like: true
      logins: true
  author:
    tables:
      users: {select: {allow: true, columns: [id, name]}}
      comments: {select: true}
    native_queries:
      post_stats:
        allow: true
        columns: [post_id, author_id, title, views, comment_count]
        presets: {author: ":jwt.sub"}
        filterable_columns: [views, title]
  anonymous:
    tables:
      users: {select: {allow: true, columns: [id, name]}}
    native_queries:
      top_commenters:
        allow: true
        columns: [user_id, name, rnk]
        filter: "rnk = 1"
"#;

async fn native_env() -> Option<Env> {
    Env::new(Setup::default().extra_yaml(NATIVE_YAML).roles_yaml(NATIVE_ROLES)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_native_query_list_and_arguments() {
    let Some(env) = native_env().await else { return };
    let admin = env.token("admin", 4);

    let q = "{ post_stats(args: {author: 1}) { post_id title published commentCount } }";
    let r = env.must_gql(&admin, q, json!({})).await;
    let counts: BTreeMap<i64, i64> =
        ints(&r, "post_stats", "post_id").into_iter().zip(ints(&r, "post_stats", "commentCount")).collect();
    assert_eq!(counts, BTreeMap::from([(1, 2), (2, 0)]), "post_stats(author: 1): {}", r.raw);
    for row in r.list("post_stats") {
        // Declared Boolean!; post 1 is published, post 2 is not.
        assert_eq!(row["published"], row["post_id"] == 1, "{}", r.raw);
    }

    // Optional argument: omitted = NULL (no view floor), given = applied.
    let r = env.must_gql(&admin, "{ post_stats(args: {author: 1, min_views: 100}) { post_id } }", json!({})).await;
    want_ids("min_views", ints(&r, "post_stats", "post_id"), &[1]);

    // Variables work and are bound as parameters, never spliced into SQL.
    let q = "query($p: String!) { titles_like(args: {pattern: $p}) { id } }";
    want_len(&env.must_gql(&admin, q, json!({"p": "x' OR '1'='1"})).await, "titles_like", 0);
    let r = env.must_gql(&admin, r#"{ titles_like(args: {pattern: "%omp%"}) { id title } }"#, json!({})).await;
    want_id_set("titles_like", r.ids("titles_like"), &[3, 4]);

    // A required argument is required.
    env.gql(&admin, "{ post_stats { post_id } }", json!({})).await.must_fail("args");
    env.gql(&admin, "{ post_stats(args: {min_views: 1}) { post_id } }", json!({})).await.must_fail("author");

    // CTE + window function, renamed list field, limit and where.
    let q = "{ topCommenters(args: {min_comments: 1}, where: {rnk: {_eq: 1}}) { user_id comment_count rnk } }";
    want_len(&env.must_gql(&admin, q, json!({})).await, "topCommenters", 2);
    let q = "{ topCommenters(args: {min_comments: 1}, limit: 1) { user_id } }";
    want_len(&env.must_gql(&admin, q, json!({})).await, "topCommenters", 1);
    let q = "{ topCommenters(args: {min_comments: 1}, limit: -1) { user_id } }";
    env.gql(&admin, q, json!({})).await.must_fail("limit must be >= 0");
    let r = env.must_gql(&admin, r#"{ __type(name: "Query") { fields { name } } }"#, json!({})).await;
    assert!(r.list("__type.fields").iter().any(|f| f["name"] == "topCommenters"), "introspection: {}", r.raw);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_native_query_presets_and_rbac() {
    let Some(env) = native_env().await else { return };
    let grace = env.token("author", 2);

    // The author argument is preset from the token: grace sees her post only.
    let r = env.must_gql(&grace, "{ post_stats { post_id title commentCount } }", json!({})).await;
    want_ids("author preset", ints(&r, "post_stats", "post_id"), &[3]);
    // It cannot be passed, not even through variables.
    env.gql(&grace, "{ post_stats(args: {author: 1}) { post_id } }", json!({})).await.must_fail("author");
    let q = "query($a: post_stats_arguments) { post_stats(args: $a) { post_id } }";
    env.gql(&grace, q, json!({"a": {"author": 1}})).await.must_fail("author");
    // The remaining optional argument still works.
    let r = env.must_gql(&grace, "{ post_stats(args: {min_views: 1000}) { post_id } }", json!({})).await;
    want_len(&r, "post_stats", 0);
    // The arguments type has no author field for this role.
    assert_eq!(input_field_names(&env, &grace, "post_stats_arguments").await, ["min_views"]);

    // Hidden column: neither selectable nor filterable; non-filterable
    // readable column not filterable either.
    env.gql(&grace, "{ post_stats { published } }", json!({})).await.must_fail("Cannot query field");
    let q = "{ post_stats(where: {published: {_eq: true}}) { post_id } }";
    env.gql(&grace, q, json!({})).await.must_fail("published");
    let q = "{ post_stats(where: {commentCount: {_gt: 0}}) { post_id } }";
    env.gql(&grace, q, json!({})).await.must_fail("commentCount");
    let r = env.must_gql(&grace, "{ post_stats(where: {views: {_gt: 100}}) { post_id } }", json!({})).await;
    want_len(&r, "post_stats", 1);

    // A token without the preset claim fails closed.
    let no_sub = env.sign_claims(json!({"role": "author"}));
    env.gql(&no_sub, "{ post_stats { post_id } }", json!({})).await.must_fail("sub");

    // anonymous: not granted post_stats; top_commenters through its row
    // filter (rank 1 only) and without the comment_count column.
    let q = "{ post_stats(args: {author: 1}) { post_id } }";
    env.gql("", q, json!({})).await.must_fail("Cannot query field");
    let r = env.must_gql("", "{ topCommenters(args: {min_comments: 0}) { user_id name rnk } }", json!({})).await;
    assert_eq!(ints(&r, "topCommenters", "rnk"), [1, 1], "anonymous rank-1 filter: {}", r.raw);
    // The where cannot widen the row filter.
    let q = "{ topCommenters(args: {min_comments: 0}, where: {rnk: {_gt: 1}}) { user_id } }";
    want_len(&env.must_gql("", q, json!({})).await, "topCommenters", 0);
    let q = "{ topCommenters(args: {min_comments: 0}) { comment_count } }";
    env.gql("", q, json!({})).await.must_fail("Cannot query field");
    let q = "{ topCommenters(args: {min_comments: 0}, where: {comment_count: {_gt: 1}}) { user_id } }";
    env.gql("", q, json!({})).await.must_fail("comment_count");
    // No key: no connection field.
    let q = "{ top_commenters_connection(args: {min_comments: 0}) { nodes { user_id } } }";
    env.gql("", q, json!({})).await.must_fail("Cannot query field");
    // titles_like is admin-only.
    let q = r#"{ titles_like(args: {pattern: "%"}) { id } }"#;
    env.gql(&grace, q, json!({})).await.must_fail("Cannot query field");
}

/// The bytes of an unpadded base64url string.
fn base64url(s: &str) -> Option<Vec<u8>> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let (mut out, mut acc, mut bits) = (Vec::new(), 0_u32, 0);
    for c in s.bytes() {
        acc = (acc << 6 | ALPHABET.iter().position(|a| *a == c)? as u32) & 0xffff;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// The shape hash inside an end_cursor (JSON in unpadded base64url).
#[track_caller]
fn cursor_shape(cursor: &str) -> String {
    let raw = base64url(cursor).unwrap_or_else(|| panic!("cursor {cursor:?} is not base64url"));
    let c: Value = serde_json::from_slice(&raw).unwrap_or_else(|e| panic!("cursor {cursor:?}: {e}"));
    c["s"].as_str().unwrap_or_else(|| panic!("cursor {c} has no shape")).to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_native_query_connection() {
    let Some(env) = native_env().await else { return };
    let admin = env.token("admin", 4);

    let q = "query($after: String, $a: BigInt!) { post_stats_connection(args: {author: $a}, first: 1, after: $after) {
      nodes { post_id } page_info { has_next_page end_cursor } total_count } }";
    let r = env.must_gql(&admin, q, json!({"a": 1})).await;
    want_ids("page 1", ints(&r, "post_stats_connection.nodes", "post_id"), &[1]);
    assert_eq!(r.get("post_stats_connection.page_info.has_next_page"), true, "page 1: {}", r.raw);
    want_int(&r, "post_stats_connection.total_count", 2);
    let cursor = r.string("post_stats_connection.page_info.end_cursor");
    let r = env.must_gql(&admin, q, json!({"a": 1, "after": cursor})).await;
    want_ids("page 2", ints(&r, "post_stats_connection.nodes", "post_id"), &[2]);
    assert_eq!(r.get("post_stats_connection.page_info.has_next_page"), false, "page 2: {}", r.raw);
    // The cursor is bound to the argument values.
    env.gql(&admin, q, json!({"a": 2, "after": cursor})).await.must_fail("cursor does not match");

    // The author's connection pages its own (preset) rows only.
    let grace = env.token("author", 2);
    let q = "{ post_stats_connection { nodes { post_id } total_count page_info { end_cursor } } }";
    let r = env.must_gql(&grace, q, json!({})).await;
    want_int(&r, "post_stats_connection.total_count", 1);
    want_int(&r, "post_stats_connection.nodes.0.post_id", 3);
    let grace_shape = cursor_shape(r.string("post_stats_connection.page_info.end_cursor"));
    // The cursor's shape hash leaves the (hidden) preset values out, so it
    // cannot be brute-forced back into them: ada's and grace's cursors carry
    // the same shape. Another user's cursor only contributes a key to seek
    // after; the caller's own presets still decide the rows.
    let ada = env.token("author", 1);
    let q = "{ post_stats_connection(first: 1) { nodes { post_id } page_info { end_cursor } } }";
    let r = env.must_gql(&ada, q, json!({})).await;
    let ada_cursor = r.string("post_stats_connection.page_info.end_cursor");
    assert_eq!(cursor_shape(ada_cursor), grace_shape, "cursor shapes differ by preset value");
    let q = "query($c: String) { post_stats_connection(after: $c) { nodes { post_id } } }";
    let r = env.must_gql(&grace, q, json!({"c": ada_cursor})).await;
    want_ids("grace with ada's cursor", ints(&r, "post_stats_connection.nodes", "post_id"), &[3]);
    // The client's own filter and arguments stay part of the shape.
    let q = "query($c: String) { post_stats_connection(after: $c, where: {views: {_gt: 0}}) { nodes { post_id } } }";
    env.gql(&ada, q, json!({"c": ada_cursor})).await.must_fail("cursor does not match");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_native_query_relationships() {
    let Some(env) = native_env().await else { return };
    let admin = env.token("admin", 4);

    let q = "{ post_stats(args: {author: 1}, where: {post_id: {_eq: 1}}) {
      post_id author { name } comments(order_by: [{id: asc}]) { id } comments_aggregate { count } } }";
    let r = env.must_gql(&admin, q, json!({})).await;
    want_string(&r, "post_stats.0.author.name", "Ada Lovelace");
    want_ids("array relationship", r.ids("post_stats.0.comments"), &[1, 2]);
    want_int(&r, "post_stats.0.comments_aggregate.count", 2);
    // Relationship filter (EXISTS correlated to the derived table).
    let q = "{ post_stats(args: {author: 1}, where: {comments: {user_id: {_eq: 3}}}) { post_id } }";
    let r = env.must_gql(&admin, q, json!({})).await;
    want_ids("relationship filter", ints(&r, "post_stats", "post_id"), &[1]);
    // A string join: the result column's collation is read from the database
    // and matches users.username, so the declared relationship and its filter
    // work.
    let q = r#"{ logins(where: {user: {email: {_eq: "grace@example.com"}}}) { login len user { name } } }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    want_len(&r, "logins", 1);
    want_string(&r, "logins.0.user.name", "Grace Hopper");
    want_int(&r, "logins.0.len", 5);
    let q = r#"{ post_stats(args: {author: 1}, where: {author: {name: {_eq: "nobody"}}}) { post_id } }"#;
    want_len(&env.must_gql(&admin, q, json!({})).await, "post_stats", 0);

    // The target's permissions apply: the author role reads users.id/name
    // only, so it cannot select a hidden column through author.
    let grace = env.token("author", 2);
    let r = env.must_gql(&grace, "{ post_stats { author { name } comments { id } } }", json!({})).await;
    want_string(&r, "post_stats.0.author.name", "Grace Hopper");
    env.gql(&grace, "{ post_stats { author { email } } }", json!({})).await.must_fail("Cannot query field");
    // filterable_columns lists views and title only, so author_id (the join
    // column) is not filterable and relationship filters are withheld.
    let q = r#"{ post_stats(where: {author: {name: {_eq: "x"}}}) { post_id } }"#;
    env.gql(&grace, q, json!({})).await.must_fail("author");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_native_query_validation_and_reload() {
    let Some(mut env) = native_env().await else { return };
    let admin = env.token("admin", 4);

    // Each entry joins the working ones.
    for (entry, want) in [
        // Writes are rejected before they reach the database.
        ("  wipe:\n    sql: \"DELETE FROM posts\"\n", "only SELECT"),
        ("  wipe:\n    sql: \"WITH x AS (SELECT 1) DELETE FROM posts\"\n", "DELETE is not allowed"),
        ("  two:\n    sql: \"SELECT 1 AS a; DELETE FROM posts\"\n", "only one statement"),
        ("  lock:\n    sql: \"SELECT id FROM posts FOR UPDATE\"\n", "UPDATE is not allowed"),
        // Parameters must be declared; claims are presets, not SQL.
        ("  q:\n    sql: \"SELECT id FROM posts WHERE id = :id\"\n", "parameter :id is not declared"),
        ("  q:\n    sql: \"SELECT id FROM posts WHERE author_id = :jwt.sub\"\n", "claims are not referenced"),
        // Bad SQL fails at build time with a clear error.
        ("  q:\n    sql: \"SELECT nope FROM posts\"\n", "native_queries.q.sql: the statement does not run"),
        ("  q:\n    sql: \"SELECT id, id FROM posts\"\n", "native_queries.q"),
        ("  q:\n    sql: \"SELECT id FROM posts\"\n    key: [missing]\n", "native_queries.q.key"),
        ("  q:\n    sql: \"SELECT id, body FROM posts\"\n    key: [body]\n", "cannot be a key column"),
        (
            "  q:\n    sql: \"SELECT id FROM posts\"\n    relationships:\n      u: {type: object, target: users, mapping: {id: email}}\n",
            "join-compatible",
        ),
        (
            "  q:\n    sql: \"SELECT username COLLATE utf8mb4_general_ci AS login FROM users\"\n    relationships:\n      u: {type: object, target: users, mapping: {login: username}}\n",
            "collation",
        ),
        ("  posts_connection:\n    sql: \"SELECT id FROM posts\"\n", "collides"),
    ] {
        want_err(entry, env.reload_extra(&format!("{NATIVE_YAML}{entry}")).await, &[want]);
    }

    // After every rejected reload the previous schema still serves, and the
    // table was never written.
    env.must_gql(&admin, "{ post_stats(args: {author: 1}) { post_id } }", json!({})).await;
    assert_eq!(env.query_int("SELECT COUNT(*) FROM posts", &[]).await, 4);

    want_ok("the original queries", env.reload_extra(NATIVE_YAML).await);
    // A role filter naming a column the statement does not return fails the
    // reload.
    let bad = replace_once(NATIVE_ROLES, r#"filter: "rnk = 1""#, r#"filter: "no_such_col = 1""#);
    want_err("bad role filter", env.reload(&bad).await, &["verifying the filter"]);
    // A preset for an undeclared argument fails too.
    let bad = replace_once(NATIVE_ROLES, r#"presets: {author: ":jwt.sub"}"#, r#"presets: {writer: ":jwt.sub"}"#);
    want_err("bad preset", env.reload(&bad).await, &["not a declared argument"]);

    // A valid reload adds a query (and its grant).
    want_ok("the original roles", env.reload(NATIVE_ROLES).await);
    let more = format!("{NATIVE_YAML}  user_names:\n    sql: \"SELECT id, name FROM users\"\n");
    want_ok("a new query", env.reload_extra(&more).await);
    let granted =
        replace_once(NATIVE_ROLES, "      titles_like: true\n", "      titles_like: true\n      user_names: true\n");
    want_ok("its grant", env.reload(&granted).await);
    let r = env.must_gql(&admin, "{ user_names(limit: 2) { id name } }", json!({})).await;
    want_len(&r, "user_names", 2);
}

/// Runs the native query examples of the demo gqlgate.yaml over the demo
/// seed, as the three demo roles.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_demo_config_native_queries() {
    let demo = demo_config();
    assert!(!demo.native_queries.is_empty(), "the demo config no longer shows native queries");
    let setup = Setup::default().sql([demo_modeling_sql()]).config(move |c| use_demo_schema(c, &demo));
    let Some(env) = Env::new(setup).await else { return };

    let admin = env.token("admin", 4);
    let q =
        r#"{ author_activity(args: {since: "2026-02-01"}) { author_id name posts views view_rank author { email } } }"#;
    // Grace (Mar 2) and Alan (Feb 20).
    want_len(&env.must_gql(&admin, q, json!({})).await, "author_activity", 2);
    let q = "{ author_activity_connection(first: 1) { nodes { author_id } page_info { has_next_page } total_count } }";
    let r = env.must_gql(&admin, q, json!({})).await;
    want_int(&r, "author_activity_connection.nodes.0.author_id", 1);
    want_int(&r, "author_activity_connection.total_count", 3);

    // The inbox of the caller only: author 1 owns posts 1 and 2 (comments 1
    // and 2 on post 1); the argument cannot be passed.
    let ada = env.token("author", 1);
    let q = "{ comment_inbox_connection { nodes { comment_id post_title commenter { name } post { id } } } }";
    let r = env.must_gql(&ada, q, json!({})).await;
    want_len(&r, "comment_inbox_connection.nodes", 2);
    want_string(&r, "comment_inbox_connection.nodes.0.commenter.name", "Grace Hopper");
    env.gql(&ada, "{ comment_inbox(args: {author: 2}) { comment_id } }", json!({})).await.must_fail("args");

    // anonymous: top 3 by views, without the raw counts; no inbox.
    let r = env.must_gql("", "{ author_activity { name posts view_rank } }", json!({})).await;
    want_len(&r, "author_activity", 3);
    env.gql("", "{ author_activity { views } }", json!({})).await.must_fail("Cannot query field");
    let q = "{ comment_inbox(args: {author: 1}) { comment_id } }";
    env.gql("", q, json!({})).await.must_fail("Cannot query field");
}

/// A native query whose Int argument is preset from the sub claim in the
/// "(:x IS NULL OR col = :x)" style, where a NULL binding would mean "every
/// author".
const SCOPED_YAML: &str = "native_queries:
  scoped_posts:
    sql: |
      SELECT /*+ USE_INDEX(posts, fk_posts_author) */ id, author_id
      FROM posts WHERE (:author IS NULL OR author_id = :author)
    arguments:
      author: Int!
    key: [id]
";

const SCOPED_ROLES: &str = r#"roles:
  admin:
    native_queries:
      scoped_posts: true
  author:
    native_queries:
      scoped_posts:
        allow: true
        presets: {author: ":jwt.sub"}
  anonymous:
    tables:
      users: {select: {allow: true, columns: [id]}}
"#;

/// A claim that does not fit the preset argument's type exactly (out of the
/// Int range, fractional, boolean or null) fails the request; it is never
/// bound as NULL or truncated to another user's id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_native_query_preset_claim_coercion() {
    let Some(env) = Env::new(Setup::default().extra_yaml(SCOPED_YAML).roles_yaml(SCOPED_ROLES)).await else { return };

    // admin passes the argument; the optimizer hint reaches TiDB intact.
    let q = "{ scoped_posts(args: {author: 1}) { id author_id } }";
    let r = env.must_gql(&env.token("admin", 4), q, json!({})).await;
    want_id_set("admin scoped_posts(author: 1)", r.ids("scoped_posts"), &[1, 2]);

    // author: the preset scopes the rows to the caller (string or numeric
    // sub).
    for sub in [json!("2"), json!(2)] {
        let r = env.must_gql(&env.token("author", sub.clone()), "{ scoped_posts { id author_id } }", json!({})).await;
        want_ids(&format!("author sub={sub}"), r.ids("scoped_posts"), &[3]);
    }
    // The argument cannot be passed by this role.
    let q = "{ scoped_posts(args: {author: 1}) { id } }";
    env.gql(&env.token("author", "2"), q, json!({})).await.must_fail("args");

    for (sub, want) in [
        (json!("3000000000"), "range of Int"),
        (json!(3000000000_i64), "range of Int"),
        (json!(1.9), "is not an integer"),
        (json!("1.9"), "is not an integer"),
        (json!(true), "is not an integer"),
        (json!(null), "null"),
    ] {
        let token = env.sign_claims(json!({"role": "author", "sub": sub}));
        env.gql(&token, "{ scoped_posts { id author_id } }", json!({})).await.must_fail(want);
        env.gql(&token, "{ scoped_posts_connection { nodes { id } } }", json!({})).await.must_fail(want);
    }
}

/// Literal presets that do not fit their argument and native root fields that
/// a table's generated fields already have fail the build (startup and hot
/// reload) instead of failing every request or hiding the table's field.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_native_query_build_checks_on_reload() {
    let setup = Setup::default().extra_yaml(SCOPED_YAML).roles_yaml(SCOPED_ROLES);
    let Some(mut env) = Env::new(setup).await else { return };
    let grace = env.token("author", 2);
    let preset = |value: &str| replace_once(SCOPED_ROLES, r#"":jwt.sub""#, &format!("{value:?}"));

    let res = env.reload(&preset("not-a-number")).await;
    want_err("bad literal preset", res, &[r#""not-a-number" is not an integer"#]);
    want_err("out-of-range literal preset", env.reload(&preset("3000000000")).await, &["range of Int"]);
    want_ok("the original roles", env.reload(SCOPED_ROLES).await);
    for name in ["users_by_email", "users_list"] {
        let extra = format!("{SCOPED_YAML}  {name}:\n    sql: \"SELECT id FROM users\"\n");
        let want = format!(r#""{name}" for native query "{name}" collides with table users"#);
        want_err(name, env.reload_extra(&extra).await, &[&want]);
    }
    let extra = format!(
        "{SCOPED_YAML}  q:\n    sql: \"SELECT id FROM users\"\n    root_fields: {{list: {{name: users_by_username}}}}\n"
    );
    want_err("native root field users_by_username", env.reload_extra(&extra).await, &["collides with table users"]);

    // The previous schema still serves; a valid literal preset works.
    let r = env.must_gql(&grace, "{ scoped_posts { id } }", json!({})).await;
    want_ids("after rejected reloads", r.ids("scoped_posts"), &[3]);
    want_ok("the original queries", env.reload_extra(SCOPED_YAML).await);
    want_ok("a valid literal preset", env.reload(&preset("1")).await);
    let r = env.must_gql(&grace, "{ scoped_posts { id } }", json!({})).await;
    want_id_set("literal preset 1", r.ids("scoped_posts"), &[1, 2]);
}
