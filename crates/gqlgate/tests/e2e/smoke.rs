//! Smoke tests for existing behaviour, proving the harness end to end. Fixture
//! recap (testdata/blog.sql): users 1-3 are authors, 4 is admin; posts 1,2 by
//! user 1 (2 is unpublished), post 3 by user 2, post 4 by user 3.

use serde_json::{Value as Json, json};

use crate::harness::{Env, Setup};
use crate::helpers::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_smoke_anonymous_row_filter() {
    let Some(env) = Env::new(Setup::default()).await else { return };

    let q = "{ posts_connection(first: 10) { nodes { id title author_id } total_count } }";
    let anon = env.must_gql("", q, json!(null)).await;
    want_ids("anonymous sees only published posts", anon.ids("posts_connection.nodes"), &[1, 3, 4]);
    want_int(&anon, "posts_connection.total_count", 3);

    let admin = env.must_gql(&env.token("admin", 4), q, json!(null)).await;
    want_ids("admin", admin.ids("posts_connection.nodes"), &[1, 2, 3, 4]);

    // The unpublished post is invisible by primary key too.
    let r = env.must_gql("", "{ posts_by_pk(id: 2) { id } }", json!(null)).await;
    want_null(&r, "posts_by_pk");

    // Negative RBAC: hidden columns can be neither selected nor filtered on.
    env.gql("", "{ posts_connection { nodes { id published } } }", json!(null)).await.must_fail("published");
    env.gql("", "{ posts_connection(where: {published: {_eq: false}}) { nodes { id } } }", json!(null))
        .await
        .must_fail("published");
    env.gql("", "{ users_connection { nodes { id email } } }", json!(null)).await.must_fail("email");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_smoke_author_insert_preset() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let grace = env.token("author", 2);

    let r = env
        .must_gql(
            &grace,
            r#"mutation($t: String!) {
                insert_posts_one(object: {title: $t, body: "hello", published: true}) { id author_id title published }
            }"#,
            json!({"t": "Grace's new post"}),
        )
        .await;
    let id = r.int("insert_posts_one.id");
    // The preset from :jwt.sub.
    want_int(&r, "insert_posts_one.author_id", 2);
    assert_eq!(env.query_int("SELECT author_id FROM posts WHERE id = ?", &[id.into()]).await, 2, "stored author_id");

    // Negative RBAC: the preset column is not part of the input type, so an
    // author cannot impersonate another author.
    let before = env.query_int("SELECT COUNT(*) FROM posts", &[]).await;
    env.gql(&grace, r#"mutation { insert_posts_one(object: {title: "spoof", author_id: 1}) { id } }"#, json!(null))
        .await
        .must_fail("author_id");
    // Anonymous has no write permissions at all.
    env.gql("", r#"mutation { insert_posts_one(object: {title: "anon"}) { id } }"#, json!(null))
        .await
        .must_fail("not configured for mutations");
    let after = env.query_int("SELECT COUNT(*) FROM posts", &[]).await;
    assert_eq!(after, before, "rejected inserts changed the row count");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_smoke_author_cannot_touch_others_posts() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let grace = env.token("author", 2); // owns post 3 only

    // Post 1 belongs to user 1: the update filter hides it.
    let q = r#"mutation { update_posts_by_pk(id: 1, _set: {title: "hacked"}) { id } }"#;
    want_null(&env.must_gql(&grace, q, json!(null)).await, "update_posts_by_pk");
    let q = r#"mutation { update_posts(where: {id: {_in: [1, 2]}}, _set: {title: "hacked"}) { affected_rows } }"#;
    want_int(&env.must_gql(&grace, q, json!(null)).await, "update_posts.affected_rows", 0);
    // Post 2 has no comments, so only RBAC (not an FK) can stop this delete.
    let r = env.must_gql(&grace, "mutation { delete_posts_by_pk(id: 2) { id } }", json!(null)).await;
    want_null(&r, "delete_posts_by_pk");
    assert_eq!(
        env.query_string("SELECT title FROM posts WHERE id = 1", &[]).await,
        "Notes on the Analytical Engine",
        "post 1 title changed"
    );
    assert_eq!(
        env.query_int("SELECT COUNT(*) FROM posts WHERE id = 2", &[]).await,
        1,
        "post 2 was deleted by a non-owner"
    );

    // The owner's own post is writable.
    let q = r#"mutation { update_posts_by_pk(id: 3, _set: {title: "Compilers, revisited"}) { id title } }"#;
    want_string(&env.must_gql(&grace, q, json!(null)).await, "update_posts_by_pk.title", "Compilers, revisited");
    // Admin is unrestricted.
    let q = "mutation { update_posts(where: {id: {_eq: 1}}, _set: {views: 421}) { affected_rows } }";
    want_int(&env.must_gql(&env.token("admin", 4), q, json!(null)).await, "update_posts.affected_rows", 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_smoke_cursor_pagination() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let q = "query($after: String, $where: posts_bool_exp) {
        posts_connection(first: 2, after: $after, where: $where) {
            nodes { id } page_info { has_next_page end_cursor }
        }
    }";
    let walk = async |token: &str, filter: Json| -> Vec<i64> {
        let mut ids = Vec::new();
        let mut vars = json!({"after": null, "where": filter});
        for _ in 0..10 {
            let r = env.must_gql(token, q, vars.clone()).await;
            ids.extend(r.ids("posts_connection.nodes"));
            if r.get("posts_connection.page_info.has_next_page") != true {
                return ids;
            }
            vars["after"] = r.string("posts_connection.page_info.end_cursor").into();
        }
        panic!("pagination did not terminate");
    };

    let admin = env.token("admin", 4);
    want_ids("admin pages", walk(&admin, json!(null)).await, &[1, 2, 3, 4]);
    // The row filter holds on every page.
    want_ids("anonymous pages", walk("", json!(null)).await, &[1, 3, 4]);
    want_ids("filtered pages", walk(&admin, json!({"author_id": {"_eq": 1}})).await, &[1, 2]);

    // A cursor is bound to its query's filter and cannot be replayed elsewhere.
    let r = env.must_gql(&admin, q, json!({"where": {"id": {"_gt": 0}}})).await;
    let cursor = r.string("posts_connection.page_info.end_cursor");
    env.gql(&admin, q, json!({"after": cursor})).await.must_fail("cursor does not match");
    env.gql(&admin, q, json!({"after": "not-a-cursor"})).await.must_fail("invalid cursor");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_smoke_aggregate_count() {
    let Some(env) = Env::new(Setup::default()).await else { return };

    let q = "{ posts_aggregate { count sum { views } max { views } } }";
    let r = env.must_gql(&env.token("admin", 4), q, json!(null)).await;
    want_int(&r, "posts_aggregate.count", 4);
    want_int(&r, "posts_aggregate.sum.views", 420 + 3 + 250 + 999);

    let q = "{ posts_aggregate(where: {author_id: {_eq: 1}}) { count } }";
    want_int(&env.must_gql(&env.token("author", 1), q, json!(null)).await, "posts_aggregate.count", 2);

    // The anonymous row filter applies to aggregates, and hidden columns
    // cannot be aggregated.
    let r = env.must_gql("", "{ posts_aggregate { count } }", json!(null)).await;
    want_int(&r, "posts_aggregate.count", 3);
    env.gql("", "{ posts_aggregate { sum { views } } }", json!(null)).await.must_fail("views");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_smoke_auth_rejections() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let q = "{ posts_aggregate { count } }";

    let r = env.gql("not.a.jwt", q, json!(null)).await;
    assert_eq!(r.status, 401, "garbage token: {}", r.raw);
    let r = env.gql(&env.token("superuser", 1), q, json!(null)).await;
    assert_eq!(r.status, 403, "unknown role: {}", r.raw);
    let expired = env.sign_claims(json!({"role": "admin", "sub": 4, "exp": 1}));
    let r = env.gql(&expired, q, json!(null)).await;
    assert_eq!(r.status, 401, "expired token: {}", r.raw);
}
