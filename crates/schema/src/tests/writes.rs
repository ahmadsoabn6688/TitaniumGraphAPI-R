//! Mutations against a database: transactions, write checks, hooks and the
//! rows they return.

use std::sync::Arc;
use std::time::Duration;

use gqlgate_db::{Db, Isolation};
use gqlgate_graphql::{ExecContext, FieldError, Response, Value};
use gqlgate_rbac::Identity;
use parking_lot::Mutex;

use crate::errors::{CODE_CONSTRAINT_VIOLATION, CODE_PERMISSION_ERROR, CODE_RESPONSE_TOO_LARGE};
use crate::hooks::{Hooks, MutationEvent, MutationOp, hook_fn};
use crate::limits::ResponseTracker;
use crate::testutil::{Gate, gate_on, json, json_map, messages, with_db, with_gate};

const SEVEN: &str = r#"{"sub": 7}"#;

async fn run(g: &Gate, query: &str) -> Response {
    g.run_with("r", SEVEN, query, "{}").await
}

async fn ok(g: &Gate, query: &str) -> Value {
    let r = run(g, query).await;
    assert!(r.errors.is_empty(), "{query}\n{}", messages(&r));
    r.data_value()
}

fn code(r: &Response) -> String {
    let ext = r.errors.first().and_then(|e| e.extensions.clone());
    ext.and_then(|e| e.get("code").and_then(Value::as_str).map(str::to_owned)).unwrap_or_default()
}

/// The first column of a query's rows.
async fn column(db: &Db, sql: &str) -> Vec<Value> {
    let rows = db.query(sql, &[]).await.unwrap_or_else(|e| panic!("{sql}: {e}")).rows;
    rows.into_iter().filter_map(|r| r.into_iter().next()).collect()
}

fn gate_db(g: &Gate) -> &Db {
    g.db.as_ref().expect("a database")
}

/// Every table of a test may be written by role r; rows must stay owned by
/// the caller.
const CHECKED: &str = r#"
roles:
  r:
    tables:
      "*":
        select: true
        insert: {allow: true, check: "owner = :jwt.sub"}
        update: {allow: true, check: "owner = :jwt.sub"}
        delete: true
"#;

const OPEN: &str = r#"
roles: {r: {tables: {"*": {select: true, insert: true, update: true, delete: true}}}}
"#;

// A key as sent may differ from the key as stored: the written rows are found
// by the latter.
#[tokio::test]
async fn keys_are_looked_up_as_stored() {
    let ddl = [
        "CREATE TABLE dec_t (k DECIMAL(10,2) PRIMARY KEY, owner INT NOT NULL)",
        "CREATE TABLE dt_t (k DATETIME PRIMARY KEY, owner INT NOT NULL)",
        "CREATE TABLE bin_t (k BINARY(4) PRIMARY KEY, owner INT NOT NULL)",
        "CREATE TABLE f_t (k FLOAT PRIMARY KEY, owner INT NOT NULL)",
        "CREATE TABLE ci_t (k VARCHAR(10) COLLATE utf8mb4_general_ci PRIMARY KEY, owner INT NOT NULL)",
    ];
    with_gate(&ddl, CHECKED, |g| async move {
        for (table, sent, stored) in [
            ("dec_t", r#""1.005""#, r#""1.01""#),
            ("dt_t", r#""2026-01-01T00:00:00.7Z""#, r#""2026-01-01T00:00:01Z""#),
            ("bin_t", r#""YWI=""#, r#""YWIAAA==""#),
            ("ci_t", r#""Ab""#, r#""Ab""#),
        ] {
            let insert = |owner: i32| {
                format!("mutation {{ insert_{table}(objects: [{{k: {sent}, owner: {owner}}}]) {{ affected_rows returning {{ k }} }} }}")
            };
            // The check sees the row under its stored key, so it cannot be
            // escaped by sending another form of it.
            let r = run(&g, &insert(8)).await;
            assert_eq!(code(&r), CODE_PERMISSION_ERROR, "{table}: {}", messages(&r));
            assert!(messages(&r).contains("does not satisfy"), "{table}: {}", messages(&r));
            let count = format!("SELECT COUNT(*) FROM {table}");
            assert_eq!(column(gate_db(&g), &count).await, [0.into()], "{table}: rolled back");

            let got = ok(&g, &insert(7)).await;
            let want = format!(r#"{{"insert_{table}": {{"affected_rows": 1, "returning": [{{"k": {stored}}}]}}}}"#);
            assert_eq!(got, json(&want));
        }
        // An update that moves the key.
        let got = ok(
            &g,
            r#"mutation { update_dec_t(where: {k: {_eq: "1.01"}}, _set: {k: "2.345"}) { affected_rows returning { k } } }"#,
        )
        .await;
        assert_eq!(got, json(r#"{"update_dec_t": {"affected_rows": 1, "returning": [{"k": "2.35"}]}}"#));

        // 0.1 is no FLOAT: the row cannot be found by it, so the check fails
        // closed.
        let r = run(&g, "mutation { insert_f_t(objects: [{k: 0.1, owner: 7}]) { affected_rows } }").await;
        assert_eq!(code(&r), CODE_PERMISSION_ERROR);
        assert!(messages(&r).contains("could not be found again by their key"), "{}", messages(&r));
        assert_eq!(column(gate_db(&g), "SELECT COUNT(*) FROM f_t").await, [0.into()]);
        ok(&g, "mutation { insert_f_t(objects: [{k: 0.5, owner: 7}]) { affected_rows } }").await;
    })
    .await;
}

// A key the database changes behind the update's back is not found again.
#[tokio::test]
async fn key_changed_by_the_database_fails_closed() {
    let ddl = [
        "CREATE TABLE t (k DATETIME(6) PRIMARY KEY DEFAULT CURRENT_TIMESTAMP(6) ON UPDATE CURRENT_TIMESTAMP(6),
          v INT, owner INT)",
        "INSERT INTO t VALUES ('2020-01-01', 1, 7)",
    ];
    with_gate(&ddl, CHECKED, |g| async move {
        let r = run(&g, "mutation { update_t(where: {}, _set: {v: 2, owner: 8}) { affected_rows } }").await;
        assert_eq!(code(&r), CODE_PERMISSION_ERROR);
        assert!(messages(&r).contains("could not be found again"), "{}", messages(&r));
        assert_eq!(column(gate_db(&g), "SELECT v FROM t").await, [1.into()]);
    })
    .await;
}

// The whole mutation is rolled back when one row fails the check, also when
// the check comes out NULL.
#[tokio::test]
async fn failed_checks_write_nothing() {
    let ddl = [
        "CREATE TABLE t (id BIGINT AUTO_INCREMENT PRIMARY KEY, v INT, owner INT)",
        "INSERT INTO t VALUES (1, 1, 7), (2, 2, 7)",
    ];
    with_gate(&ddl, CHECKED, |g| async move {
        for q in [
            "insert_t(objects: [{v: 3, owner: 7}, {v: 4, owner: 8}])",
            "insert_t(objects: [{v: 3, owner: 7}, {v: 4}])",
            "update_t(where: {}, _set: {owner: 8, v: 9})",
        ] {
            let r = run(&g, &format!("mutation {{ {q} {{ affected_rows }} }}")).await;
            assert_eq!(code(&r), CODE_PERMISSION_ERROR, "{q}: {}", messages(&r));
            let op = if q.starts_with("insert") { "insert" } else { "update" };
            assert_eq!(
                messages(&r),
                format!(
                    "permission check failed: a row written by this {op} on \"t\" does not satisfy the role's {op} \
                     check; nothing was written"
                )
            );
        }
        let rows = column(gate_db(&g), "SELECT CONCAT(id, ':', v, ':', owner) FROM t ORDER BY id").await;
        assert_eq!(rows, ["1:1:7".into(), "2:2:7".into()]);
        let got = ok(&g, "mutation { update_t(where: {}, _set: {v: 9}) { affected_rows } }").await;
        assert_eq!(got, json(r#"{"update_t": {"affected_rows": 2}}"#));
    })
    .await;
}

// affected_rows counts matched rows, returning keeps the order of the objects
// (ids of AUTO_RANDOM columns are not ascending), and what the select filter
// hides is written but not returned.
#[tokio::test]
async fn returning_and_affected_rows() {
    let ddl = [
        "CREATE TABLE t (id BIGINT AUTO_RANDOM PRIMARY KEY, name VARCHAR(10) UNIQUE NOT NULL, hidden INT DEFAULT 0)",
        "CREATE TABLE plain (a INT, b INT)",
    ];
    let yaml = r#"
tables: {plain: {primary_key: [a]}}
roles:
  r:
    tables:
      t: {select: {allow: true, filter: "hidden = 0"}, insert: true, update: true, delete: true}
      plain: {select: true, insert: true, update: true, delete: true}
"#;
    with_gate(&ddl, yaml, |g| async move {
        let got = ok(
            &g,
            r#"mutation { insert_t(objects: [{name: "c"}, {name: "a"}, {name: "h", hidden: 1}, {name: "b"}]) {
                 affected_rows returning { name } } }"#,
        )
        .await;
        let want = r#"{"insert_t": {"affected_rows": 4, "returning": [{"name": "c"}, {"name": "a"}, {"name": "b"}]}}"#;
        assert_eq!(got, json(want));

        // Unchanged rows count.
        let got =
            ok(&g, r#"mutation { update_t(where: {name: {_neq: "b"}}, _set: {hidden: 0}) { affected_rows } }"#).await;
        assert_eq!(got, json(r#"{"update_t": {"affected_rows": 3}}"#));
        ok(
            &g,
            r#"mutation { update_t(where: {name: {_eq: "h"}}, _set: {hidden: 1}) { affected_rows returning { id } } }"#,
        )
        .await;

        // By unique key, moving the key itself.
        let got = ok(&g, r#"mutation { update_t_by_name(name: "a", _set: {name: "z"}) { name } }"#).await;
        assert_eq!(got, json(r#"{"update_t_by_name": {"name": "z"}}"#));
        let got = ok(&g, r#"mutation { update_t_by_name(name: "gone", _set: {name: "y"}) { name } }"#).await;
        assert_eq!(got, json(r#"{"update_t_by_name": null}"#));

        // Deleting does not depend on what is shown, and deleted rows come
        // back as they were.
        let got =
            ok(&g, r#"mutation { delete_t(where: {name: {_neq: "b"}}) { affected_rows returning { name } } }"#).await;
        let returned = got.key("delete_t");
        assert_eq!(returned.key("affected_rows"), &3.into(), "{got:?}");
        assert_eq!(returned.key("returning").as_list().map(<[_]>::len), Some(2));
        assert_eq!(column(gate_db(&g), "SELECT name FROM t").await, ["b".into()]);

        // A table without a primary key writes, without returning.
        let got = ok(&g, "mutation { insert_plain(objects: [{a: 1}, {a: 1}]) { affected_rows } }").await;
        assert_eq!(got, json(r#"{"insert_plain": {"affected_rows": 2}}"#));
        let got = ok(&g, "mutation { update_plain(where: {}, _set: {b: 2}) { affected_rows } }").await;
        assert_eq!(got, json(r#"{"update_plain": {"affected_rows": 2}}"#));
    })
    .await;
}

#[tokio::test]
async fn database_errors_are_coded_and_masked() {
    let ddl = [
        "CREATE TABLE t (id INT PRIMARY KEY, email VARCHAR(50) UNIQUE, n INT NOT NULL)",
        "INSERT INTO t VALUES (1, 'ada@example.com', 1)",
    ];
    with_gate(&ddl, OPEN, |g| async move {
        let q = r#"mutation { insert_t(objects: [{id: 2, email: "x", n: 1}, {id: 3, email: "ada@example.com", n: 1}]) { affected_rows } }"#;
        let r = run(&g, q).await;
        assert_eq!(code(&r), CODE_CONSTRAINT_VIOLATION);
        assert_eq!(messages(&r), "unique constraint violated: a row with the same key already exists");
        assert_eq!(column(gate_db(&g), "SELECT id FROM t").await, [1.into()], "all or nothing");
        for (q, want) in [
            ("insert_t(objects: [])", "objects must not be empty"),
            ("update_t(where: {}, _set: {})", "_set must contain at least one column"),
        ] {
            let r = run(&g, &format!("mutation {{ {q} {{ affected_rows }} }}")).await;
            assert_eq!(messages(&r), want);
        }
    })
    .await;
}

type Log = Arc<Mutex<Vec<String>>>;

/// Records every event; an event on a value "stop-<phase>" fails.
fn recording_hooks(log: &Log) -> Hooks {
    let record = |phase: &'static str| {
        let log = log.clone();
        hook_fn(move |ev: &MutationEvent<'_>| {
            let log = log.clone();
            Box::pin(async move {
                // Hooks see the transaction's own writes.
                let rows = ev.tx.query("SELECT COUNT(*) FROM t", &[]).await.map_err(|e| e.to_string())?;
                log.lock().push(format!(
                    "{phase} {} {} by {} values {:?} affected {} rows {:?}",
                    ev.op, ev.table, ev.role, ev.values, ev.affected, rows.rows[0][0]
                ));
                let stop = Value::from(format!("stop-{phase}"));
                if ev.values.iter().any(|m| m.values().any(|v| *v == stop)) {
                    return Err(FieldError::new(format!("{phase} hook says no")));
                }
                Ok(())
            })
        })
    };
    let mut hooks = Hooks::default();
    for op in [MutationOp::Insert, MutationOp::Update, MutationOp::Delete] {
        hooks.before.insert(("*".into(), op), vec![record("before")]);
        hooks.after.insert(("t".into(), op), vec![record("after")]);
    }
    hooks
}

const HOOKED: &str = r#"
roles:
  r:
    tables:
      t:
        select: true
        insert: {allow: true, presets: {owner: ":jwt.sub"}, check: "v <> 'bad'"}
        update: {allow: true, columns: [v], presets: {owner: ":jwt.sub"}}
        delete: true
"#;

#[tokio::test]
async fn hooks_run_inside_the_transaction() {
    let ddl = ["CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(20) UNIQUE, owner INT)"];
    with_db(&ddl, |db, schema| async move {
        let log = Log::default();
        let g = gate_on(&db, &schema, HOOKED, recording_hooks(&log)).await.unwrap_or_else(|e| panic!("{e}"));
        let taken = || std::mem::take(&mut *log.lock());

        // Column names and presets, before and after the write.
        ok(&g, r#"mutation { insert_t(objects: [{id: 1, v: "a"}]) { affected_rows } }"#).await;
        assert_eq!(
            taken(),
            [
                r#"before insert t by r values [{"id": 1, "owner": 7.0, "v": "a"}] affected 0 rows 0"#,
                r#"after insert t by r values [{"id": 1, "owner": 7.0, "v": "a"}] affected 1 rows 1"#,
            ]
        );
        ok(&g, r#"mutation { update_t(where: {}, _set: {v: "b"}) { affected_rows } }"#).await;
        assert_eq!(
            taken(),
            [
                r#"before update t by r values [{"owner": 7.0, "v": "b"}] affected 0 rows 1"#,
                r#"after update t by r values [{"owner": 7.0, "v": "b"}] affected 1 rows 1"#,
            ]
        );

        // Either hook can refuse; nothing is written then.
        let insert = |v: &str| {
            format!(r#"mutation {{ insert_t(objects: [{{id: 2, v: "{v}"}}]) {{ affected_rows returning {{ id }} }} }}"#)
        };
        for phase in ["before", "after"] {
            let r = run(&g, &insert(&format!("stop-{phase}"))).await;
            assert_eq!(messages(&r), format!("{phase} hook says no"));
            assert_eq!(column(&db, "SELECT id FROM t").await, [1.into()]);
        }
        taken();

        // No after-hook acts on rows that are rolled back: neither by the
        // check, nor by a returning over the response limit.
        let r = run(&g, &insert("bad")).await;
        assert_eq!(code(&r), CODE_PERMISSION_ERROR);
        let tracker = Arc::new(ResponseTracker::new(1));
        let ctx = || {
            ExecContext::builder()
                .data(Arc::new(Identity::new("r", json_map(SEVEN))))
                .data(tracker.clone())
                .parallelism(2)
                .build()
        };
        let two = r#"mutation { insert_t(objects: [{id: 3, v: "c"}, {id: 4, v: "d"}]) { returning { id } } }"#;
        let r = g.run_in("r", ctx(), two, "{}").await;
        assert_eq!(code(&r), CODE_RESPONSE_TOO_LARGE, "{}", messages(&r));
        assert!(tracker.exceeded() && !tracker.committed());
        let seen = taken();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen.iter().all(|l| l.starts_with("before insert")), "{seen:?}");
        assert_eq!(column(&db, "SELECT id FROM t").await, [1.into()]);

        ok(&g, "mutation { delete_t_by_pk(id: 1) { v } }").await;
        assert_eq!(
            taken(),
            ["before delete t by r values [] affected 0 rows 1", "after delete t by r values [] affected 1 rows 0"]
        );
        assert!(g.run_in("r", ctx(), &insert("x"), "{}").await.errors.len() == 1, "the budget stays spent");
    })
    .await;
}

#[tokio::test]
async fn commits_are_recorded() {
    let ddl = ["CREATE TABLE t (id INT PRIMARY KEY)"];
    with_gate(&ddl, OPEN, |g| async move {
        let tracker = Arc::new(ResponseTracker::new(0));
        let ctx = ExecContext::builder()
            .data(Arc::new(Identity::new("r", json_map(SEVEN))))
            .data(tracker.clone())
            .parallelism(2)
            .build();
        let q = "mutation { insert_t(objects: [{id: 1}]) { affected_rows } }";
        let r = g.run_in("r", ctx.clone(), q, "{}").await;
        assert!(r.errors.is_empty() && tracker.committed() && !tracker.commit_unresolved());
        // One that fails before its commit leaves nothing open either.
        assert_eq!(g.run_in("r", ctx, q, "{}").await.errors.len(), 1);
        assert!(!tracker.commit_unresolved());
    })
    .await;
}

// A mutation that waited for a lock returns, and checks, the row as the other
// transaction left it, not as it was when the mutation began.
#[tokio::test]
async fn rows_are_read_as_locked() {
    let ddl = ["CREATE TABLE t (id INT PRIMARY KEY, v INT, w INT)", "INSERT INTO t VALUES (1, 1, 1)"];
    with_gate(&ddl, OPEN, |g| async move {
        let other = gate_db(&g).begin(Isolation::ReadCommitted).await.expect("begins");
        other.exec("UPDATE t SET v = 99 WHERE id = 1", &[]).await.expect("updates");
        let mutation = run(&g, "mutation { update_t(where: {id: {_eq: 1}}, _set: {w: 2}) { returning { v w } } }");
        let commit = async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            other.commit().await.expect("commits");
        };
        let (r, ()) = tokio::join!(mutation, commit);
        assert_eq!(r.data_value(), json(r#"{"update_t": {"returning": [{"v": 99, "w": 2}]}}"#), "{}", messages(&r));
    })
    .await;
}

// Relationships below returning read what the mutation wrote, also when an
// earlier mutation of the request read the same rows before.
#[tokio::test]
async fn returning_follows_relationships() {
    let ddl = [
        "CREATE TABLE users (id INT PRIMARY KEY, name VARCHAR(10))",
        "CREATE TABLE posts (id INT PRIMARY KEY, author_id INT, CONSTRAINT fk_a FOREIGN KEY (author_id) REFERENCES users (id))",
        "INSERT INTO users VALUES (1, 'ada')",
        "INSERT INTO posts VALUES (1, 1)",
    ];
    with_gate(&ddl, OPEN, |g| async move {
        let got = ok(
            &g,
            r#"mutation {
                 a: update_posts(where: {}, _set: {author_id: 1}) { returning { author { name posts_aggregate { count } } } }
                 insert_posts(objects: [{id: 2, author_id: 1}]) { affected_rows }
                 update_users(where: {}, _set: {name: "eve"}) { affected_rows }
                 b: update_posts_by_pk(id: 2, _set: {author_id: 1}) { author { name posts_aggregate { count } } } }"#,
        )
        .await;
        assert_eq!(got.key("a"), &json(r#"{"returning": [{"author": {"name": "ada", "posts_aggregate": {"count": 1}}}]}"#));
        assert_eq!(got.key("b"), &json(r#"{"author": {"name": "eve", "posts_aggregate": {"count": 2}}}"#));
    })
    .await;
}
