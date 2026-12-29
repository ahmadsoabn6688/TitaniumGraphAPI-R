//! End-to-end tests for data integrity edge cases: relationships through
//! foreign keys that share a constraint name, keyset paging on raw-byte keys,
//! mutations racing a concurrent writer, after-hooks and the response row
//! limit, legacy insert filters on default-generated keys, and the shared
//! mutation_response shape.

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use gqlgate::prelude::hook_fn;
use gqlgate_config::MUTATION_RESPONSE_SHARED;
use gqlgate_db::Isolation;
use serde_json::{Value as Json, json};

use crate::harness::{Env, GqlResult, Setup};
use crate::helpers::*;

/// admin reads everything; r sees only b row 1 and not a.secret.
const SAME_FK_ROLES: &str = r#"roles:
  admin:
    tables:
      "*": {select: true}
  r:
    tables:
      a: {select: {allow: true, columns: [id, name]}}
      b: {select: {allow: true, filter: "id = 1"}}
      c: {select: true}
      d: {select: true}
  anonymous:
    tables:
      b: {select: true}
"#;

/// Two foreign keys may share a constraint name on different tables (TiDB only
/// requires uniqueness per table). Each relationship must still read its own
/// target table through that table's permission, not whichever table's loader
/// was created first in the request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_same_named_foreign_keys() {
    let setup = Setup::default().roles_yaml(SAME_FK_ROLES).sql([
        "CREATE TABLE a (id BIGINT PRIMARY KEY, name VARCHAR(20) NOT NULL, secret VARCHAR(20) NOT NULL)",
        "CREATE TABLE b (id BIGINT PRIMARY KEY, name VARCHAR(20) NOT NULL)",
        "CREATE TABLE c (id BIGINT PRIMARY KEY, x_id BIGINT NOT NULL, CONSTRAINT fk_x FOREIGN KEY (x_id) REFERENCES a (id))",
        "CREATE TABLE d (id BIGINT PRIMARY KEY, x_id BIGINT NOT NULL, CONSTRAINT fk_x FOREIGN KEY (x_id) REFERENCES b (id))",
        "INSERT INTO a VALUES (1, 'A-one', 's1'), (2, 'A-two', 's2')",
        "INSERT INTO b VALUES (1, 'B-one'), (2, 'B-two')",
        "INSERT INTO c VALUES (1, 1), (2, 2)",
        "INSERT INTO d VALUES (10, 1), (20, 2)",
    ]);
    let Some(env) = Env::new(setup).await else { return };
    let in_order =
        |first: bool, x: &str, y: &str| if first { format!("{{ {x} {y} }}") } else { format!("{{ {y} {x} }}") };
    // x.name of d rows 10, 20 (None = null); c rows 1, 2 are always A-one, A-two.
    let objects = async |token: &str, c_first: bool, d_names: [Option<&str>; 2]| {
        let c = "c_connection { nodes { id x { id name } } }";
        let d = "d_connection { nodes { id x { id name } } }";
        let r = env.must_gql(token, &in_order(c_first, c, d), json!(null)).await;
        for (i, d_name) in d_names.into_iter().enumerate() {
            for (root, name) in [("c_connection", Some(["A-one", "A-two"][i])), ("d_connection", d_name)] {
                let p = format!("{root}.nodes.{i}.x");
                match name {
                    Some(name) => want_string(&r, &format!("{p}.name"), name),
                    None => want_null(&r, &p),
                }
            }
        }
    };
    let arrays = async |token: &str, a_first: bool, a_ids: &[&[i64]], b_ids: &[&[i64]]| {
        let a = "a_connection { nodes { id c { id } } }";
        let b = "b_connection { nodes { id d { id } } }";
        let r = env.must_gql(token, &in_order(a_first, a, b), json!(null)).await;
        for (i, want) in a_ids.iter().enumerate() {
            want_ids(&format!("a_first={a_first} a[{i}].c"), r.ids(&format!("a_connection.nodes.{i}.c")), want);
        }
        assert_eq!(r.list("b_connection.nodes").len(), b_ids.len(), "b rows: {}", r.raw);
        for (i, want) in b_ids.iter().enumerate() {
            want_ids(&format!("a_first={a_first} b[{i}].d"), r.ids(&format!("b_connection.nodes.{i}.d")), want);
        }
    };
    let admin = env.token("admin", 1);
    let r = env.token("r", 1);
    for first in [true, false] {
        objects(&admin, first, [Some("B-one"), Some("B-two")]).await;
        // r: b's row filter hides b 2, so d 20's x is null, never a's row 2.
        objects(&r, first, [Some("B-one"), None]).await;
        arrays(&admin, first, &[&[1], &[2]], &[&[10], &[20]]).await;
        arrays(&r, first, &[&[1], &[2]], &[&[10]]).await;
    }
    // Negative: r still cannot read a.secret through the relationship.
    env.gql(&r, "{ c_connection { nodes { x { secret } } } }", json!(null)).await.must_fail("secret");
}

/// admin reads everything; viewer never sees n = 4; anonymous cannot read the
/// key, so it gets no connection at all.
const BK_ROLES: &str = r#"roles:
  admin:
    tables:
      "*": {select: true}
      bkv: {select: true} # views are exposed by name only
  viewer:
    tables:
      bk: {select: {allow: true, filter: "n <> 4"}}
      bkv: {select: {allow: true, filter: "n <> 4"}}
  anonymous:
    tables:
      bk: {select: {allow: true, columns: [n]}}
"#;

/// Keyset cursors on BINARY keys (a real primary key, and a view's declared
/// key) must carry the raw bytes exactly: bytes that are not valid UTF-8 used
/// to be mangled into U+FFFD, and the next page then skipped rows silently.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_binary_key_cursors() {
    let setup = Setup::default().roles_yaml(BK_ROLES).extra_yaml("tables:\n  bkv:\n    primary_key: [uid]\n").sql([
        "CREATE TABLE bk (uid BINARY(2) PRIMARY KEY, n INT NOT NULL)",
        "INSERT INTO bk VALUES (0x1000, 1), (0x9F00, 2), (0xA000, 3), (0xC000, 4), (0xEFBF, 5), (0xF000, 6)",
        "CREATE VIEW bkv AS SELECT uid, n FROM bk",
    ]);
    let Some(env) = Env::new(setup).await else { return };
    let page = async |token: &str, root: &str| -> Vec<i64> {
        let q = format!(
            "query($after: String) {{ {root}(first: 1, after: $after) {{ nodes {{ n }} page_info {{ has_next_page end_cursor }} }} }}"
        );
        let mut out = Vec::new();
        let mut after = Json::Null;
        for _ in 0..10 {
            let r = env.must_gql(token, &q, json!({"after": after})).await;
            for i in 0..r.list(&format!("{root}.nodes")).len() {
                out.push(r.int(&format!("{root}.nodes.{i}.n")));
            }
            if r.get(&format!("{root}.page_info.has_next_page")) != true {
                return out;
            }
            after = r.string(&format!("{root}.page_info.end_cursor")).into();
        }
        panic!("{root}: paging did not end: {out:?}");
    };
    let admin = env.token("admin", 1);
    let viewer = env.token("viewer", 2);
    for root in ["bk_connection", "bkv_connection"] {
        want_ids(&format!("admin {root} pages"), page(&admin, root).await, &[1, 2, 3, 4, 5, 6]);
        want_ids(&format!("viewer {root} pages"), page(&viewer, root).await, &[1, 2, 3, 5, 6]);
    }
    // Negative: a role that cannot read the key cannot page on it.
    env.gql("", "{ bk_connection { nodes { n } } }", json!(null)).await.must_fail("bk_connection");
}

/// own reads only its rows, may update any row's name but must leave it owned
/// by itself (check), and may delete any row.
const RACE_ROLES: &str = r#"roles:
  admin:
    tables:
      "*": {select: true, insert: true, update: true, delete: true}
  own:
    tables:
      r:
        select: {allow: true, filter: "owner = :jwt.sub"}
        update: {allow: true, columns: [name, owner], check: "owner = :jwt.sub"}
        delete: true
  anonymous:
    tables:
      r: {select: {allow: true, columns: [id]}}
"#;

/// Runs `stmts` in a pessimistic transaction on its own connection, sends the
/// mutation while that transaction holds its row locks, and commits a moment
/// later, so the gateway's mutation, which started before the commit, has to
/// wait for the locks and then sees the committed change.
async fn while_locked(env: &Env, stmts: &[&str], token: &str, mutation: &str) -> GqlResult {
    let tx = env.db.begin(Isolation::Default).await.expect("begin");
    // Whatever the server's tidb_txn_mode is; the empty transaction before it
    // ends here.
    for s in ["BEGIN PESSIMISTIC"].iter().chain(stmts) {
        tx.exec(s, &[]).await.unwrap_or_else(|e| panic!("{s}: {e}"));
    }
    let mut request = pin!(env.gql(token, mutation, json!(null)));
    tokio::select! {
        r = &mut request => panic!("the mutation did not wait for the row lock: {}", r.raw),
        // the mutation is now waiting for the lock
        () = tokio::time::sleep(Duration::from_millis(1500)) => {}
    }
    tx.commit().await.expect("commit");
    match tokio::time::timeout(Duration::from_secs(30), request).await {
        Ok(r) => r,
        Err(_) => panic!("the mutation never finished: {mutation}"),
    }
}

/// A mutation that waited for a row lock must read `returning` and evaluate its
/// write check on the row as the other transaction committed it, not on the
/// snapshot from when it started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_mutations_read_locked_rows_current() {
    let setup = Setup::default().roles_yaml(RACE_ROLES).sql([
        "CREATE TABLE r (id BIGINT PRIMARY KEY, name VARCHAR(20) NOT NULL, owner BIGINT NOT NULL)",
        "INSERT INTO r VALUES (1, 'old', 1), (2, 'old', 1), (3, 'old', 1), (4, 'old', 1), (5, 'old', 1), (6, 'old', 2)",
    ]);
    let Some(env) = Env::new(setup).await else { return };
    let admin = env.token("admin", 9);
    let own = env.token("own", 1);

    // delete returning shows the row as it was when deleted.
    let r = while_locked(
        &env,
        &["UPDATE r SET name = 'new', owner = 2 WHERE id = 1"],
        &admin,
        "mutation { delete_r_by_pk(id: 1) { id name owner } }",
    )
    .await
    .must_ok();
    want_string(&r, "delete_r_by_pk.name", "new");
    want_int(&r, "delete_r_by_pk.owner", 2);

    // An update that leaves the row's values unchanged still returns the
    // committed name.
    let r = while_locked(
        &env,
        &["UPDATE r SET name = 'new' WHERE id = 2"],
        &admin,
        "mutation { update_r_by_pk(id: 2, _set: {owner: 1}) { id name owner } }",
    )
    .await
    .must_ok();
    want_string(&r, "update_r_by_pk.name", "new");

    // Negative (own, sub 1): the row moved to owner 2 while the update
    // waited. The update leaves it unchanged (same name), so only a current
    // read sees the move: the check must refuse, not pass on owner 1.
    let r = while_locked(
        &env,
        &["UPDATE r SET owner = 2 WHERE id = 3"],
        &own,
        r#"mutation { update_r_by_pk(id: 3, _set: {name: "old"}) { id } }"#,
    )
    .await;
    want_code(&r, "permission_error");
    assert_eq!(env.query_int("SELECT owner FROM r WHERE id = 3", &[]).await, 2, "row 3 owner");

    // Negative: own may delete row 5, but it now belongs to owner 2, which
    // own's select filter hides, so it is deleted but not returned.
    let r = while_locked(
        &env,
        &["UPDATE r SET owner = 2 WHERE id = 5"],
        &own,
        "mutation { delete_r_by_pk(id: 5) { id name } }",
    )
    .await
    .must_ok();
    want_null(&r, "delete_r_by_pk");
    assert_eq!(env.query_int("SELECT COUNT(*) FROM r WHERE id = 5", &[]).await, 0, "row 5 not deleted");

    // A row that came to match the where while the delete waited is
    // deleted and returned: affected_rows and returning agree.
    let r = while_locked(
        &env,
        &[
            "UPDATE r SET owner = 1 WHERE id = 6",
            "UPDATE r SET name = 'moved' WHERE id = 4",
            "INSERT INTO r VALUES (7, 'fresh', 1)",
        ],
        &admin,
        "mutation { delete_r(where: {owner: {_eq: 1}}) { affected_rows returning { id name } } }",
    )
    .await
    .must_ok();
    want_int(&r, "delete_r.affected_rows", r.list("delete_r.returning").len() as i64);
    want_ids("deleted rows", r.ids("delete_r.returning"), &[2, 4, 6, 7]);
    want_string(&r, "delete_r.returning.1.name", "moved");
}

/// `returning` is read (and counted against max_response_rows) before the
/// after-hooks run: a mutation rolled back for going over the limit has not
/// triggered any after-hook.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_returning_read_before_after_hooks() {
    let calls = Arc::new(AtomicI64::new(0));
    let counter = calls.clone();
    let hook = hook_fn(move |_ev| {
        let counter = counter.clone();
        Box::pin(async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    });
    let setup = Setup::default()
        .registry(|r| r.mutation_hook("e2e_returning_after", hook))
        .sql(["CREATE TABLE hooked (id BIGINT AUTO_INCREMENT PRIMARY KEY, body VARCHAR(20) NOT NULL)"])
        .extra_yaml(
            "hooks:\n  tables:\n    hooked:\n      after_insert: [e2e_returning_after]\n      after_update: [e2e_returning_after]\n",
        )
        .config(|c| c.server.max_response_rows = Some(2))
        .roles_yaml(
            "roles:
  admin:
    tables:
      hooked: {select: true, insert: true, update: true}
  writer:
    tables:
      hooked: {insert: true}
  anonymous:
    tables:
      hooked: {select: true}
",
        );
    let Some(env) = Env::new(setup).await else { return };
    let admin = env.token("admin", 1);
    let calls = || calls.load(Ordering::SeqCst);
    let three = r#"[{body: "a"}, {body: "b"}, {body: "c"}]"#;

    let q = format!("mutation {{ insert_hooked(objects: {three}) {{ returning {{ id }} }} }}");
    want_code(&env.gql(&admin, &q, json!(null)).await, "response_too_large");
    assert_eq!(calls(), 0, "after_insert ran for a rolled-back insert");
    let n = env.query_int("SELECT COUNT(*) FROM hooked", &[]).await;
    assert_eq!(n, 0, "the over-limit insert must roll back");
    let q = format!("mutation {{ insert_hooked(objects: {three}) {{ affected_rows }} }}");
    want_int(&env.must_gql(&admin, &q, json!(null)).await, "insert_hooked.affected_rows", 3);
    assert_eq!(calls(), 1, "after_insert calls");
    let q = r#"mutation { update_hooked(where: {}, _set: {body: "z"}) { returning { id } } }"#;
    want_code(&env.gql(&admin, q, json!(null)).await, "response_too_large");
    assert_eq!(calls(), 1, "after_update ran for a rolled-back update");
    let n = env.query_int("SELECT COUNT(*) FROM hooked WHERE body = 'z'", &[]).await;
    assert_eq!(n, 0, "the over-limit update must roll back");

    // writer cannot read the table: no returning, and its insert runs the
    // after-hook once.
    let writer = env.token("writer", 2);
    let q = r#"mutation { insert_hooked(objects: [{body: "w"}]) { returning { id } } }"#;
    env.gql(&writer, q, json!(null)).await.must_fail("returning");
    let q = r#"mutation { insert_hooked(objects: [{body: "w"}]) { affected_rows } }"#;
    env.must_gql(&writer, q, json!(null)).await;
    assert_eq!(calls(), 2, "after_insert calls");
}

/// A legacy insert.filter is not enforced where an inserted row's key may be
/// unknown (a DEFAULT (UUID()) key the role cannot write): such inserts keep
/// working as they did while the filter was ignored. Where the key is always
/// known it is still enforced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_legacy_insert_filter_default_key() {
    let setup = Setup::default()
        .sql(["CREATE TABLE notes (id VARCHAR(36) NOT NULL DEFAULT (UUID()) PRIMARY KEY, user_id BIGINT NOT NULL, \
               body VARCHAR(50) NOT NULL)"])
        .roles_yaml(
            r#"roles:
  admin:
    tables:
      "*": {select: true, insert: true}
  noter:
    tables:
      notes:
        select: true
        insert: {allow: true, columns: [user_id, body], filter: "user_id = :jwt.sub"}
      comments:
        select: true
        insert: {allow: true, columns: [post_id, user_id, body], filter: "user_id = :jwt.sub"}
  anonymous:
    tables:
      notes: {select: {allow: true, columns: [body]}}
"#,
        );
    let Some(env) = Env::new(setup).await else { return };
    let noter = env.token("noter", 1);
    let q = r#"mutation { insert_notes(objects: [{user_id: 1, body: "mine"}]) { affected_rows } }"#;
    want_int(&env.must_gql(&noter, q, json!(null)).await, "insert_notes.affected_rows", 1);
    let n = env.query_int("SELECT COUNT(*) FROM notes WHERE body = 'mine' AND id <> ''", &[]).await;
    assert_eq!(n, 1, "note not inserted with a generated key");
    // Negative: the role still cannot set the key it may not write.
    let q = r#"mutation { insert_notes(objects: [{id: "x", user_id: 1, body: "k"}]) { affected_rows } }"#;
    env.gql(&noter, q, json!(null)).await.must_fail("id");
    // comments has an AUTO_INCREMENT key: the legacy filter stays enforced.
    let q = r#"mutation { insert_comments_one(object: {post_id: 1, user_id: 2, body: "as grace"}) { id } }"#;
    want_code(&env.gql(&noter, q, json!(null)).await, "permission_error");
    let q = r#"mutation { insert_comments_one(object: {post_id: 1, user_id: 1, body: "as ada"}) { id } }"#;
    env.must_gql(&noter, q, json!(null)).await;
    // admin has no filter.
    let q = r#"mutation { insert_notes(objects: [{user_id: 2, body: "admin"}]) { affected_rows } }"#;
    env.must_gql(&env.token("admin", 4), q, json!(null)).await;
}

/// schema_gen.mutation_response: shared keeps the single mutation_response
/// object (affected_rows only) that clients generated against earlier versions
/// depend on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_shared_mutation_response() {
    let setup = Setup::default().config(|c| c.schema_gen.mutation_response = MUTATION_RESPONSE_SHARED.to_owned());
    let Some(env) = Env::new(setup).await else { return };
    for token in [env.token("admin", 4), env.token("author", 1)] {
        let q = r#"mutation { update_posts(where: {id: {_eq: 1}}, _set: {title: "T"}) { __typename affected_rows } }"#;
        want_string(&env.must_gql(&token, q, json!(null)).await, "update_posts.__typename", "mutation_response");
        let q = r#"mutation { update_posts(where: {id: {_eq: 1}}, _set: {title: "U"}) { returning { id } } }"#;
        env.gql(&token, q, json!(null)).await.must_fail("returning");
        assert_eq!(type_kind(&env, &token, "mutation_response").await, "OBJECT", "mutation_response kind");
    }
    // Negative: the author's update filter still applies (grace's post 3).
    let q = r#"mutation { update_posts(where: {id: {_eq: 3}}, _set: {title: "hijack"}) { affected_rows } }"#;
    want_int(&env.must_gql(&env.token("author", 1), q, json!(null)).await, "update_posts.affected_rows", 0);
}
