//! Regression tests for the filter surface's edge cases: relationship filters
//! over join columns hidden from `where`, an explicitly empty operator list,
//! and the index-friendly exact-case _starts_with on *_ci columns.

use serde_json::{Value as Json, json};

use crate::harness::{Env, Setup};
use crate::helpers::*;

/// Hide FK join columns from `where` (while keeping them readable) and switch
/// filtering off with an empty operator list.
const JOIN_COLUMN_ROLES: &str = r#"roles:
  admin:
    tables:
      "*":
        select: true
  fkhidden:
    tables:
      posts:
        select:
          allow: true
          columns: [id, author_id, title]
          filterable_columns: [id, title]
      users:
        select: true
      comments:
        select: true
  fkshown:
    tables:
      posts:
        select:
          allow: true
          columns: [id, author_id, title]
          filterable_columns: [id, author_id, title]
      users:
        select: true
  idhidden:
    tables:
      users:
        select:
          allow: true
          columns: [id, name]
          filterable_columns: [name]
      posts:
        select: true
  noops:
    tables:
      posts:
        select:
          allow: true
          filter_operators: []
      users:
        select: true
  anonymous:
    tables:
      posts:
        select: true
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_filter_surface_hidden_join_columns() {
    let Some(mut env) = Env::new(Setup::default().roles_yaml(JOIN_COLUMN_ROLES)).await else { return };
    let pq = "query($w: posts_bool_exp) { posts_connection(where: $w) { nodes { id } } }";
    let uq = "query($w: users_bool_exp) { users_connection(where: $w) { nodes { id } } }";
    let posts = |token: &str, w: Json| ids(&env, token, pq, "posts_connection.nodes", json!({"w": w}));
    let users = |token: &str, w: Json| ids(&env, token, uq, "users_connection.nodes", json!({"w": w}));
    let author_id2 = json!({"author": {"id": {"_eq": 2}}});

    // A role that may filter on author_id may also filter through author.
    let fkshown = env.token("fkshown", 1);
    want_ids("fkshown author.id", posts(&fkshown, author_id2.clone()).await, &[3]);
    want_ids("fkshown author_id", posts(&fkshown, json!({"author_id": {"_eq": 2}})).await, &[3]);
    let admin = env.token("admin", 4);
    want_ids("admin author.id", posts(&admin, author_id2.clone()).await, &[3]);

    // author_id readable but not filterable: the relationship must not be a
    // way around that (author: {id: {_eq: 2}} is author_id = 2).
    let fkhidden = env.token("fkhidden", 1);
    let names = input_field_names(&env, &fkhidden, "posts_bool_exp").await;
    assert!(!names.iter().any(|n| n == "author" || n == "author_id"), "fkhidden posts_bool_exp = {names:?}");
    env.gql(&fkhidden, "{ posts_connection(where: {author: {id: {_eq: 2}}}) { nodes { id } } }", json!(null))
        .await
        .must_fail("author");
    for (w, want) in [
        (json!({"author_id": {"_eq": 2}}), "author_id"),
        (author_id2.clone(), "author"),
        (json!({"author": {"id": {"_in": [2]}}}), "author"),
        (json!({"_not": {"author": {}}}), "author"),
    ] {
        env.gql(&fkhidden, pq, json!({"w": w})).await.must_fail(want);
    }
    // Relationships joined on a filterable column keep working, and author_id
    // stays readable and navigable.
    want_ids("fkhidden comments", posts(&fkhidden, json!({"comments": {"user_id": {"_eq": 1}}})).await, &[3, 4]);
    let r = env.must_gql(&fkhidden, "{ posts_by_pk(id: 3) { author_id author { name } } }", json!(null)).await;
    want_int(&r, "posts_by_pk.author_id", 2);
    want_string(&r, "posts_by_pk.author.name", "Grace Hopper");

    // Array relationships: users.id not filterable hides users.posts.
    let idhidden = env.token("idhidden", 1);
    let names = input_field_names(&env, &idhidden, "users_bool_exp").await;
    assert_eq!(names, ["_and", "_not", "_or", "name"], "idhidden users_bool_exp");
    let ada_posts = json!({"posts": {"author_id": {"_eq": 1}}});
    env.gql(&idhidden, uq, json!({"w": ada_posts})).await.must_fail("posts");
    env.gql(&idhidden, uq, json!({"w": {"id": {"_eq": 1}}})).await.must_fail("id");
    want_ids("admin users.posts", users(&admin, ada_posts).await, &[1]);

    // filter_operators: [] switches column (and so relationship) filtering off.
    let noops = env.token("noops", 1);
    let names = input_field_names(&env, &noops, "posts_bool_exp").await;
    assert_eq!(names, ["_and", "_not", "_or"], "noops posts_bool_exp");
    env.gql(&noops, pq, json!({"w": {"title": {"_regex": "^Notes"}}})).await.must_fail("title");
    env.gql(&noops, pq, json!({"w": {"id": {"_eq": 1}}})).await.must_fail("id");
    env.gql(&noops, pq, json!({"w": author_id2})).await.must_fail("author");
    want_ids("noops unfiltered", ids(&env, &noops, pq, "posts_connection.nodes", json!(null)).await, &[1, 2, 3, 4]);
    // ...but other tables keep the full surface.
    want_ids("noops users", users(&noops, json!({"name": {"_regex": "^Ada"}})).await, &[1]);

    // Naming a relationship in filter_relationships while hiding its join
    // column is a config error: the reload is rejected and the previous
    // schema keeps serving.
    let bad = JOIN_COLUMN_ROLES.replacen(
        "          filterable_columns: [id, title]\n",
        "          filterable_columns: [id, title]\n          filter_relationships: [author]\n",
        1,
    );
    assert_ne!(bad, JOIN_COLUMN_ROLES);
    let err = env.reload(&bad).await.expect_err("reload with filter_relationships over a hidden join column");
    assert!(err.contains("author_id"), "reload error should name the join column: {err}");
    let got = ids(&env, &fkshown, pq, "posts_connection.nodes", json!({"w": author_id2})).await;
    want_ids("fkshown after rejected reload", got, &[3]);
}

/// Checks the SQL shape the gateway uses for the exact-case _starts_with on a
/// *_ci column: TiDB must still plan an index range scan on the column's (ci)
/// index, while the _bin predicate enforces the case.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_ci_starts_with_index() {
    let setup = Setup::default().sql([
        "ALTER TABLE documents ADD COLUMN tag VARCHAR(20) COLLATE utf8mb4_general_ci NULL",
        "CREATE INDEX idx_documents_tag ON documents (tag)",
        "UPDATE documents SET tag = 'Alpha' WHERE id = 1",
        "UPDATE documents SET tag = 'alpine' WHERE id = 2",
    ]);
    let Some(env) = Env::new(setup).await else { return };
    // Same shape as the where compiler renders for {tag: {_starts_with: "Al"}}.
    let explain = "EXPLAIN SELECT id FROM documents \
                   WHERE (`tag` LIKE ? ESCAPE '!' AND `tag` COLLATE utf8mb4_bin LIKE ? ESCAPE '!')";
    let rows = env.db.query(explain, &["Al%".into(), "Al%".into()]).await.expect("EXPLAIN");
    let plan: Vec<String> = rows
        .rows
        .iter()
        .map(|row| row.iter().map(|v| v.as_str().map_or_else(|| format!("{v:?}"), str::to_owned)).collect::<Vec<_>>())
        .map(|line| line.join(" | "))
        .collect();
    let plan = plan.join("\n");
    assert!(
        plan.contains("IndexRangeScan") && plan.contains("idx_documents_tag"),
        "_starts_with on a ci column should be an index range scan on idx_documents_tag:\n{plan}"
    );

    let admin = env.token("admin", 4);
    let dq = "query($w: documents_bool_exp) { documents_connection(where: $w) { nodes { id } } }";
    for (label, w, want) in [
        ("ci _starts_with Al", json!({"tag": {"_starts_with": "Al"}}), &[1][..]),
        ("ci _starts_with al", json!({"tag": {"_starts_with": "al"}}), &[2]),
        ("ci _starts_with AL", json!({"tag": {"_starts_with": "AL"}}), &[]),
        ("ci _istarts_with AL", json!({"tag": {"_istarts_with": "AL"}}), &[1, 2]),
        ("ci _not _starts_with Al", json!({"_not": {"tag": {"_starts_with": "Al"}}}), &[2]),
    ] {
        want_ids(label, ids(&env, &admin, dq, "documents_connection.nodes", json!({"w": w})).await, want);
    }
}
