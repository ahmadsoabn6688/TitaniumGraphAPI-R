//! Mutation features: write checks, `returning` on bulk mutations,
//! structured database errors, response limits and unique-key root fields.
//! Fixture recap (blog.sql): users 1-3 are authors (3 inactive), 4 is admin;
//! posts 1,2 by ada (1; 2 unpublished), 3 by grace (2), 4 by alan (3).
//! Comments: 1,2 on post 1 (by grace, alan), 3 on post 3 (ada), 4 on post 4
//! (ada), 5 on post 4 (grace).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gqlgate::prelude::hook_fn;
use gqlgate_graphql::Value;
use serde_json::json;

use crate::harness::{DEFAULT_ROLES_YAML, Env, Setup};
use crate::helpers::*;
use crate::modeling::checks::*;

const CHECK_ROLES_YAML: &str = r#"roles:
  admin:
    tables:
      "*":
        select: true
        insert: true
        update: true
        delete: true
  author:
    tables:
      users:
        select:
          allow: true
          columns: [id, name]
      posts:
        select: true
        insert:
          allow: true
          columns: [title, body, published]
          presets:
            author_id: ":jwt.sub"
          check: "published = 0 OR CHAR_LENGTH(title) >= 5"
        update:
          allow: true
          columns: [title, body, published, author_id]
          filter: "author_id = :jwt.sub"
          check: "author_id = :jwt.sub"
      comments:
        select: true
        insert:
          allow: true
          columns: [post_id, body]
          presets:
            user_id: ":jwt.sub"
          check: "post_id IN (SELECT id FROM posts WHERE published = 1 OR author_id = :jwt.sub)"
  legacy:
    tables:
      comments:
        select: true
        insert:
          allow: true
          filter: "user_id = :jwt.sub"
  anonymous:
    tables:
      posts:
        select:
          allow: true
          filter: "published = 1"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_write_check_insert() {
    let Some(env) = Env::new(Setup::default().roles_yaml(CHECK_ROLES_YAML)).await else { return };
    let (ada, grace, admin) = (env.token("author", 1), env.token("author", 2), env.token("admin", 4));
    const COMMENTS: &str = "SELECT COUNT(*) FROM comments";
    let before = env.query_int(COMMENTS, &[]).await;

    // Negative: grace may not comment on ada's unpublished post 2.
    let q = r#"mutation { insert_comments_one(object: {post_id: 2, body: "sneaky"}) { id } }"#;
    let r = env.gql(&grace, q, json!({})).await;
    want_code(&r, "permission_error");
    r.must_fail("insert check");
    // One bad row rolls back the whole batch.
    let q = r#"mutation { insert_comments(objects: [{post_id: 1, body: "ok"}, {post_id: 2, body: "bad"}]) { affected_rows } }"#;
    want_code(&env.gql(&grace, q, json!({})).await, "permission_error");
    assert_eq!(env.query_int(COMMENTS, &[]).await, before, "rejected inserts wrote rows");

    // Positive: published posts, and the author's own draft.
    let q = r#"mutation { insert_comments(objects: [{post_id: 1, body: "a"}, {post_id: 3, body: "b"}]) { affected_rows } }"#;
    want_int(&env.must_gql(&grace, q, json!({})).await, "insert_comments.affected_rows", 2);
    let q = r#"mutation { insert_comments_one(object: {post_id: 2, body: "note to self"}) { id } }"#;
    env.must_gql(&ada, q, json!({})).await;
    // A role without a check (admin) is not restricted.
    let q = r#"mutation { insert_comments_one(object: {post_id: 2, user_id: 2, body: "admin"}) { id } }"#;
    env.must_gql(&admin, q, json!({})).await;
    assert_eq!(env.query_int(COMMENTS, &[]).await, before + 4);

    // The check sees the row as written, presets included: a published post
    // needs a title of at least 5 characters; a draft does not.
    let q = r#"mutation { insert_posts_one(object: {title: "abc", published: true}) { id } }"#;
    want_code(&env.gql(&grace, q, json!({})).await, "permission_error");
    let q = r#"mutation { insert_posts_one(object: {title: "abc", published: false}) { id } }"#;
    env.must_gql(&grace, q, json!({})).await;
    let q = r#"mutation { insert_posts_one(object: {title: "abcde", published: true}) { id } }"#;
    env.must_gql(&grace, q, json!({})).await;

    // A legacy insert.filter is enforced as the insert check (it used to be
    // silently ignored).
    let legacy = env.token("legacy", 3);
    let q = r#"mutation { insert_comments_one(object: {post_id: 1, user_id: 1, body: "as ada"}) { id } }"#;
    want_code(&env.gql(&legacy, q, json!({})).await, "permission_error");
    let q = r#"mutation { insert_comments_one(object: {post_id: 1, user_id: 3, body: "as alan"}) { id } }"#;
    env.must_gql(&legacy, q, json!({})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_write_check_update() {
    let Some(env) = Env::new(Setup::default().roles_yaml(CHECK_ROLES_YAML)).await else { return };
    let (grace, admin) = (env.token("author", 2), env.token("admin", 4));
    const AUTHOR: &str = "SELECT author_id FROM posts WHERE id = 3";

    // The filter lets grace touch post 3; the check stops her from handing it
    // to ada (moving it out of her own rows).
    for q in [
        r#"mutation { update_posts(where: {id: {_eq: 3}}, _set: {author_id: 1, title: "gift"}) { affected_rows } }"#,
        "mutation { update_posts_by_pk(id: 3, _set: {author_id: 1}) { id } }",
    ] {
        want_code(&env.gql(&grace, q, json!({})).await, "permission_error");
    }
    assert_eq!(env.query_int(AUTHOR, &[]).await, 2, "post 3 author after rejected updates");
    let title = env.query_string("SELECT title FROM posts WHERE id = 3", &[]).await;
    assert_eq!(title, "Compilers for humans", "a rolled-back update changed the title");
    // Updates that keep the row inside the check pass (also by filter).
    let q = r#"mutation { update_posts(where: {}, _set: {title: "Compilers, again"}) { affected_rows } }"#;
    want_int(&env.must_gql(&grace, q, json!({})).await, "update_posts.affected_rows", 1);
    let q = r#"mutation { update_posts_by_pk(id: 3, _set: {author_id: 2, body: "same owner"}) { id } }"#;
    env.must_gql(&grace, q, json!({})).await;
    // Admin has no check.
    let q = "mutation { update_posts_by_pk(id: 3, _set: {author_id: 1}) { id } }";
    env.must_gql(&admin, q, json!({})).await;
    assert_eq!(env.query_int(AUTHOR, &[]).await, 1, "admin update not applied");
}

/// A failed check rolls back before the after-hooks run: they never see rows
/// that are about to disappear.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_write_check_before_after_hooks() {
    let calls = Arc::new(AtomicUsize::new(0));
    let hook_calls = calls.clone();
    let roles = r#"roles:
  author:
    tables:
      notes:
        select: true
        insert:
          allow: true
          check: "owner = :jwt.sub"
  anonymous:
    tables:
      notes:
        select: true
"#;
    let setup = Setup::default()
        .sql(["CREATE TABLE notes (id BIGINT AUTO_INCREMENT PRIMARY KEY, owner BIGINT NOT NULL, body VARCHAR(50) NOT NULL)"])
        .extra_yaml("hooks:\n  tables:\n    notes:\n      after_insert: [e2e_check_after]\n")
        .roles_yaml(roles)
        .registry(move |r| {
            let hook = hook_fn(move |_| {
                hook_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            });
            r.mutation_hook("e2e_check_after", hook);
        });
    let Some(env) = Env::new(setup).await else { return };
    let ada = env.token("author", 1);
    let q = r#"mutation { insert_notes(objects: [{owner: 2, body: "x"}]) { affected_rows } }"#;
    want_code(&env.gql(&ada, q, json!({})).await, "permission_error");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "after_insert ran for a rolled-back insert");
    let q = r#"mutation { insert_notes(objects: [{owner: 1, body: "x"}]) { affected_rows } }"#;
    env.must_gql(&ada, q, json!({})).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1, "after_insert calls");
}

const RETURNING_ROLES_YAML: &str = r#"roles:
  admin:
    tables:
      "*":
        select: true
        insert: true
        update: true
        delete: true
  author:
    tables:
      users:
        select:
          allow: true
          columns: [id, name]
      posts:
        select:
          allow: true
          columns: [id, author_id, title, body, published]
        insert:
          allow: true
          columns: [title, body, published]
          presets:
            author_id: ":jwt.sub"
        update:
          allow: true
          columns: [title, body, published]
          filter: "author_id = :jwt.sub"
  moderator:
    tables:
      users:
        select:
          allow: true
          columns: [id, name]
      posts:
        select:
          allow: true
          filter: "published = 1"
        insert: true
      comments:
        select:
          allow: true
          filter: "user_id = :jwt.sub"
        delete: true
  writer:
    tables:
      comments:
        insert: true
  anonymous:
    tables:
      posts:
        select:
          allow: true
          filter: "published = 1"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_returning_insert() {
    let Some(env) = Env::new(Setup::default().roles_yaml(RETURNING_ROLES_YAML)).await else { return };
    let (admin, grace) = (env.token("admin", 4), env.token("author", 2));

    let q = r#"mutation {
        insert_posts(objects: [{author_id: 3, title: "zeta"}, {author_id: 1, title: "alpha"}, {author_id: 2, title: "mid"}]) {
            affected_rows
            returning { id title author { name } }
        }
    }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    want_int(&r, "insert_posts.affected_rows", 3);
    want_len(&r, "insert_posts.returning", 3);
    // Input order, real ids, relationships resolved.
    let want = [("zeta", "Alan Turing"), ("alpha", "Ada Lovelace"), ("mid", "Grace Hopper")];
    for (i, (title, author)) in want.into_iter().enumerate() {
        let p = format!("insert_posts.returning.{i}.");
        assert_eq!(r.string(&format!("{p}title")), title, "row {i}");
        assert_eq!(r.string(&format!("{p}author.name")), author, "row {i}");
        let id = r.int(&format!("{p}id"));
        let stored = env.query_string("SELECT title FROM posts WHERE id = ?", &[Value::Int(id)]).await;
        assert_eq!(stored, title, "row {i}: id {id} in the database");
    }

    // Second role: the author's preset is visible in returning.
    let q = r#"mutation { insert_posts(objects: [{title: "mine"}]) { affected_rows returning { author_id title } } }"#;
    want_int(&env.must_gql(&grace, q, json!({})).await, "insert_posts.returning.0.author_id", 2);

    // Rows the role's select filter hides are written but not returned.
    let moderator = env.token("moderator", 2);
    let q = r#"mutation { insert_posts(objects: [{author_id: 2, title: "draft", published: false}, {author_id: 2, title: "live", published: true}]) {
        affected_rows returning { title } } }"#;
    let r = env.must_gql(&moderator, q, json!({})).await;
    want_int(&r, "insert_posts.affected_rows", 2);
    assert_eq!(r.get("insert_posts.returning"), &json!([{"title": "live"}]), "only the published row may be shown");

    // Negative RBAC: no select permission, no returning field; hidden columns
    // cannot be returned.
    let writer = env.token("writer", 2);
    let q = r#"mutation { insert_comments(objects: [{post_id: 1, user_id: 2, body: "x"}]) { returning { id } } }"#;
    env.gql(&writer, q, json!({})).await.must_fail("returning");
    let q = r#"mutation { insert_comments(objects: [{post_id: 1, user_id: 2, body: "x"}]) { affected_rows } }"#;
    env.must_gql(&writer, q, json!({})).await;
    let q = r#"mutation { insert_posts(objects: [{title: "v"}]) { returning { views } } }"#;
    env.gql(&grace, q, json!({})).await.must_fail("views");

    // The old shape (and fragments on mutation_response) keeps working.
    let q = r#"mutation { insert_posts(objects: [{author_id: 1, title: "f"}]) { ...R } } fragment R on mutation_response { affected_rows }"#;
    want_int(&env.must_gql(&admin, q, json!({})).await, "insert_posts.affected_rows", 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_returning_update_delete() {
    let Some(env) = Env::new(Setup::default().roles_yaml(RETURNING_ROLES_YAML)).await else { return };
    let grace = env.token("author", 2);

    // Update by filter: the update filter decides the rows (grace's post 3).
    let q = r#"mutation { update_posts(where: {}, _set: {body: "edited"}) { affected_rows returning { id body author { name } } } }"#;
    let r = env.must_gql(&grace, q, json!({})).await;
    want_int(&r, "update_posts.affected_rows", 1);
    want_int(&r, "update_posts.returning.0.id", 3);
    assert_eq!(r.string("update_posts.returning.0.body"), "edited");
    assert_eq!(r.string("update_posts.returning.0.author.name"), "Grace Hopper");

    // Delete by filter: the moderator may delete every comment but can only
    // read its own (user 2). Both comments on post 1 are deleted; only
    // grace's comes back. The select filter must not change what is deleted.
    let moderator = env.token("moderator", 2);
    let q = "mutation { delete_comments(where: {post_id: {_eq: 1}}) { affected_rows returning { id body user_id } } }";
    let r = env.must_gql(&moderator, q, json!({})).await;
    want_int(&r, "delete_comments.affected_rows", 2);
    want_ids("only the readable comment is returned", r.ids("delete_comments.returning"), &[1]);
    let left = env.query_int("SELECT COUNT(*) FROM comments WHERE post_id = 1", &[]).await;
    assert_eq!(left, 0, "the delete must not depend on the select filter");
    // Same through delete_by_pk: comment 4 (ada's) is deleted, shown as null.
    let r = env.must_gql(&moderator, "mutation { delete_comments_by_pk(id: 4) { id } }", json!({})).await;
    want_null(&r, "delete_comments_by_pk");
    let left = env.query_int("SELECT COUNT(*) FROM comments WHERE id = 4", &[]).await;
    assert_eq!(left, 0, "comment 4 must be deleted even though the moderator cannot read it");
    let r = env.must_gql(&moderator, "mutation { delete_comments_by_pk(id: 5) { id body } }", json!({})).await;
    want_int(&r, "delete_comments_by_pk.id", 5);

    // Without returning the single-statement path still reports counts.
    let admin = env.token("admin", 4);
    let r = env.must_gql(&admin, "mutation { delete_comments(where: {}) { affected_rows } }", json!({})).await;
    want_int(&r, "delete_comments.affected_rows", 1);
}

/// Natural and AUTO_RANDOM primary keys: returning finds the rows by their
/// supplied key, by LAST_INSERT_ID (non-contiguous AUTO_RANDOM values, one
/// statement per row), and after an update that changes the key itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_returning_keys() {
    let setup = Setup::default().sql([
        "CREATE TABLE events (id BIGINT PRIMARY KEY AUTO_RANDOM, name VARCHAR(20) NOT NULL)",
        "CREATE TABLE codes (code VARCHAR(10) PRIMARY KEY, label VARCHAR(20) NOT NULL)",
        "INSERT INTO codes VALUES ('a', 'first'), ('b', 'second')",
    ]);
    let Some(env) = Env::new(setup).await else { return };
    let admin = env.token("admin", 4);

    // AUTO_RANDOM ids exceed 2^53: they must be JSON numbers (BigInt is a
    // number on the wire) and are compared exactly, by their digits.
    let digits = |v: &serde_json::Value| {
        assert!(v.is_u64() || v.is_i64(), "an id must be a JSON integer: {v}");
        v.to_string()
    };
    const BY_NAME: &str = "SELECT CAST(id AS CHAR) FROM events WHERE name = ?";
    let q = r#"mutation { insert_events(objects: [{name: "one"}, {name: "two"}, {name: "three"}]) { affected_rows returning { id name } } }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    let rows = r.list("insert_events.returning");
    assert_eq!(rows.len(), 3, "{}", r.raw);
    for (row, name) in rows.iter().zip(["one", "two", "three"]) {
        assert_eq!(row["name"], name, "{}", r.raw);
        assert_eq!(digits(&row["id"]), env.query_string(BY_NAME, &[name.into()]).await, "id of {name}");
    }
    // AUTO_RANDOM keys are optional on insert, and insert_one returns the row.
    let q = r#"mutation { insert_events_one(object: {name: "four"}) { id name } }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    let stored = env.query_string(BY_NAME, &["four".into()]).await;
    assert_eq!(digits(r.get("insert_events_one.id")), stored, "insert_events_one");

    let q = r#"mutation { update_codes(where: {code: {_eq: "a"}}, _set: {code: "z"}) { affected_rows returning { code label } } }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    assert_eq!(r.string("update_codes.returning.0.code"), "z", "returning after a key change: {}", r.raw);
    let q = r#"mutation { update_codes_by_pk(code: "z", _set: {code: "y"}) { code label } }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    assert_eq!(r.string("update_codes_by_pk.code"), "y", "by_pk after a key change: {}", r.raw);
}

const DUPLICATE_USER: &str = r#"mutation { insert_users_one(object: {username: "ada", password: "x", name: "A", email: "new@example.com"}) { id } }"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_structured_db_errors() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let (admin, grace) = (env.token("admin", 4), env.token("author", 2));

    let long_insert =
        format!(r#"mutation {{ insert_posts_one(object: {{author_id: 1, title: "{}"}}) {{ id }} }}"#, "x".repeat(300));
    let long_update =
        format!(r#"mutation {{ update_posts_by_pk(id: 3, _set: {{title: "{}"}}) {{ id }} }}"#, "y".repeat(300));
    for (name, token, query, code) in [
        ("duplicate", &admin, DUPLICATE_USER, "constraint_violation"),
        (
            "missing parent",
            &admin,
            r#"mutation { insert_posts_one(object: {author_id: 999, title: "orphan"}) { id } }"#,
            "foreign_key_violation",
        ),
        ("still referenced", &admin, "mutation { delete_users_by_pk(id: 1) { id } }", "foreign_key_violation"),
        ("too long", &admin, &long_insert, "data_too_long"),
        (
            "author missing parent",
            &grace,
            r#"mutation { insert_comments_one(object: {post_id: 999, body: "x"}) { id } }"#,
            "foreign_key_violation",
        ),
        ("author too long", &grace, &long_update, "data_too_long"),
    ] {
        let r = env.gql(token, query, json!({})).await;
        want_code(&r, code);
        // Without server.debug no database text reaches the client: no SQL,
        // no key names, no conflicting values.
        for e in &r.errors {
            for leak in ["Duplicate entry", "ada", "INSERT", "UPDATE", "DELETE", "fk_", "Error 1"] {
                assert!(!e.message.contains(leak), "{name}: message leaks {leak:?}: {}", e.message);
            }
        }
    }
    let q = "SELECT COUNT(*) FROM users WHERE id = 1 AND name = 'Ada Lovelace'";
    assert_eq!(env.query_int(q, &[]).await, 1, "a failed write changed user 1");

    // NOT NULL: a preset whose claim is null writes NULL (GraphQL itself
    // cannot send a null for a non-null input field).
    let nullish = r#"
  nullish:
    tables:
      comments:
        select: true
        insert:
          allow: true
          columns: [post_id, body]
          presets:
            user_id: ":jwt.uid"
"#;
    let setup = Setup::default().roles_yaml(format!("{DEFAULT_ROLES_YAML}{nullish}"));
    let Some(null_env) = Env::new(setup).await else { return };
    let token = null_env.token_with("nullish", 7, json!({"uid": null}));
    let q = r#"mutation { insert_comments_one(object: {post_id: 1, body: "x"}) { id } }"#;
    want_code(&null_env.gql(&token, q, json!({})).await, "not_null_violation");

    // server.debug only logs; server.expose_db_errors passes the database's
    // own message through, with the code.
    let Some(dbg) = Env::new(Setup::default().debug()).await else { return };
    let r = dbg.gql(&dbg.token("admin", 4), DUPLICATE_USER, json!({})).await;
    want_code(&r, "constraint_violation");
    assert!(!r.raw.contains("Duplicate entry"), "debug exposes the database message: {}", r.raw);
    let Some(exposed) = Env::new(Setup::default().config(|c| c.server.expose_db_errors = true)).await else { return };
    let r = exposed.gql(&exposed.token("admin", 4), DUPLICATE_USER, json!({})).await;
    want_code(&r, "constraint_violation");
    r.must_fail("Duplicate entry");
}

/// The mutation root fields of a request commit one by one: when a later one
/// fails, and null propagation leaves `data` null, the errors still have to
/// say that an earlier one was applied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_a_failed_request_tells_about_earlier_commits() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let admin = env.token("admin", 4);
    let applied = "SELECT COUNT(*) FROM posts WHERE title = 'applied'";
    let q = r#"mutation($long: String!) {
        a: insert_posts_one(object: {author_id: 1, title: "applied"}) { id }
        b: insert_posts(objects: [{author_id: 1, title: $long}]) { affected_rows }
        c: insert_posts_one(object: {author_id: 1, title: "applied"}) { id } }"#;
    let r = env.gql(&admin, q, json!({"long": "x".repeat(300)})).await;
    assert!(r.data.is_null(), "{}", r.raw);
    want_code(&r, "data_too_long");
    assert_eq!(r.errors[0].path, [json!("b")], "{}", r.raw);
    assert!(r.errors.iter().all(|e| e.extensions["mutation_applied"] == true), "{}", r.raw);
    // Not one transaction: a stays committed. b is non-null, so its failure
    // nulls data and c is not run.
    assert_eq!(env.query_int(applied, &[]).await, 1, "a committed, c did not run");

    // After a nullable field fails, the next one runs.
    let q = r#"mutation($long: String!) {
        a: insert_posts_one(object: {author_id: 1, title: "applied"}) { id }
        b: insert_posts_one(object: {author_id: 1, title: $long}) { id }
        c: insert_posts_one(object: {author_id: 1, title: "applied"}) { id } }"#;
    let r = env.gql(&admin, q, json!({"long": "x".repeat(300)})).await;
    want_null(&r, "b");
    assert!(r.get("c.id").is_i64(), "{}", r.raw);
    assert!(r.errors.iter().all(|e| e.extensions["mutation_applied"] == true), "{}", r.raw);
    assert_eq!(env.query_int(applied, &[]).await, 3, "a and c committed");

    // Nothing committed: no flag.
    let q = "mutation($long: String!) { insert_posts(objects: [{author_id: 1, title: $long}]) { affected_rows } }";
    let r = env.gql(&admin, q, json!({"long": "x".repeat(300)})).await;
    want_code(&r, "data_too_long");
    assert!(r.errors.iter().all(|e| e.extensions.get("mutation_applied").is_none()), "{}", r.raw);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_response_row_limit() {
    let Some(env) = Env::new(Setup::default().config(|c| c.server.max_response_rows = Some(3))).await else { return };
    let admin = env.token("admin", 4);

    env.must_gql(&admin, "{ posts_connection(first: 3) { nodes { id } } }", json!({})).await;
    let r = env.gql(&admin, "{ posts_connection(first: 10) { nodes { id } } }", json!({})).await;
    want_code(&r, "response_too_large");
    want_no_data(&r);
    assert_eq!(r.errors.len(), 1, "want one limit error, got {}", r.raw);
    // Relationship rows count too (batched: the code survives the loader):
    // 2 posts + 2 comments of post 1.
    let q = "{ posts_connection(first: 2) { nodes { id comments { id } } } }";
    want_code(&env.gql(&admin, q, json!({})).await, "response_too_large");
    // Aliases share one budget.
    let q = "{ a: posts_connection(first: 2) { nodes { id } } b: posts_connection(first: 2) { nodes { id } } }";
    want_code(&env.gql(&admin, q, json!({})).await, "response_too_large");

    // Anonymous sees 3 published posts: exactly at the limit.
    let r = env.must_gql("", "{ posts_connection(first: 10) { nodes { id } } }", json!({})).await;
    want_len(&r, "posts_connection.nodes", 3);

    // returning counts, and a mutation over the limit is rolled back.
    let insert = |selection: &str| {
        let objects = ["a", "b", "c", "d"].map(|t| format!(r#"{{author_id: 1, title: "{t}"}}"#)).join(", ");
        format!("mutation {{ insert_posts(objects: [{objects}]) {{ {selection} }} }}")
    };
    const POSTS: &str = "SELECT COUNT(*) FROM posts";
    let before = env.query_int(POSTS, &[]).await;
    let r = env.gql(&admin, &insert("affected_rows returning { id }"), json!({})).await;
    want_code(&r, "response_too_large");
    assert_eq!(env.query_int(POSTS, &[]).await, before, "an over-limit returning must roll the insert back");
    // Without returning the same insert is fine.
    let r = env.must_gql(&admin, &insert("affected_rows"), json!({})).await;
    want_int(&r, "insert_posts.affected_rows", 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_response_byte_limit() {
    let Some(env) = Env::new(Setup::default().config(|c| c.server.max_response_bytes = Some(200))).await else {
        return;
    };
    let admin = env.token("admin", 4);
    env.must_gql(&admin, "{ posts_by_pk(id: 1) { id } }", json!({})).await;
    let big = "{ posts_connection(first: 10) { nodes { id title body } } }";
    let r = env.gql(&admin, big, json!({})).await.must_fail("max_response_bytes");
    want_code(&r, "response_too_large");
    want_no_data(&r);
    // A committed mutation says so.
    let q = "mutation { update_posts(where: {}, _set: {views: 1}) { returning { id title body } } }";
    env.gql(&admin, q, json!({})).await.must_fail("the mutation itself was applied");
    let n = env.query_int("SELECT COUNT(*) FROM posts WHERE views = 1", &[]).await;
    assert_eq!(n, 4, "the update must have committed");
    // Second role, same limit.
    want_code(&env.gql("", big, json!({})).await, "response_too_large");
}

const UNIQUE_ROLES_YAML: &str = r#"roles:
  admin:
    tables:
      "*":
        select: true
        insert: true
        update: true
        delete: true
      users:
        select:
          allow: true
          columns: [id, username, role, name, email, is_active, balance, metadata, created_at]
        insert: true
        update: true
        delete: true
  author:
    tables:
      users:
        select:
          allow: true
          columns: [id, name, is_active, created_at]
  reader:
    tables:
      users:
        select:
          allow: true
          columns: [id, name, email]
          filter: "is_active = 1"
  tagger:
    tables:
      tags:
        select: true
        update:
          allow: true
          columns: [slug, label, owner_id]
          filter: "owner_id = :jwt.sub"
          check: "owner_id = :jwt.sub"
        delete:
          allow: true
          filter: "owner_id = :jwt.sub"
  anonymous:
    tables:
      users:
        select:
          allow: true
          columns: [id, name, email]
          filterable_columns: [id, name]
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_unique_key_root_fields() {
    let setup = Setup::default().roles_yaml(UNIQUE_ROLES_YAML).sql([
        "CREATE TABLE tags (
            id BIGINT AUTO_INCREMENT PRIMARY KEY,
            owner_id BIGINT NOT NULL,
            slug VARCHAR(30) NOT NULL,
            label VARCHAR(30) NOT NULL,
            nick VARCHAR(10) NULL,
            UNIQUE KEY uq_owner_slug (owner_id, slug),
            UNIQUE KEY uq_nick (nick),
            UNIQUE KEY uq_label_prefix (label(4))
        )",
        "INSERT INTO tags (id, owner_id, slug, label) VALUES (1, 1, 'go', 'Go lang'), (2, 2, 'go', 'Gopher'), (3, 1, 'sql', 'SQL')",
    ]);
    let Some(env) = Env::new(setup).await else { return };
    let admin = env.token("admin", 4);

    let q = r#"{ users_by_email(email: "grace@example.com") { id name } users_by_username(username: "alan") { id } }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    want_int(&r, "users_by_email.id", 2);
    want_int(&r, "users_by_username.id", 3);
    let r = env.must_gql(&admin, r#"{ users_by_email(email: "nobody@example.com") { id } }"#, json!({})).await;
    want_null(&r, "users_by_email");
    let q = r#"{ tags_by_owner_id_and_slug(owner_id: 2, slug: "go") { id label } }"#;
    want_int(&env.must_gql(&admin, q, json!({})).await, "tags_by_owner_id_and_slug.id", 2);
    // Nullable and prefix unique indexes give no lookup.
    env.gql(&admin, r#"{ tags_by_nick(nick: "x") { id } }"#, json!({})).await.must_fail("tags_by_nick");
    env.gql(&admin, r#"{ tags_by_label(label: "SQL") { id } }"#, json!({})).await.must_fail("tags_by_label");

    // Negative RBAC: the author cannot read email/username, so has no lookup
    // by them; anonymous reads email but may not filter on it.
    let ada = env.token("author", 1);
    let by_email = r#"{ users_by_email(email: "grace@example.com") { id } }"#;
    env.gql(&ada, by_email, json!({})).await.must_fail("users_by_email");
    let q = r#"{ users_by_username(username: "grace") { id } }"#;
    env.gql(&ada, q, json!({})).await.must_fail("users_by_username");
    env.gql("", by_email, json!({})).await.must_fail("users_by_email");
    // The reader's row filter applies: inactive alan is hidden.
    let reader = env.token("reader", 1);
    want_int(&env.must_gql(&reader, by_email, json!({})).await, "users_by_email.id", 2);
    let r = env.must_gql(&reader, r#"{ users_by_email(email: "alan@example.com") { id } }"#, json!({})).await;
    want_null(&r, "users_by_email");
    let q = r#"mutation { update_users_by_email(email: "grace@example.com", _set: {name: "x"}) { id } }"#;
    env.gql(&reader, q, json!({})).await.must_fail("");

    // Point mutations by unique key, including one that changes the key.
    let q = r#"mutation { update_users_by_email(email: "grace@example.com", _set: {email: "hopper@example.com"}) { id email } }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    assert_eq!(r.string("update_users_by_email.email"), "hopper@example.com");
    let q = "SELECT COUNT(*) FROM users WHERE id = 2 AND email = 'hopper@example.com'";
    assert_eq!(env.query_int(q, &[]).await, 1, "email not updated");
    let q =
        "INSERT INTO users (id, username, password, name, email) VALUES (9, 'temp', 'x', 'Temp', 'temp@example.com')";
    env.exec(q, &[]).await;
    let q = r#"mutation { delete_users_by_username(username: "temp") { id name } }"#;
    want_int(&env.must_gql(&admin, q, json!({})).await, "delete_users_by_username.id", 9);
    assert_eq!(env.query_int("SELECT COUNT(*) FROM users WHERE id = 9", &[]).await, 0, "user 9 not deleted");

    // tagger (sub 1): its filter hides user 2's tag from update and delete,
    // and its check stops it from giving a tag away.
    let tagger = env.token("tagger", 1);
    let q = r#"mutation { update_tags_by_owner_id_and_slug(owner_id: 2, slug: "go", _set: {label: "mine"}) { id } }"#;
    want_null(&env.must_gql(&tagger, q, json!({})).await, "update_tags_by_owner_id_and_slug");
    let q = r#"mutation { delete_tags_by_owner_id_and_slug(owner_id: 2, slug: "go") { id } }"#;
    want_null(&env.must_gql(&tagger, q, json!({})).await, "delete_tags_by_owner_id_and_slug");
    let n = env.query_int("SELECT COUNT(*) FROM tags WHERE id = 2 AND label = 'Gopher'", &[]).await;
    assert_eq!(n, 1, "tag 2 was changed or deleted by a role whose filter hides it");
    let q = r#"mutation { update_tags_by_owner_id_and_slug(owner_id: 1, slug: "sql", _set: {owner_id: 2}) { id } }"#;
    want_code(&env.gql(&tagger, q, json!({})).await, "permission_error");
    let owner = env.query_int("SELECT owner_id FROM tags WHERE id = 3", &[]).await;
    assert_eq!(owner, 1, "tag 3 owner after a rejected update");
    let q =
        r#"mutation { update_tags_by_owner_id_and_slug(owner_id: 1, slug: "go", _set: {slug: "golang"}) { id slug } }"#;
    let r = env.must_gql(&tagger, q, json!({})).await;
    assert_eq!(r.string("update_tags_by_owner_id_and_slug.slug"), "golang", "key change: {}", r.raw);
    let q = r#"mutation { delete_tags_by_owner_id_and_slug(owner_id: 1, slug: "sql") { id } }"#;
    want_int(&env.must_gql(&tagger, q, json!({})).await, "delete_tags_by_owner_id_and_slug.id", 3);
}

/// The demo roles (mirrored by the harness defaults) carry an insert check on
/// comments: an author may only comment on posts it can see.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_demo_comment_check() {
    let Some(env) = Env::new(Setup::default()).await else { return };
    let (grace, ada) = (env.token("author", 2), env.token("author", 1));
    let q = r#"mutation($p: BigInt!) { insert_comments_one(object: {post_id: $p, body: "hi"}) { id user_id } }"#;
    want_code(&env.gql(&grace, q, json!({"p": 2})).await, "permission_error"); // ada's draft
    want_int(&env.must_gql(&grace, q, json!({"p": 1})).await, "insert_comments_one.user_id", 2);
    env.must_gql(&ada, q, json!({"p": 2})).await; // her own draft
}
