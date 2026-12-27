//! End-to-end tests for aggregates: per-column count / count_distinct /
//! approx_count_distinct, the statistical functions, 64-bit count types, and
//! nested <rel>_aggregate fields on array relationships.
//!
//! Fixture recap (testdata/blog.sql): posts 1 (ada, views 420, rating 4.9),
//! 2 (ada, unpublished, views 3, rating NULL, published_on NULL), 3 (grace,
//! 250, 4.5), 4 (alan, 999, 5.0). Comments: 1 on post 1 by grace, 2 on post 1
//! by alan, 3 on post 3 by ada, 4 on post 4 by ada, 5 on post 4 by grace.

use gqlgate_config::{COUNT_TYPE_BIG_INT, COUNT_TYPE_INT};
use serde_json::json;

use crate::harness::{DEFAULT_ROLES_YAML, Env, Setup, demo_config, demo_modeling_sql};
use crate::helpers::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_aggregate_count_columns_and_distinct() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let admin = env.token("admin", 4);

    let q = "{ posts_aggregate {
        count
        count_columns { rating published_on body }
        count_distinct { author_id published }
        approx_count_distinct { author_id }
    } }";
    let r = env.must_gql(&admin, q, json!(null)).await;
    want_int(&r, "posts_aggregate.count", 4);
    want_int(&r, "posts_aggregate.count_columns.rating", 3); // post 2 has no rating
    want_int(&r, "posts_aggregate.count_columns.published_on", 3);
    want_int(&r, "posts_aggregate.count_columns.body", 4);
    want_int(&r, "posts_aggregate.count_distinct.author_id", 3);
    want_int(&r, "posts_aggregate.count_distinct.published", 2);
    want_int(&r, "posts_aggregate.approx_count_distinct.author_id", 3);

    // where narrows the rows the counts run over.
    let q = "{ posts_aggregate(where: {author_id: {_eq: 1}}) {
        count count_columns { rating } count_distinct { author_id } } }";
    let r = env.must_gql(&admin, q, json!(null)).await;
    want_int(&r, "posts_aggregate.count", 2);
    want_int(&r, "posts_aggregate.count_columns.rating", 1);
    want_int(&r, "posts_aggregate.count_distinct.author_id", 1);

    // The role row filter applies (anonymous sees published posts only) ...
    let q = "{ posts_aggregate { count count_columns { published_on } count_distinct { author_id title } } }";
    let r = env.must_gql("", q, json!(null)).await;
    want_int(&r, "posts_aggregate.count", 3);
    want_int(&r, "posts_aggregate.count_columns.published_on", 3);
    want_int(&r, "posts_aggregate.count_distinct.author_id", 3);
    want_int(&r, "posts_aggregate.count_distinct.title", 3);

    // ... and hidden columns can be neither counted nor distinct-counted.
    // Large values (TEXT, JSON) are not offered for distinct counts.
    let author = env.token("author", 1);
    for (token, q, want) in [
        ("", "{ posts_aggregate { count_columns { published } } }", "published"),
        ("", "{ posts_aggregate { count_distinct { views } } }", "views"),
        ("", "{ posts_aggregate { approx_count_distinct { rating } } }", "rating"),
        (&author, "{ users_aggregate { count_distinct { email } } }", "email"),
        (&author, "{ users_aggregate { count_columns { balance } } }", "balance"),
        (&admin, "{ posts_aggregate { count_distinct { body } } }", "body"),
        (&admin, "{ users_aggregate { approx_count_distinct { metadata } } }", "metadata"),
    ] {
        env.gql(token, q, json!(null)).await.must_fail(want);
    }
    let r = env.must_gql(&author, "{ users_aggregate { count_distinct { is_active } } }", json!(null)).await;
    want_int(&r, "users_aggregate.count_distinct.is_active", 2);
    let r = env.must_gql(&admin, "{ users_aggregate { count_columns { metadata } } }", json!(null)).await;
    want_int(&r, "users_aggregate.count_columns.metadata", 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_aggregate_statistics() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let admin = env.token("admin", 4);

    let q = "{ posts_aggregate {
        stddev { views rating } stddev_pop { views } stddev_samp { views }
        variance { views } var_pop { views } var_samp { views rating }
    } }";
    let r = env.must_gql(&admin, q, json!(null)).await;
    // stddev/variance are the SAMPLE statistics (as in Hasura/PostgreSQL).
    for (path, expr) in [
        ("posts_aggregate.stddev.views", "STDDEV_SAMP(views)"),
        ("posts_aggregate.stddev.rating", "STDDEV_SAMP(rating)"),
        ("posts_aggregate.stddev_pop.views", "STDDEV_POP(views)"),
        ("posts_aggregate.stddev_samp.views", "STDDEV_SAMP(views)"),
        ("posts_aggregate.variance.views", "VAR_SAMP(views)"),
        ("posts_aggregate.var_pop.views", "VAR_POP(views)"),
        ("posts_aggregate.var_samp.views", "VAR_SAMP(views)"),
        ("posts_aggregate.var_samp.rating", "VAR_SAMP(rating)"),
    ] {
        let want = env.query_string(&format!("SELECT {expr} FROM posts"), &[]).await;
        let want: f64 = want.parse().unwrap_or_else(|e| panic!("{expr} = {want:?}: {e}"));
        let got = float(&r, path);
        assert!((got - want).abs() <= 1e-6 * want.abs().max(1.0), "{path} = {got}, want {want} ({expr})");
    }
    let (pop, samp) = (float(&r, "posts_aggregate.stddev_pop.views"), float(&r, "posts_aggregate.stddev_samp.views"));
    assert!(pop < samp, "population stddev {pop} should be below sample stddev {samp}");

    // One row: the sample statistics are null, the population ones 0.
    let q = "{ posts_aggregate(where: {id: {_eq: 3}}) { stddev { views } var_pop { views } } }";
    let r = env.must_gql(&admin, q, json!(null)).await;
    want_null(&r, "posts_aggregate.stddev.views");
    assert_eq!(float(&r, "posts_aggregate.var_pop.views"), 0.0, "var_pop over one row");
    // No rows: null.
    let q = "{ posts_aggregate(where: {id: {_eq: 99}}) { count stddev_pop { views } count_distinct { title } } }";
    let r = env.must_gql(&admin, q, json!(null)).await;
    want_int(&r, "posts_aggregate.count", 0);
    want_null(&r, "posts_aggregate.stddev_pop.views");
    want_int(&r, "posts_aggregate.count_distinct.title", 0);

    // Statistics only on numeric columns, and only readable ones.
    env.gql(&admin, "{ posts_aggregate { stddev { title } } }", json!(null)).await.must_fail("title");
    let r = env.must_gql("", "{ posts_aggregate { var_samp { author_id } } }", json!(null)).await;
    // authors 1, 2, 3
    assert_eq!(float(&r, "posts_aggregate.var_samp.author_id"), 1.0, "anonymous var_samp(author_id)");
    env.gql("", "{ posts_aggregate { stddev { views } } }", json!(null)).await.must_fail("views");
    env.gql("", "{ posts_aggregate { variance { rating } } }", json!(null)).await.must_fail("rating");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_aggregate64_bit() {
    let setup = Setup::default()
        .sql([
            "CREATE TABLE ledger (id BIGINT PRIMARY KEY, amount BIGINT NOT NULL, note VARCHAR(20) NULL)",
            "INSERT INTO ledger VALUES (1, 9223372036854775000, 'a'), (2, 9223372036854775000, 'b'), \
             (3, 9007199254740993, NULL)",
        ])
        .config(|c| c.schema_gen.count_type = COUNT_TYPE_BIG_INT.to_owned());
    let Some(env) = Env::new(setup).await else { return };
    let admin = env.token("admin", 4);

    // With count_type: BigInt counts are 64-bit (wire format: a JSON number) ...
    for (ty, field) in [
        ("posts_aggregate_result", "count"),
        ("posts_connection", "total_count"),
        ("mutation_response", "affected_rows"),
        ("posts_count_distinct_fields", "author_id"),
        ("posts_count_columns_fields", "title"),
        ("posts_count_distinct_approx_fields", "title"),
    ] {
        assert_eq!(type_of_field(&env, &admin, ty, field).await, "BigInt!", "{ty}.{field}");
    }
    // ... and integer sums are exact Decimals: this one exceeds int64.
    let q = "{ ledger_aggregate { count sum { amount } count_columns { note } } }";
    let r = env.must_gql(&admin, q, json!(null)).await;
    want_int(&r, "ledger_aggregate.count", 3);
    want_int(&r, "ledger_aggregate.count_columns.note", 2);
    want_string(&r, "ledger_aggregate.sum.amount", "18455751272964290993");
    assert_eq!(env.query_string("SELECT SUM(amount) FROM ledger", &[]).await, "18455751272964290993");

    // Mutations and connections keep working with 64-bit counts.
    let q = r#"mutation { update_ledger(where: {id: {_lte: 2}}, _set: {note: "z"}) { affected_rows } }"#;
    want_int(&env.must_gql(&admin, q, json!(null)).await, "update_ledger.affected_rows", 2);
    let r = env.must_gql(&admin, "{ ledger_connection(first: 1) { total_count } }", json!(null)).await;
    want_int(&r, "ledger_connection.total_count", 3);
}

/// A config without count_type (every config written before it existed) keeps
/// the Int! count fields; Int can also be set explicitly. The new per-column
/// counts are BigInt! either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_aggregate_count_type_default() {
    let explicit = Setup::default().config(|c| c.schema_gen.count_type = COUNT_TYPE_INT.to_owned());
    for (name, setup) in [("default", Setup::default()), ("explicit", explicit)] {
        let Some(env) = Env::new(setup).await else { return };
        assert_eq!(env.config.schema_gen.count_type, COUNT_TYPE_INT, "{name}");
        let admin = env.token("admin", 4);
        for (ty, field, want) in [
            ("posts_aggregate_result", "count", "Int!"),
            ("posts_connection", "total_count", "Int!"),
            ("mutation_response", "affected_rows", "Int!"),
            ("posts_count_distinct_fields", "author_id", "BigInt!"),
        ] {
            assert_eq!(type_of_field(&env, &admin, ty, field).await, want, "{name}: {ty}.{field}");
        }
        let q = "{ posts_aggregate { count count_distinct { author_id } } }";
        let r = env.must_gql(&admin, q, json!(null)).await;
        want_int(&r, "posts_aggregate.count", 4);
        want_int(&r, "posts_aggregate.count_distinct.author_id", 3);
        // The anonymous role sees the same Int! type over its own rows.
        let q = "{ posts_aggregate { count } posts_connection { total_count } }";
        let anon = env.must_gql("", q, json!(null)).await;
        want_int(&anon, "posts_aggregate.count", 3);
        want_int(&anon, "posts_connection.total_count", 3);
    }
}

/// Tables <t> and <t>_approx (or <t>_count, <t>_stddev ...) coexist; the
/// aggregate type names stay distinct.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_aggregate_table_suffix_names() {
    let setup = Setup::default().sql([
        "CREATE TABLE events (id BIGINT PRIMARY KEY, kind VARCHAR(20) NOT NULL)",
        "CREATE TABLE events_approx (id BIGINT PRIMARY KEY, kind VARCHAR(20) NOT NULL)",
        "CREATE TABLE events_count (id BIGINT PRIMARY KEY, n INT NOT NULL)",
        "INSERT INTO events VALUES (1, 'a'), (2, 'a'), (3, 'b')",
        "INSERT INTO events_approx VALUES (1, 'x')",
    ]);
    let Some(env) = Env::new(setup).await else { return };
    let admin = env.token("admin", 4);
    let q = "{
        events_aggregate { count_distinct { kind } approx_count_distinct { kind } }
        events_approx_aggregate { count_distinct { kind } approx_count_distinct { kind } }
    }";
    let r = env.must_gql(&admin, q, json!(null)).await;
    want_int(&r, "events_aggregate.count_distinct.kind", 2);
    want_int(&r, "events_aggregate.approx_count_distinct.kind", 2);
    want_int(&r, "events_approx_aggregate.count_distinct.kind", 1);
    for ty in ["events_count_distinct_approx_fields", "events_approx_count_distinct_fields"] {
        assert_eq!(type_of_field(&env, &admin, ty, "kind").await, "BigInt!", "{ty}.kind");
    }
    // The anonymous role has no grant on these tables at all.
    env.gql("", "{ events_aggregate { count } }", json!(null)).await.must_fail("events_aggregate");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_nested_aggregates() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let admin = env.token("admin", 4);

    let q = "{ users_connection { nodes {
        id
        posts_aggregate { count sum { views } max { views } avg { rating } count_distinct { published } }
        comments_aggregate { count }
        published: posts_aggregate(where: {published: {_eq: true}}) { count }
        commented_by_grace: posts_aggregate(where: {comments: {user_id: {_eq: 2}}}) { count }
    } } }";
    let r = env.must_gql(&admin, q, json!(null)).await;
    want_ids("users", r.ids("users_connection.nodes"), &[1, 2, 3, 4]);
    // posts, sum, max, comments, published, commented by grace
    for (i, (posts, sum, max, comments, published, by_grace)) in [
        (2, 423, 420, 2, 1, 1), // ada: posts 1, 2; comments 3, 4
        (1, 250, 250, 2, 1, 0), // grace: post 3; comments 1, 5
        (1, 999, 999, 1, 1, 1), // alan: post 4; comment 2
        (0, 0, 0, 0, 0, 0),     // root: nothing
    ]
    .into_iter()
    .enumerate()
    {
        let p = |field: &str| format!("users_connection.nodes.{i}.{field}");
        want_int(&r, &p("posts_aggregate.count"), posts);
        want_int(&r, &p("comments_aggregate.count"), comments);
        want_int(&r, &p("published.count"), published);
        want_int(&r, &p("commented_by_grace.count"), by_grace);
        if posts == 0 {
            want_null(&r, &p("posts_aggregate.sum.views"));
            want_null(&r, &p("posts_aggregate.max.views"));
            want_null(&r, &p("posts_aggregate.avg.rating"));
            want_int(&r, &p("posts_aggregate.count_distinct.published"), 0);
            continue;
        }
        want_int(&r, &p("posts_aggregate.sum.views"), sum);
        want_int(&r, &p("posts_aggregate.max.views"), max);
    }
    let avg = float(&r, "users_connection.nodes.0.posts_aggregate.avg.rating");
    assert_eq!(avg, 4.9, "ada avg(rating) (NULL ignored)");

    // Two levels deep, through by_pk and inside fragments.
    let q = "
        fragment C on comments_aggregate_result { count count_distinct { user_id } }
        { users_by_pk(id: 1) { posts(order_by: [{id: asc}]) { id comments_aggregate { ...C } } } }";
    let r = env.must_gql(&admin, q, json!(null)).await;
    want_int(&r, "users_by_pk.posts.0.comments_aggregate.count", 2);
    want_int(&r, "users_by_pk.posts.0.comments_aggregate.count_distinct.user_id", 2);
    want_int(&r, "users_by_pk.posts.1.comments_aggregate.count", 0);

    // The child role row filter applies: anonymous only sees published posts.
    let q = "{ users_connection { nodes { id posts_aggregate { count count_columns { body } } } } }";
    let r = env.must_gql("", q, json!(null)).await;
    want_int(&r, "users_connection.nodes.0.posts_aggregate.count", 1);
    want_int(&r, "users_connection.nodes.0.posts_aggregate.count_columns.body", 1);

    // Negative RBAC: hidden child columns can be neither aggregated nor
    // filtered in the nested where, and only operators the role may use work.
    for (q, vars, want) in [
        ("{ users_connection { nodes { posts_aggregate { sum { views } } } } }", json!(null), "views"),
        (
            "{ users_connection { nodes { posts_aggregate { count_distinct { published } } } } }",
            json!(null),
            "published",
        ),
        (
            "{ users_connection { nodes { posts_aggregate(where: {published: {_eq: false}}) { count } } } }",
            json!(null),
            "published",
        ),
        (
            "query($w: posts_bool_exp) { users_connection { nodes { posts_aggregate(where: $w) { count } } } }",
            json!({"w": {"body": {"_icontains": "x"}}}),
            "body",
        ),
        (
            r#"{ users_connection { nodes { posts_aggregate(where: {title: {_regex: "."}}) { count } } } }"#,
            json!(null),
            "_regex",
        ),
    ] {
        env.gql("", q, vars).await.must_fail(want);
    }
    // Object relationships have no aggregate.
    env.gql(&admin, "{ posts_connection { nodes { author_aggregate { count } } } }", json!(null))
        .await
        .must_fail("author_aggregate");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_nested_aggregate_role_permissions() {
    // reviewer: posts are limited to published ones without the views
    // column, comments to the reviewer's own, and the comments FK column is
    // hidden (so the list field cannot batch, but the aggregate still does).
    let reviewer = r#"
  reviewer:
    tables:
      users:
        select:
          allow: true
          columns: [id, name]
      posts:
        select:
          allow: true
          columns: [id, author_id, title, rating]
          filter: "published = 1"
      comments:
        select:
          allow: true
          columns: [id, user_id, body]
          filter: "user_id = :jwt.sub"
"#;
    let setup = Setup::default().roles_yaml(DEFAULT_ROLES_YAML.to_owned() + reviewer);
    let Some(env) = Env::new(setup).await else { return };
    let grace = env.token("reviewer", 2);
    let q = "{
        users_connection { nodes { id posts_aggregate { count max { rating } } comments_aggregate { count } } }
        posts_connection { nodes { id comments_aggregate { count } comments { id } } }
    }";
    let r = env.must_gql(&grace, q, json!(null)).await;
    // users: ada has only post 1 published; grace's comments are 1 and 5.
    want_int(&r, "users_connection.nodes.0.posts_aggregate.count", 1);
    assert_eq!(float(&r, "users_connection.nodes.0.posts_aggregate.max.rating"), 4.9, "ada max(rating)");
    want_int(&r, "users_connection.nodes.1.comments_aggregate.count", 2);
    want_int(&r, "users_connection.nodes.0.comments_aggregate.count", 0); // ada's comments are not grace's
    // posts 1, 3, 4 are visible; grace commented on 1 and 4.
    want_ids("reviewer posts", r.ids("posts_connection.nodes"), &[1, 3, 4]);
    for (i, want) in [1, 0, 1].into_iter().enumerate() {
        let p = format!("posts_connection.nodes.{i}");
        want_int(&r, &format!("{p}.comments_aggregate.count"), want);
        let n = r.list(&format!("{p}.comments")).len() as i64;
        assert_eq!(n, want, "{p}: the list and the aggregate disagree");
    }

    // The same request as admin counts everything.
    let q = "{ posts_by_pk(id: 4) { comments_aggregate { count } } }";
    want_int(&env.must_gql(&env.token("admin", 4), q, json!(null)).await, "posts_by_pk.comments_aggregate.count", 2);

    // Negative RBAC for the reviewer.
    for (q, want) in [
        ("{ users_connection { nodes { posts_aggregate { sum { views } } } } }", "views"),
        ("{ posts_connection { nodes { comments_aggregate { count_distinct { post_id } } } } }", "post_id"),
        ("{ posts_connection { nodes { comments_aggregate(where: {post_id: {_eq: 1}}) { count } } } }", "post_id"),
        ("{ users_connection { nodes { posts_aggregate(where: {published: {_eq: false}}) { count } } } }", "published"),
    ] {
        env.gql(&grace, q, json!(null)).await.must_fail(want);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_nested_aggregate_composite_key() {
    let setup = Setup::default().sql([
        "CREATE TABLE shelves (aisle INT NOT NULL, slot INT NOT NULL, label VARCHAR(20) NOT NULL, \
         PRIMARY KEY (aisle, slot))",
        "CREATE TABLE items (id BIGINT PRIMARY KEY, aisle INT NOT NULL, slot INT NOT NULL, qty INT NOT NULL, \
         CONSTRAINT fk_items_shelf FOREIGN KEY (aisle, slot) REFERENCES shelves (aisle, slot))",
        "INSERT INTO shelves VALUES (1, 1, 'a'), (1, 2, 'b'), (2, 1, 'c')",
        "INSERT INTO items VALUES (1, 1, 1, 5), (2, 1, 1, 7), (3, 1, 2, 1), (4, 2, 1, 10), (5, 2, 1, 10), (6, 2, 1, 4)",
    ]);
    let Some(env) = Env::new(setup).await else { return };
    let q = "{ shelves_connection { nodes {
        label items_aggregate { count sum { qty } count_distinct { qty } var_pop { qty } } } } }";
    let r = env.must_gql(&env.token("admin", 4), q, json!(null)).await;
    for (i, (count, sum, distinct)) in [(2, 12, 2), (1, 1, 1), (3, 24, 2)].into_iter().enumerate() {
        let p = format!("shelves_connection.nodes.{i}.items_aggregate.");
        want_int(&r, &format!("{p}count"), count);
        want_int(&r, &format!("{p}sum.qty"), sum);
        want_int(&r, &format!("{p}count_distinct.qty"), distinct);
    }
    let v = float(&r, "shelves_connection.nodes.0.items_aggregate.var_pop.qty");
    assert_eq!(v, 1.0, "var_pop(qty) of shelf a");
}

/// Proves the nested aggregate runs one GROUP BY query per batch of parents,
/// not one per parent, using TiDB's statement summary for this test's private
/// database.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_nested_aggregate_batching() {
    let setup = Setup::default().sql([
        "INSERT INTO users (id, username, password, name, email) VALUES (5, 'u5', 'x', 'U5', 'u5@x'), \
         (6, 'u6', 'x', 'U6', 'u6@x'), (7, 'u7', 'x', 'U7', 'u7@x'), (8, 'u8', 'x', 'U8', 'u8@x')",
        "INSERT INTO posts (author_id, title, views) VALUES (5, 'p5', 1), (6, 'p6', 2), (7, 'p7', 3), (8, 'p8', 4), \
         (8, 'p8b', 5)",
    ]);
    let Some(env) = Env::new(setup).await else { return };
    // A server without the variable has no statement summary either.
    let enabled = env.db.query("SELECT CONCAT(@@tidb_enable_stmt_summary)", &[]).await.map(|r| r.rows);
    let on = |v: &str| v == "1" || v.eq_ignore_ascii_case("ON");
    if !matches!(&enabled, Ok(rows) if rows.iter().flatten().any(|v| v.as_str().is_some_and(on))) {
        eprintln!("statement summary unavailable ({enabled:?}); skipping");
        return;
    }
    let q = "{ users_connection { nodes { id posts_aggregate { count stddev_pop { views } } } } }";
    let r = env.must_gql(&env.token("admin", 4), q, json!(null)).await;
    assert_eq!(r.list("users_connection.nodes").len(), 8, "users: {}", r.raw);
    want_int(&r, "users_connection.nodes.7.posts_aggregate.count", 2);
    let v = float(&r, "users_connection.nodes.7.posts_aggregate.stddev_pop.views");
    assert_eq!(v, 0.5, "stddev_pop for user 8");
    let n = env
        .query_int(
            "SELECT COALESCE(SUM(EXEC_COUNT), 0) FROM information_schema.statements_summary
             WHERE LOWER(DIGEST_TEXT) LIKE '%stddev_pop%group by%' AND QUERY_SAMPLE_TEXT LIKE ?",
            &[format!("%{}%", env.db_name).into()],
        )
        .await;
    assert_eq!(n, 1, "the nested aggregate ran {n} GROUP BY queries for 8 parents, want 1");
}

/// Runs the README aggregate examples against the roles and schema_gen
/// settings of the demo gqlgate.yaml.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_demo_config_aggregates() {
    if std::env::var_os(crate::harness::ENV_DSN).is_none() {
        return;
    }
    let demo = demo_config();
    let setup = Setup::default().sql([demo_modeling_sql()]).config(|c| {
        c.roles = demo.roles;
        c.schema_gen = demo.schema_gen;
        c.tables = demo.tables;
        c.json_types = demo.json_types;
        c.native_queries = demo.native_queries;
    });
    let Some(env) = Env::new(setup).await else { return };

    let q = "{ users_connection { nodes {
        name
        posts_aggregate { count max { published_on } count_distinct { title } }
        comments_aggregate { count }
    } } }";
    let r = env.must_gql("", q, json!(null)).await;
    want_int(&r, "users_connection.nodes.0.posts_aggregate.count", 1); // ada's draft is hidden
    want_string(&r, "users_connection.nodes.0.posts_aggregate.max.published_on", "2026-01-15");
    want_int(&r, "users_connection.nodes.1.comments_aggregate.count", 2);

    let admin = env.token("admin", 4);
    let q = "{ posts_aggregate(where: {published: {_eq: true}}) {
        count avg { views } sum { views } min { views } max { published_on }
        count_columns { rating } count_distinct { author_id } approx_count_distinct { author_id }
        stddev { views } variance { views } stddev_pop { views } var_pop { views } stddev_samp { views } var_samp { views }
    } }";
    let r = env.must_gql(&admin, q, json!(null)).await;
    want_int(&r, "posts_aggregate.count", 3);
    want_int(&r, "posts_aggregate.sum.views", 420 + 250 + 999);
    let q = "{ users_connection { nodes {
        name
        posts_aggregate { count sum { views } max { published_on } }
        published: posts_aggregate(where: {published: {_eq: true}}) { count }
        commented: posts_aggregate(where: {comments: {user_id: {_eq: 2}}}) { count }
    } } }";
    let r = env.must_gql(&admin, q, json!(null)).await;
    want_int(&r, "users_connection.nodes.0.posts_aggregate.count", 2);
    want_int(&r, "users_connection.nodes.0.published.count", 1);
    want_int(&r, "users_connection.nodes.0.commented.count", 1);
    // The demo's anonymous filter surface also governs nested where.
    let q = r#"{ users_connection { nodes { posts_aggregate(where: {title: {_ilike: "%a%"}}) { count } } } }"#;
    env.gql("", q, json!(null)).await.must_fail("_ilike");
}
