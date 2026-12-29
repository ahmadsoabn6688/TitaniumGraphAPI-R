//! Null values, as GraphQL defines them: a `null` literal or a variable sent
//! as null is null, a variable not sent at all is absent. The Go version made
//! both "absent" (and had no null literal), so a filter like
//! `{id: {_eq: $id}}` with `$id = null` lost its comparison and matched every
//! row, also for updates and deletes, and a column could not be set to NULL.
//! In a filter, "absent" would widen it the same way, so there a variable that
//! was not sent is an error too. Fixture recap (blog.sql): posts 1-4, all with
//! a body; user 4 is admin.

use serde_json::json;

use crate::harness::{Env, Setup};
use crate::helpers::*;

const POSTS: &str = "SELECT COUNT(*) FROM posts";
const NULL_EQ: &str = "id._eq: null is not a valid comparison value, use _is_null";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_null_filters_are_refused_on_writes() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let admin = env.token("admin", 4);
    let views = "SELECT COALESCE(SUM(views), 0) FROM posts";
    let (posts, views_before) = (env.query_int(POSTS, &[]).await, env.query_int(views, &[]).await);

    // Each of these widened to every row in the Go version.
    let null_id = json!({"id": null});
    for q in [
        "mutation($id: BigInt) { update_posts(where: {id: {_eq: $id}}, _set: {views: 0}) { affected_rows } }",
        "mutation($id: BigInt) { delete_posts(where: {id: {_eq: $id}}) { affected_rows } }",
        "mutation($id: BigInt) { delete_posts(where: {author: {id: {_eq: $id}}}) { affected_rows } }",
    ] {
        env.gql(&admin, q, null_id.clone()).await.must_fail(NULL_EQ);
    }
    let q = "mutation($w: posts_bool_exp!) { delete_posts(where: $w) { affected_rows } }";
    env.gql(&admin, q, json!({"w": {"id": null}})).await.must_fail("id: null is not a valid filter");
    env.gql(&admin, q, json!({"w": {"_not": null}})).await.must_fail("_not: null is not a valid filter");
    // List items are non-null in the input type, so validation stops these.
    env.gql(&admin, q, json!({"w": {"id": {"_in": [1, null]}}})).await.must_fail("Expected \"BigInt!\", found null");
    env.gql(&admin, q, json!({"w": {"id": {"_nin": [null]}}})).await.must_fail("Expected \"BigInt!\", found null");
    assert_eq!(env.query_int(POSTS, &[]).await, posts, "a refused delete removed rows");
    assert_eq!(env.query_int(views, &[]).await, views_before, "a refused update changed rows");

    // An explicit filter still works, and so does `_is_null`.
    let q = "mutation($id: BigInt) { update_posts(where: {id: {_eq: $id}}, _set: {views: 7}) { affected_rows } }";
    want_int(&env.must_gql(&admin, q, json!({"id": 1})).await, "update_posts.affected_rows", 1);
    let q = "{ posts_aggregate(where: {rating: {_is_null: true}}) { count } }";
    want_int(&env.must_gql(&admin, q, json!({})).await, "posts_aggregate.count", 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_null_and_unsent_variables_in_reads() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let admin = env.token("admin", 4);
    let q = "query($id: BigInt) { posts_aggregate(where: {id: {_eq: $id}}) { count } }";
    env.gql(&admin, q, json!({"id": null})).await.must_fail(NULL_EQ);
    let q = "{ posts_aggregate(where: {id: {_eq: null}}) { count } }";
    env.gql(&admin, q, json!({})).await.must_fail(NULL_EQ);
    // The same inside a variable holding the whole filter, and in nested
    // relationship filters and aggregates.
    let q = "query($w: posts_bool_exp) { posts_connection(where: $w) { nodes { id } } }";
    env.gql(&admin, q, json!({"w": {"id": {"_eq": null}}})).await.must_fail(NULL_EQ);
    let q =
        "query($t: String) { users_connection { nodes { posts_aggregate(where: {title: {_ilike: $t}}) { count } } } }";
    env.gql(&admin, q, json!({"t": null})).await.must_fail("title._ilike: null is not a valid comparison value");
    // A null `where` argument is "no filter", as leaving it out.
    let q = "query($w: posts_bool_exp) { posts_aggregate(where: $w) { count } }";
    want_int(&env.must_gql(&admin, q, json!({"w": null})).await, "posts_aggregate.count", 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_null_values_are_written() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let admin = env.token("admin", 4);
    let null_bodies = "SELECT COUNT(*) FROM posts WHERE body IS NULL";
    assert_eq!(env.query_int(null_bodies, &[]).await, 0);

    // _set: a null variable sets NULL (the Go version dropped the column and
    // then refused the empty _set).
    let q = "mutation($b: String) { update_posts_by_pk(id: 1, _set: {body: $b}) { id body } }";
    let r = env.must_gql(&admin, q, json!({"b": null})).await;
    assert!(r.get("update_posts_by_pk.body").is_null(), "{}", r.raw);
    assert_eq!(env.query_int(null_bodies, &[]).await, 1);
    // Not sent: the column is not part of _set.
    env.gql(&admin, q, json!({})).await.must_fail("_set must contain at least one column");

    // insert: a null variable inserts NULL.
    let q = r#"mutation($b: String) { insert_posts_one(object: {author_id: 1, title: "n", body: $b}) { id body } }"#;
    env.must_gql(&admin, q, json!({"b": null})).await;
    assert_eq!(env.query_int(null_bodies, &[]).await, 2);
    // A required insert field cannot take null at all (validation), and
    // NULL into a NOT NULL column through _set is a coded database error.
    let q = r#"mutation($t: String!) { insert_posts_one(object: {author_id: 1, title: $t}) { id } }"#;
    env.gql(&admin, q, json!({"t": null})).await.must_fail("must not be null");
    let q = "mutation($t: String) { update_posts_by_pk(id: 1, _set: {title: $t}) { id } }";
    want_code(&env.gql(&admin, q, json!({"t": null})).await, "not_null_violation");
}

/// A filter condition whose variable was not sent is an error, wherever the
/// filter is: leaving the condition out (as GraphQL does with an absent input
/// field) would widen it, for a delete to every row the role can reach.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_unsent_filter_variables_are_refused() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let admin = env.token("admin", 4);
    let views = "SELECT COALESCE(SUM(views), 0) FROM posts";
    let (posts, views_before) = (env.query_int(POSTS, &[]).await, env.query_int(views, &[]).await);
    let unsent =
        |at: &str, var: &str| format!("{at}: variable ${var} was not provided; send it or remove the condition");

    for (q, at) in [
        ("query($id: BigInt) { posts_aggregate(where: {id: {_eq: $id}}) { count } }", "where.id._eq"),
        ("query($id: BigInt) { posts_connection(where: {id: {_eq: $id}}) { nodes { id } } }", "where.id._eq"),
        ("query($id: BigInt) { posts_connection(where: {id: {_eq: $id}}) { total_count } }", "where.id._eq"),
        ("query($id: [BigInt!]) { posts_connection(where: {id: {_in: $id}}) { nodes { id } } }", "where.id._in"),
        ("query($id: BigInt_comparison_exp) { posts_aggregate(where: {id: $id}) { count } }", "where.id"),
        ("query($id: BigInt) { posts_aggregate(where: {author: {id: {_eq: $id}}}) { count } }", "where.author.id._eq"),
        (
            "query($id: BigInt) { posts_aggregate(where: {_or: [{id: {_eq: 1}}, {id: {_eq: $id}}]}) { count } }",
            "where._or[1].id._eq",
        ),
        ("query($id: posts_bool_exp) { posts_aggregate(where: {_not: $id}) { count } }", "where._not"),
        ("query($id: BigInt) { users_connection { nodes { posts(where: {id: {_eq: $id}}) { id } } } }", "where.id._eq"),
        (
            "query($id: BigInt) { users_connection { nodes { posts_aggregate(where: {id: {_eq: $id}}) { count } } } }",
            "where.id._eq",
        ),
        (
            "mutation($id: BigInt) { update_posts(where: {title: {_starts_with: \"\"}, id: {_eq: $id}}, _set: {views: 0}) { affected_rows } }",
            "where.id._eq",
        ),
        ("mutation($id: BigInt) { delete_posts(where: {id: {_eq: $id}}) { affected_rows } }", "where.id._eq"),
        (
            "mutation($id: BigInt) { delete_posts(where: {comments: {id: {_eq: $id}}}) { affected_rows } }",
            "where.comments.id._eq",
        ),
    ] {
        let r = env.gql(&admin, q, json!({})).await.must_fail(&unsent(at, "id"));
        want_code(&r, "invalid_filter");
    }
    assert_eq!(env.query_int(POSTS, &[]).await, posts, "a refused delete removed rows");
    assert_eq!(env.query_int(views, &[]).await, views_before, "a refused update changed rows");

    // Sent, or defaulted in the operation, the condition applies.
    let q = "query($id: BigInt) { posts_aggregate(where: {id: {_eq: $id}}) { count } }";
    want_int(&env.must_gql(&admin, q, json!({"id": 2})).await, "posts_aggregate.count", 1);
    let q = "query($id: BigInt = 2) { posts_aggregate(where: {id: {_eq: $id}}) { count } }";
    want_int(&env.must_gql(&admin, q, json!({})).await, "posts_aggregate.count", 1);
    // A whole `where` that was not sent is no filter, like one sent as null.
    let q = "query($w: posts_bool_exp) { posts_aggregate(where: $w) { count } }";
    want_int(&env.must_gql(&admin, q, json!({})).await, "posts_aggregate.count", posts);
}

/// `null` written in the query is null, as GraphQL defines it (the Go version
/// could not parse it).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_null_literals() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let admin = env.token("admin", 4);
    let null_bodies = "SELECT COUNT(*) FROM posts WHERE body IS NULL";
    let q = "mutation { update_posts_by_pk(id: 1, _set: {body: null}) { id body } }";
    want_null(&env.must_gql(&admin, q, json!({})).await, "update_posts_by_pk.body");
    assert_eq!(env.query_int(null_bodies, &[]).await, 1);
    let q = r#"mutation { insert_posts_one(object: {author_id: 1, title: "n", body: null}) { id } }"#;
    env.must_gql(&admin, q, json!({})).await;
    assert_eq!(env.query_int(null_bodies, &[]).await, 2);

    for (q, want) in [
        ("{ posts_aggregate(where: {id: {_eq: null}}) { count } }", NULL_EQ),
        ("{ posts_aggregate(where: {id: null}) { count } }", "id: null is not a valid filter"),
        ("{ posts_aggregate(where: {id: {_in: [1, null]}}) { count } }", "Expected \"BigInt!\", found null"),
        ("mutation { delete_posts(where: null) { affected_rows } }", "Expected \"posts_bool_exp!\", found null"),
        (
            r#"mutation { insert_posts_one(object: {author_id: 1, title: null}) { id } }"#,
            "Expected \"String!\", found null",
        ),
    ] {
        env.gql(&admin, q, json!({})).await.must_fail(want);
    }
    // A null argument is as good as none.
    let q = "{ posts_aggregate(where: null) { count } posts_connection(first: null, after: null) { total_count } }";
    let r = env.must_gql(&admin, q, json!({})).await;
    want_int(&r, "posts_aggregate.count", 5);
}
