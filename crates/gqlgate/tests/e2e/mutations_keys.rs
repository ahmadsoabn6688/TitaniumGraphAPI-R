//! Regressions for mutations: keys stored in another form than sent, row
//! limits hit after a commit, and legacy insert.filter configs that must keep
//! booting.

use serde_json::json;

use crate::harness::{Env, Setup};
use crate::helpers::*;
use crate::modeling::checks::*;

/// Keys the database stores in another form than the one sent (DECIMAL
/// rounding, DATETIME fractional seconds, FLOAT precision, a key column
/// changed by ON UPDATE) must never let a written row escape the write check:
/// the rows are found again by their stored form, and a row that cannot be
/// found fails the check.
const KEY_FORM_FIXTURE: &str = "
CREATE TABLE ledger (id DECIMAL(10,2) PRIMARY KEY, owner BIGINT NOT NULL);
CREATE TABLE slots (at DATETIME PRIMARY KEY, owner BIGINT NOT NULL);
CREATE TABLE floats (k FLOAT PRIMARY KEY, owner BIGINT NOT NULL);
CREATE TABLE stamps (
    id INT NOT NULL,
    at TIMESTAMP(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6),
    owner BIGINT NOT NULL,
    note VARCHAR(20) NOT NULL DEFAULT '',
    PRIMARY KEY (id, at)
);
INSERT INTO ledger VALUES (5, 1), (7, 2);
INSERT INTO stamps (id, at, owner) VALUES (1, '2024-01-01 00:00:00', 1);
";

const KEY_FORM_ROLES_YAML: &str = r#"roles:
  admin:
    tables:
      "*":
        select: true
        insert: true
        update: true
        delete: true
  owner:
    tables:
      "*":
        select:
          allow: true
          filter: "owner = :jwt.sub"
        insert:
          allow: true
          check: "owner = :jwt.sub"
        update:
          allow: true
          filter: "owner = :jwt.sub"
          check: "owner = :jwt.sub"
  anonymous:
    tables:
      slots:
        select: true
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_write_check_stored_key_forms() {
    let setup = Setup::default().fixtures([KEY_FORM_FIXTURE]).roles_yaml(KEY_FORM_ROLES_YAML);
    let Some(env) = Env::new(setup).await else { return };
    let (one, two, admin) = (env.token("owner", 1), env.token("owner", 2), env.token("admin", 99));

    // DECIMAL: "1.005" is stored as 1.01. Giving the row to owner 2 must fail
    // the check (a lookup by "1.005" finds nothing).
    let q = r#"mutation { insert_ledger(objects: [{id: "1.005", owner: 2}]) { affected_rows returning { id } } }"#;
    want_code(&env.gql(&one, q, json!({})).await, "permission_error");
    let n = env.query_int("SELECT COUNT(*) FROM ledger WHERE owner = 2", &[]).await;
    assert_eq!(n, 1, "a rejected insert committed a row of owner 2");
    // The own row goes in and comes back in its stored form.
    let q =
        r#"mutation { insert_ledger(objects: [{id: "1.005", owner: 1}]) { affected_rows returning { id owner } } }"#;
    let r = env.must_gql(&one, q, json!({})).await;
    assert_eq!(r.string("insert_ledger.returning.0.id"), "1.01", "{}", r.raw);
    let r = env
        .must_gql(&one, r#"mutation { insert_ledger_one(object: {id: "2.004", owner: 1}) { id } }"#, json!({}))
        .await;
    assert_eq!(r.string("insert_ledger_one.id"), "2.00", "{}", r.raw);

    // An update moving the key: handing the row to owner 2 fails, keeping it
    // works and returns the new stored key.
    for q in [
        r#"mutation { update_ledger(where: {id: {_eq: "5"}}, _set: {id: "6.005", owner: 2}) { affected_rows returning { id } } }"#,
        r#"mutation { update_ledger_by_pk(id: "5", _set: {id: "6.005", owner: 2}) { id } }"#,
    ] {
        want_code(&env.gql(&one, q, json!({})).await, "permission_error");
    }
    let owner = env.query_int("SELECT owner FROM ledger WHERE id = 5", &[]).await;
    assert_eq!(owner, 1, "a rejected update moved row 5");
    let q = r#"mutation { update_ledger(where: {id: {_eq: "5"}}, _set: {id: "6.005"}) { affected_rows returning { id owner } } }"#;
    let r = env.must_gql(&one, q, json!({})).await;
    assert_eq!(r.string("update_ledger.returning.0.id"), "6.01", "{}", r.raw);
    let r = env
        .must_gql(&one, r#"mutation { update_ledger_by_pk(id: "6.01", _set: {id: "6.5"}) { id } }"#, json!({}))
        .await;
    assert_eq!(r.string("update_ledger_by_pk.id"), "6.50", "{}", r.raw);
    // Negative RBAC: owner 1 cannot touch (or see) owner 2's row 7.
    let q = r#"mutation { update_ledger(where: {id: {_eq: "7"}}, _set: {owner: 1}) { affected_rows } }"#;
    want_int(&env.must_gql(&one, q, json!({})).await, "update_ledger.affected_rows", 0);
    let r = env.must_gql(&two, "{ ledger_connection(first: 10) { nodes { id owner } } }", json!({})).await;
    want_len(&r, "ledger_connection.nodes", 1);
    assert_eq!(r.string("ledger_connection.nodes.0.id"), "7.00", "owner 2 sees {}", r.raw);

    // DATETIME: .7 seconds rounds up to the next second.
    let q = r#"mutation { insert_slots_one(object: {at: "2024-01-01T00:00:00.7Z", owner: 2}) { at } }"#;
    want_code(&env.gql(&one, q, json!({})).await, "permission_error");
    assert_eq!(env.query_int("SELECT COUNT(*) FROM slots", &[]).await, 0, "a rejected insert committed");
    let q = r#"mutation { insert_slots_one(object: {at: "2024-01-01T00:00:00.7Z", owner: 1}) { at owner } }"#;
    let r = env.must_gql(&one, q, json!({})).await;
    assert!(!r.get("insert_slots_one").is_null(), "insert_slots_one must return the row: {}", r.raw);

    // FLOAT 0.1 is stored as a nearby value that no lookup by 0.1 finds: the
    // check cannot be verified, so the insert fails closed.
    let q = "mutation { insert_floats_one(object: {k: 0.1, owner: 1}) { k } }";
    want_code(&env.gql(&one, q, json!({})).await, "permission_error");
    assert_eq!(env.query_int("SELECT COUNT(*) FROM floats", &[]).await, 0, "an unverifiable insert committed");
    env.must_gql(&one, "mutation { insert_floats_one(object: {k: 0.5, owner: 1}) { k } }", json!({})).await;

    // ON UPDATE CURRENT_TIMESTAMP changes a key column the update does not
    // set: the row cannot be found again, so a checked update fails closed.
    let q = r#"mutation { update_stamps(where: {id: {_eq: 1}}, _set: {note: "x"}) { affected_rows } }"#;
    want_code(&env.gql(&one, q, json!({})).await, "permission_error");
    let note = env.query_string("SELECT note FROM stamps WHERE id = 1", &[]).await;
    assert_eq!(note, "", "a rejected update committed");

    // A role without a check is unaffected, and returning finds the stored
    // form.
    let q = r#"mutation { insert_ledger(objects: [{id: "3.005", owner: 2}]) { returning { id owner } } }"#;
    let r = env.must_gql(&admin, q, json!({})).await;
    assert_eq!(r.string("insert_ledger.returning.0.id"), "3.01", "{}", r.raw);
    let q = r#"mutation { update_stamps(where: {id: {_eq: 1}}, _set: {note: "y"}) { affected_rows } }"#;
    want_int(&env.must_gql(&admin, q, json!({})).await, "update_stamps.affected_rows", 1);
}

/// Relationship rows under `returning` are read after the commit. When they
/// push the request over server.max_response_rows, data can come back null;
/// the error must then say the mutation was applied, so it is not retried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_response_row_limit_after_commit() {
    let Some(env) = Env::new(Setup::default().config(|c| c.server.max_response_rows = Some(3))).await else { return };
    let admin = env.token("admin", 4);
    let q = r#"mutation { update_users(where: {id: {_eq: 1}}, _set: {name: "Ada2"}) { returning { id posts { id comments { id } } } } }"#;
    let r = env.gql(&admin, q, json!({})).await.must_fail("the mutation itself was applied");
    want_code(&r, "response_too_large");
    let applied = r.errors.iter().any(|e| e.extensions["mutation_applied"] == true);
    assert!(applied, "the limit error must carry extensions.mutation_applied: {}", r.raw);
    let name = env.query_string("SELECT name FROM users WHERE id = 1", &[]).await;
    assert_eq!(name, "Ada2", "the update must have committed");
    // A query over the limit (nothing written) does not claim a write.
    let r = env.gql(&admin, "{ posts_connection(first: 10) { nodes { id } } }", json!({})).await;
    want_code(&r, "response_too_large");
    assert!(!r.raw.contains("applied"), "a read must not claim a write: {}", r.raw);
    // Top-level returning over the limit still rolls the mutation back.
    let q = "mutation { update_posts(where: {}, _set: {views: 7}) { returning { id } } }";
    let r = env.gql(&admin, q, json!({})).await;
    want_code(&r, "response_too_large");
    assert!(!r.raw.contains("applied"), "a rolled-back mutation must not claim a write: {}", r.raw);
    let n = env.query_int("SELECT COUNT(*) FROM posts WHERE views = 7", &[]).await;
    assert_eq!(n, 0, "an over-limit returning must roll the update back");
    // Second role: anonymous over the limit, no write claimed either.
    let r = env.gql("", "{ posts_connection(first: 10) { nodes { id comments { id } } } }", json!({})).await;
    want_code(&r, "response_too_large");
}

/// A legacy insert.filter that earlier versions ignored must not stop such a
/// config from booting (or reloading): where it cannot be enforced (a table
/// without a primary key, a "*" rule naming a column the table lacks) it is
/// skipped with a warning; elsewhere it is enforced as the insert check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_legacy_insert_filter_compat() {
    let legacy = r#"roles:
  admin:
    tables:
      "*":
        select: true
        insert: true
        update: true
        delete: true
  writer:
    tables:
      "*":
        select: true
        insert:
          allow: true
          filter: "user_id = :jwt.sub"
  anonymous:
    tables:
      posts:
        select: true
"#;
    let setup = Setup::default().sql(["CREATE TABLE nopk (a INT, b INT)"]).roles_yaml(legacy);
    let Some(mut env) = Env::new(setup).await else { return };
    let (writer, admin) = (env.token("writer", 3), env.token("admin", 4));

    // No primary key: inserts work as before.
    let q = "mutation { insert_nopk(objects: [{a: 1, b: 2}]) { affected_rows } }";
    want_int(&env.must_gql(&writer, q, json!({})).await, "insert_nopk.affected_rows", 1);
    // posts has no user_id: the rule is skipped there, as before.
    let q = r#"mutation { insert_posts_one(object: {author_id: 1, title: "legacy"}) { id } }"#;
    env.must_gql(&writer, q, json!({})).await;
    // comments has user_id: enforced, so writer 3 cannot comment as user 1.
    let comment = |user: i64, body: &str| {
        format!(
            r#"mutation {{ insert_comments_one(object: {{post_id: 1, user_id: {user}, body: "{body}"}}) {{ id }} }}"#
        )
    };
    want_code(&env.gql(&writer, &comment(1, "as ada"), json!({})).await, "permission_error");
    env.must_gql(&writer, &comment(3, "as alan"), json!({})).await;
    // A role without any write permission gets no mutations at all.
    env.gql("", &comment(1, "anon"), json!({})).await.must_fail("not configured for mutations");
    // admin has no filter.
    env.must_gql(&admin, &comment(1, "admin"), json!({})).await;

    // Hot reload accepts the same config.
    want_ok("reload with a legacy insert.filter", env.reload(legacy).await);
    let q = "mutation { insert_nopk(objects: [{a: 3, b: 4}]) { affected_rows } }";
    want_int(&env.must_gql(&writer, q, json!({})).await, "insert_nopk.affected_rows", 1);
}
