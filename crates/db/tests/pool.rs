//! Pooling, transactions, cancellation and errors against a real server.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use gqlgate_db::{Db, DbError, ExecResult, Isolation, Queryer, TlsMode};
use gqlgate_graphql::value::Value;
use support::proxy::{self, Proxy};
use support::{TestDb, connection_id, eventually, int, single, with_db};
use tokio::time::{sleep, timeout};

fn i(n: i64) -> Value {
    Value::Int(n)
}

async fn count(db: &Db) -> i64 {
    int(&single(db.query("SELECT COUNT(*) FROM t", &[]).await))
}

async fn create(db: &Db) {
    db.exec("CREATE TABLE t (id bigint AUTO_INCREMENT PRIMARY KEY, x int, u varchar(9) UNIQUE)", &[]).await.unwrap();
}

#[tokio::test]
async fn exec_results() {
    with_db("", |t| async move {
        let db = t.open(|_| {});
        create(&db).await;
        let r = |affected, last_insert_id| ExecResult { affected, last_insert_id };
        let run = async |sql: &str, args: &[Value]| db.exec(sql, args).await.unwrap();
        assert_eq!(run("INSERT INTO t (x, u) VALUES (1, 'a'), (2, 'b')", &[]).await, r(2, 1));
        assert_eq!(run("INSERT INTO t (x, u) VALUES (?, ?)", &[i(3), Value::str("c")]).await, r(1, 3));
        // Matched, not changed, rows.
        assert_eq!(run("UPDATE t SET x = 1 WHERE x = ?", &[i(1)]).await.affected, 1);
        assert_eq!(run("UPDATE t SET x = 1 WHERE x = 99", &[]).await.affected, 0);
        assert_eq!(run("INSERT INTO t (x, u) VALUES (3, 'c') ON DUPLICATE KEY UPDATE x = 4", &[]).await, r(2, 3));
        // A statement with rows through exec, and one without through query.
        assert_eq!(run("SELECT * FROM t", &[]).await, r(0, 0));
        assert_eq!(run("SELECT * FROM t WHERE x > ?", &[i(0)]).await, r(0, 0));
        let rows = db.query("INSERT INTO t (x) VALUES (?)", &[i(9)]).await.unwrap();
        assert_eq!((rows.columns.len(), rows.rows.len()), (0, 0));
        assert_eq!(run("DELETE FROM t WHERE x < ?", &[i(100)]).await.affected, 4);
        assert_eq!(db.stats().open, 1);

        let changed = t.open(|o| o.client_found_rows = false);
        run("INSERT INTO t (x) VALUES (1)", &[]).await;
        assert_eq!(changed.exec("UPDATE t SET x = 1 WHERE x = ?", &[i(1)]).await.unwrap().affected, 0);
    })
    .await;
}

#[tokio::test]
async fn errors() {
    with_db("", |t| async move {
        let db = t.open(|_| {});
        create(&db).await;
        db.exec("INSERT INTO t (u) VALUES ('a')", &[]).await.unwrap();
        for args in [&[][..], &[Value::str("a")]] {
            let sql = if args.is_empty() { "INSERT INTO t (u) VALUES ('a')" } else { "INSERT INTO t (u) VALUES (?)" };
            let err = db.exec(sql, args).await.unwrap_err();
            assert_eq!(err.to_string(), "Error 1062 (23000): Duplicate entry 'a' for key 't.u'");
            assert_eq!(err.code(), Some(1062));
        }
        let text = async |sql: &str, args: &[Value]| db.query(sql, args).await.unwrap_err().to_string();
        assert_eq!(text("SELECT nope FROM t", &[]).await, "Error 1054 (42S22): Unknown column 'nope' in 'field list'");
        assert_eq!(
            text("SELECT nope FROM t WHERE id = ?", &[i(1)]).await,
            "Error 1054 (42S22): Unknown column 'nope' in 'field list'"
        );
        assert_eq!(text("SELECT ?", &[i(1), i(2)]).await, "sql: expected 1 arguments, got 2");
        assert_eq!(text("SELECT 1", &[i(1)]).await, "sql: expected 0 arguments, got 1");
        assert_eq!(
            text("SELECT ?", &[Value::list(vec![])]).await,
            "sql: converting argument $1 type: unsupported type list"
        );
        // Several statements in one text are refused, also without arguments.
        assert!(text("SELECT 1; SELECT 2", &[]).await.starts_with("Error "));
        assert!(text("SELECT 1; DROP TABLE t", &[]).await.starts_with("Error "));
        assert_eq!(count(&db).await, 1);
        assert_eq!(single(db.query("SELECT 'a;b';", &[]).await), Value::str("a;b"));
        db.exec("CREATE TABLE c (a int COMMENT 'x;y')", &[]).await.unwrap();
        // The driver's named parameters are not a thing.
        assert!(text("SELECT :foo, ?", &[i(1)]).await.starts_with("Error 1064 (42000): You have an error in your SQL"));
        assert_eq!(single(db.query("SELECT ?-'1:x'", &[i(3)]).await), Value::Float(2.0));
        let rows = db.query("SELECT ? * 1e-5, 'a:b'", &[i(100_000)]).await.unwrap();
        assert_eq!(rows.rows[0], [Value::Float(1.0), Value::str("a:b")]);
        // An error while rows are already flowing leaves the connection fine.
        let err = db.query("SELECT IF(id = 1, (SELECT 1 UNION SELECT 2), 0) FROM t", &[]).await.unwrap_err();
        assert_eq!(err.code(), Some(1242));
        // None of this cost a connection.
        assert_eq!(db.stats().open, 1);

        let bad = t.open(|o| o.password = "wrong".to_owned());
        assert_eq!(bad.ping().await.unwrap_err().code(), Some(1045));
        let bad = t.open(|o| o.schema = "gqlgate_ut_absent".to_owned());
        assert_eq!(
            bad.ping().await.unwrap_err().to_string(),
            "Error 1049 (42000): Unknown database 'gqlgate_ut_absent'"
        );
        let bad = t.open(|o| drop(o.session.insert("nosuch".to_owned(), "1".to_owned())));
        assert_eq!(bad.ping().await.unwrap_err().to_string(), "Error 1193 (HY000): Unknown system variable 'nosuch'");
        let bad = t.open(|o| (o.host, o.port) = ("127.0.0.1".to_owned(), 1));
        let err = bad.query("SELECT 1", &[]).await.unwrap_err();
        assert_eq!(err, DbError::Unavailable("dial tcp 127.0.0.1:1: connect: connection refused".to_owned()));
        assert_eq!(bad.stats().open, 0);
    })
    .await;
}

#[tokio::test]
async fn session_options() {
    with_db(
        "tidb_mem_quota_query=123456789&charset=nosuch,utf8mb4&collation=utf8mb4_general_ci&compress=true",
        |t| async move {
            let db = t.open(|o| o.columns_with_alias = true);
            let rows = db
                .query("SELECT @@tidb_mem_quota_query, @@collation_connection, @@character_set_results", &[])
                .await
                .unwrap();
            assert_eq!(
                rows.rows[0],
                [Value::str("123456789"), Value::str("utf8mb4_general_ci"), Value::str("utf8mb4")]
            );
            create(&db).await;
            let rows = db.query("SELECT a.x, 1 AS one FROM t AS a", &[]).await.unwrap();
            assert_eq!(rows.columns.iter().map(|c| &*c.name).collect::<Vec<_>>(), ["a.x", "one"]);
            // Long enough to be compressed both ways.
            let long = "ab".repeat(100_000);
            assert_eq!(single(db.query("SELECT CONCAT(?, '')", &[Value::str(long.as_str())]).await), Value::str(long));
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn small_pool_under_load() {
    with_db("", |t| async move {
        let db = t.open(|o| (o.max_open_conns, o.max_idle_conns) = (3, 2));
        create(&db).await;
        let peak = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..60)
            .map(|n| {
                let (db, peak) = (db.clone(), peak.clone());
                tokio::spawn(async move {
                    match n % 3 {
                        0 => {
                            let got = db.query("SELECT ?, SLEEP(0.01)", &[i(n)]).await.unwrap();
                            assert_eq!(got.rows[0][0], i(n));
                        }
                        1 => drop(db.exec("INSERT INTO t (x) VALUES (?)", &[i(n)]).await.unwrap()),
                        _ => {
                            let tx = db.begin(Isolation::ReadCommitted).await.unwrap();
                            tx.exec("INSERT INTO t (x) VALUES (?)", &[i(n)]).await.unwrap();
                            if n % 2 == 0 { tx.commit().await.unwrap() } else { tx.rollback().await.unwrap() }
                        }
                    }
                    peak.fetch_max(db.stats().open, Ordering::Relaxed);
                })
            })
            .collect();
        let mut seen = 0;
        while !tasks.iter().all(|t| t.is_finished()) {
            seen = seen.max(t.processes().await.len());
            sleep(Duration::from_millis(5)).await;
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert!((1..=3).contains(&seen), "{seen} connections seen");
        assert_eq!(peak.load(Ordering::Relaxed), 3);
        assert_eq!(count(&db).await, 20 + 10);
        let stats = db.stats();
        assert_eq!((stats.max_open, stats.idle, stats.in_use), (3, 2, stats.open - 2));
        assert!(stats.wait_count > 0 && stats.wait_duration > Duration::ZERO);
        eventually("the surplus connection to close", async || db.stats().open == 2).await;
        eventually("the server to notice", async || t.processes().await.len() == 2).await;
    })
    .await;
}

#[tokio::test]
async fn lifetime() {
    with_db("", |t| async move {
        let db = t.open(|o| o.max_lifetime = Duration::from_millis(400));
        let first = connection_id(&db).await;
        assert_eq!(connection_id(&db).await, first);
        // Closed while idle, without anyone asking for a connection.
        eventually("the idle connection to expire", async || db.stats().open == 0).await;
        assert_ne!(connection_id(&db).await, first);
        // And again after the pool had been empty.
        eventually("the next one to expire", async || db.stats().open == 0).await;

        let none = t.open(|o| o.max_idle_conns = 0);
        let first = connection_id(&none).await;
        assert_ne!(connection_id(&none).await, first);
    })
    .await;
}

/// Runs one ping; the most connections that were open meanwhile.
async fn peak_of_ping(db: &Db) -> usize {
    let mut ping = std::pin::pin!(db.ping());
    let mut peak = 0;
    std::future::poll_fn(|cx| {
        let done = ping.as_mut().poll(cx);
        peak = peak.max(db.stats().open);
        done
    })
    .await
    .unwrap();
    peak
}

/// A connection being closed still counts for the server, so it does for the
/// cap.
#[tokio::test]
async fn closing_connections_count() {
    with_db("", |t| async move {
        // Not kept.
        let db = t.open(|o| (o.max_open_conns, o.max_idle_conns) = (1, 0));
        for _ in 0..3 {
            assert_eq!(peak_of_ping(&db).await, 1);
        }
        // Expired, found by the caller: nothing else runs during this sleep.
        let lifetime = Duration::from_millis(300);
        let db = t.open(|o| (o.max_open_conns, o.max_lifetime) = (1, lifetime));
        let first = connection_id(&db).await;
        std::thread::sleep(lifetime);
        assert_eq!(peak_of_ping(&db).await, 1);
        assert_ne!(connection_id(&db).await, first);
        // Expired, found by the pool.
        while db.stats().idle == 1 {
            tokio::task::yield_now().await;
        }
        assert_eq!(peak_of_ping(&db).await, 1);
    })
    .await;
}

#[tokio::test]
async fn dead_idle_connections_are_replaced() {
    with_db("", |t| async move {
        let db = t.open(|_| {});
        create(&db).await;
        let insert = "INSERT INTO t (x) VALUES (?)";
        db.exec(insert, &[i(0)]).await.unwrap();
        for n in 1..=4 {
            // Several idle connections, all killed.
            let (a, b) = tokio::join!(
                db.query("SELECT CONNECTION_ID(), SLEEP(0.05)", &[]),
                db.query("SELECT CONNECTION_ID(), SLEEP(0.05)", &[])
            );
            for rows in [a, b] {
                t.kill(int(&rows.unwrap().rows[0][0])).await;
            }
            sleep(Duration::from_millis(120)).await;
            match n {
                1 => drop(db.exec(insert, &[i(n)]).await.unwrap()),
                2 => drop(db.exec("INSERT INTO t (x) VALUES (2)", &[]).await.unwrap()),
                3 => {
                    let tx = db.begin(Isolation::ReadCommitted).await.unwrap();
                    tx.exec(insert, &[i(n)]).await.unwrap();
                    tx.commit().await.unwrap();
                }
                _ => db.ping().await.unwrap(),
            }
        }
        assert_eq!(count(&db).await, 4);
    })
    .await;
}

/// Starts `SLEEP(60)`, gives up on it, and checks that the server stops it.
async fn cancel(t: &TestDb, on: Queryer<'_>, args: &[Value]) {
    let sql = if args.is_empty() { "SELECT SLEEP(60)" } else { "SELECT SLEEP(?)" };
    assert!(timeout(Duration::from_millis(300), on.query(sql, args)).await.is_err());
    eventually("the statement to stop", async || !t.processes().await.iter().any(|(_, sql)| sql.contains("SLEEP")))
        .await;
}

#[tokio::test]
async fn cancellation() {
    with_db("", |t| async move {
        let db = t.open(|o| o.max_open_conns = 1);
        create(&db).await;
        for args in [&[][..], &[i(60)]] {
            let before = connection_id(&db).await;
            let sql = if args.is_empty() { "SELECT SLEEP(60)" } else { "SELECT SLEEP(?)" };
            assert!(timeout(Duration::from_millis(300), db.query(sql, args)).await.is_err());
            // The only slot is free at once, with another connection.
            assert_eq!(db.stats().open, 0);
            let start = Instant::now();
            assert_ne!(connection_id(&db).await, before);
            assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
            cancel(&t, (&db).into(), args).await;
        }

        // Interrupted between rows.
        let endless = "SELECT a.n FROM (WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 1000)
                       SELECT n FROM r) a JOIN (WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 1000)
                       SELECT n FROM r) b JOIN (WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 1000)
                       SELECT n FROM r) c";
        assert!(timeout(Duration::from_millis(700), db.query(endless, &[])).await.is_err());
        assert_eq!(db.stats().open, 0);
        eventually("the server to stop sending", async || {
            !t.processes().await.iter().any(|(_, sql)| sql.contains("RECURSIVE"))
        })
        .await;
        assert_eq!(count(&db).await, 0);

        // Waiting for a slot can be given up, too.
        let tx = db.begin(Isolation::Default).await.unwrap();
        assert!(timeout(Duration::from_millis(50), db.ping()).await.is_err());
        tx.rollback().await.unwrap();
        db.ping().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn cancelled_transaction() {
    with_db("", |t| async move {
        let db = t.open(|o| o.max_open_conns = 2);
        create(&db).await;
        db.exec("INSERT INTO t (id, x) VALUES (1, 1)", &[]).await.unwrap();
        let tx = db.begin(Isolation::ReadCommitted).await.unwrap();
        tx.exec("UPDATE t SET x = 2 WHERE id = ?", &[i(1)]).await.unwrap();
        cancel(&t, (&tx).into(), &[i(60)]).await;
        // The transaction is over; its lock is gone.
        let gone = "sql: transaction has already been committed or rolled back";
        assert_eq!(tx.exec("UPDATE t SET x = 3", &[]).await.unwrap_err().to_string(), gone);
        let update = db.exec("UPDATE t SET x = x + 10 WHERE id = 1", &[]);
        assert_eq!(timeout(Duration::from_secs(5), update).await.unwrap().unwrap().affected, 1);
        assert_eq!(single(db.query("SELECT x FROM t", &[]).await), i(11));
        assert_eq!(tx.commit().await.unwrap_err().to_string(), gone);
    })
    .await;
}

#[tokio::test]
async fn transactions() {
    with_db("", |t| async move {
        let db = t.open(|o| (o.max_open_conns, o.max_idle_conns) = (1, 1));
        create(&db).await;
        let id = connection_id(&db).await;

        let tx = db.begin(Isolation::ReadCommitted).await.unwrap();
        tx.exec("INSERT INTO t (x) VALUES (?)", &[i(1)]).await.unwrap();
        // A rejected statement does not end the transaction.
        assert_eq!(tx.exec("INSERT INTO t (id) VALUES (1)", &[]).await.unwrap_err().code(), Some(1062));
        assert_eq!(single(Queryer::Tx(&tx).query("SELECT COUNT(*) FROM t", &[]).await), i(1));
        tx.commit().await.unwrap();
        assert_eq!(count(&db).await, 1);

        let tx = db.begin(Isolation::Default).await.unwrap();
        tx.exec("DELETE FROM t", &[]).await.unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(count(&db).await, 1);

        // Dropped: rolled back, and the connection is not lost over it.
        let tx = db.begin(Isolation::RepeatableRead).await.unwrap();
        tx.exec("DELETE FROM t", &[]).await.unwrap();
        drop(tx);
        assert_eq!(count(&db).await, 1);
        assert_eq!(connection_id(&db).await, id);

        // A plain BEGIN does not reach the next caller.
        db.exec("BEGIN", &[]).await.unwrap();
        db.exec("DELETE FROM t", &[]).await.unwrap();
        assert_ne!(connection_id(&db).await, id);
        eventually("autocommit", async || count(&db).await == 0).await;
    })
    .await;
}

#[tokio::test]
async fn isolation_is_per_transaction() {
    with_db("", |t| async move {
        let db = t.open(|o| (o.max_open_conns, o.max_idle_conns) = (1, 1));
        let other = t.open(|_| {});
        create(&db).await;
        // Whether a transaction sees rows committed after its first read.
        let sees_new_rows = async |iso| {
            let tx = db.begin(iso).await.unwrap();
            let before = int(&single(tx.query("SELECT COUNT(*) FROM t", &[]).await));
            other.exec("INSERT INTO t (x) VALUES (1)", &[]).await.unwrap();
            let after = int(&single(tx.query("SELECT COUNT(*) FROM t", &[]).await));
            tx.commit().await.unwrap();
            after > before
        };
        assert!(sees_new_rows(Isolation::ReadCommitted).await);
        assert!(!sees_new_rows(Isolation::Default).await);
        assert!(sees_new_rows(Isolation::ReadCommitted).await);
        assert!(!sees_new_rows(Isolation::RepeatableRead).await);
        // Also after one that was given up.
        drop(db.begin(Isolation::ReadCommitted).await.unwrap());
        assert!(!sees_new_rows(Isolation::Default).await);
        assert_eq!(single(db.query("SELECT @@transaction_isolation", &[]).await), Value::str("REPEATABLE-READ"));
        assert_eq!(db.stats().open, 1);
    })
    .await;
}

#[tokio::test]
async fn prepared_statements_are_cached() {
    with_db("", |mut t| async move {
        let direct = t.open(|_| {});
        create(&direct).await;
        direct.exec("INSERT INTO t (x) VALUES (1), (2)", &[]).await.unwrap();
        let proxy = Proxy::start(&mut t.options, None).await;
        let db = t.open(|o| o.statement_cache = 2);
        let query = |n: usize| format!("SELECT x + {n} FROM t WHERE x = ?");
        let run = async |n: usize| single(db.query(&query(n), &[i(2)]).await);

        for _ in 0..5 {
            assert_eq!(run(0).await, i(2));
        }
        assert_eq!((proxy.count(proxy::PREPARE), proxy.count(proxy::EXECUTE)), (1, 5));
        // Nothing else is sent, in particular no ping or reset between uses.
        assert_eq!((proxy.count(proxy::PING), proxy.count(proxy::RESET), proxy.count(proxy::QUERY)), (0, 0, 2));

        // The least recently used one goes.
        proxy.clear();
        for n in [1, 0, 2, 0, 1] {
            assert_eq!(run(n).await, i(2 + n as i64));
        }
        assert_eq!(proxy.texts(proxy::PREPARE), [query(1), query(2), query(1)]);
        eventually("the evicted ones to be closed", async || proxy.count(proxy::CLOSE) == 2).await;

        // A long text is not worth keeping.
        proxy.clear();
        let long = format!("SELECT ? /* {} */", "x".repeat(20_000));
        for _ in 0..2 {
            assert_eq!(single(db.query(&long, &[i(1)]).await), i(1));
        }
        assert_eq!(proxy.count(proxy::PREPARE), 2);
        eventually("the long ones to be closed", async || proxy.count(proxy::CLOSE) == 2).await;

        // Statements the server has forgotten are prepared again.
        for code in [1243, 1615, 8113] {
            proxy.clear();
            proxy.fail_next(proxy::EXECUTE, code, "stale");
            assert_eq!(run(1).await, i(3));
            assert_eq!((proxy.count(proxy::PREPARE), proxy.count(proxy::EXECUTE)), (1, 2));
        }
        // But a fresh one that fails the same way is an error.
        proxy.fail_next(proxy::EXECUTE, 1615, "stale");
        assert_eq!(db.query(&query(7), &[i(1)]).await.unwrap_err().code(), Some(1615));

        // Out of prepared statements: make room and go on, keeping fewer.
        run(1).await;
        proxy.clear();
        proxy.fail_next(proxy::PREPARE, 1461, "Can't create more than max_prepared_stmt_count statements");
        assert_eq!(run(8).await, i(10));
        assert_eq!(proxy.texts(proxy::PREPARE), [query(8), query(8)]);
        assert_eq!(proxy.count(proxy::CLOSE), 2);
        proxy.clear();
        assert_eq!((run(8).await, run(9).await), (i(10), i(11)));
        assert_eq!(proxy.count(proxy::PREPARE), 1);
        eventually("the evicted one to be closed", async || proxy.count(proxy::CLOSE) == 1).await;
        assert_eq!(db.stats().open, 1);
        assert_eq!(proxy.connections(), 1);
    })
    .await;
}

#[tokio::test]
async fn statements_survive_schema_changes() {
    with_db("", |t| async move {
        let db = t.open(|o| (o.max_open_conns, o.max_idle_conns) = (1, 1));
        create(&db).await;
        db.exec("INSERT INTO t (x, u) VALUES (1, 'a')", &[]).await.unwrap();
        let all = "SELECT * FROM t WHERE id = ?";
        assert_eq!(db.query(all, &[i(1)]).await.unwrap().columns.len(), 3);
        db.exec("ALTER TABLE t ADD COLUMN z varchar(5) DEFAULT 'zz'", &[]).await.unwrap();
        let rows = db.query(all, &[i(1)]).await.unwrap();
        assert_eq!((rows.columns.len(), &rows.rows[0][3]), (4, &Value::str("zz")));
        db.exec("ALTER TABLE t DROP COLUMN x", &[]).await.unwrap();
        db.exec("ALTER TABLE t MODIFY COLUMN z int DEFAULT 5", &[]).await.unwrap_err();
        let rows = db.query(all, &[i(1)]).await.unwrap();
        assert_eq!(rows.columns.iter().map(|c| &*c.name).collect::<Vec<_>>(), ["id", "u", "z"]);
        // A column that is gone is reported as for a new statement.
        let z = "SELECT z FROM t WHERE id = ?";
        db.query(z, &[i(1)]).await.unwrap();
        db.exec("ALTER TABLE t DROP COLUMN z", &[]).await.unwrap();
        assert_eq!(db.query(z, &[i(1)]).await.unwrap_err().code(), Some(1054));
        db.exec("DROP TABLE t", &[]).await.unwrap();
        assert_eq!(db.query(all, &[i(1)]).await.unwrap_err().code(), Some(1146));
        assert_eq!(db.stats().open, 1);
    })
    .await;
}

#[tokio::test]
async fn timeouts() {
    with_db("", |t| async move {
        let db = t.open(|o| o.read_timeout = Some(Duration::from_millis(300)));
        db.ping().await.unwrap();
        let err = db.query("SELECT SLEEP(20)", &[]).await.unwrap_err();
        assert_eq!(err, DbError::Unavailable("invalid connection".to_owned()));
        assert_eq!(db.stats().open, 0);

        // A server that accepts but never speaks.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = silent.local_addr().unwrap().port();
        let db = t.open(|o| {
            (o.host, o.port) = ("127.0.0.1".to_owned(), port);
            o.connect_timeout = Some(Duration::from_millis(100));
        });
        let err = db.ping().await.unwrap_err();
        assert_eq!(err, DbError::Unavailable(format!("dial tcp 127.0.0.1:{port}: i/o timeout")));
    })
    .await;
}

#[tokio::test]
async fn close() {
    with_db("", |t| async move {
        let db = t.open(|o| o.max_open_conns = 1);
        create(&db).await;
        let tx = db.begin(Isolation::Default).await.unwrap();
        tx.exec("INSERT INTO t (x) VALUES (1)", &[]).await.unwrap();
        let waiting = tokio::spawn({
            let db = db.clone();
            async move { db.ping().await }
        });
        sleep(Duration::from_millis(20)).await;
        db.close().await;
        let closed = "sql: database is closed";
        assert_eq!(waiting.await.unwrap().unwrap_err().to_string(), closed);
        assert_eq!(db.query("SELECT 1", &[]).await.unwrap_err().to_string(), closed);
        // What is running may finish.
        tx.commit().await.unwrap();
        eventually("the last connection to close", async || db.stats().open == 0).await;
        assert_eq!(count(&t.open(|_| {})).await, 1);
    })
    .await;
}

fn acceptor(cert: Vec<u8>, key: Vec<u8>) -> tokio_rustls::TlsAcceptor {
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(key).into();
    let config = rustls::ServerConfig::builder_with_provider(rustls::crypto::aws_lc_rs::default_provider().into())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.into()], key)
        .unwrap();
    tokio_rustls::TlsAcceptor::from(Arc::new(config))
}

#[tokio::test]
async fn tls() {
    with_db("", |t| async move {
        let ck = rcgen::generate_simple_self_signed(vec!["elsewhere".to_owned()]).unwrap();
        let acceptor = acceptor(ck.cert.der().to_vec(), ck.signing_key.serialize_der());
        let mut options = t.options.clone();
        let proxy = Proxy::start(&mut options, Some(acceptor)).await;
        let open = |tls| {
            let mut o = options.clone();
            o.tls = tls;
            Db::open_with(o)
        };
        assert_eq!(single(open(TlsMode::SkipVerify).query("SELECT ?", &[i(5)]).await), i(5));
        assert_eq!(proxy.encrypted(), 1);
        open(TlsMode::Preferred).ping().await.unwrap();
        assert_eq!(proxy.encrypted(), 2);
        open(TlsMode::Off).ping().await.unwrap();
        assert_eq!(proxy.encrypted(), 2);
        // Self-signed, and for another host.
        let err = open(TlsMode::Verify).ping().await.unwrap_err();
        assert!(matches!(&err, DbError::Unavailable(e) if e.contains("certificate")), "{err:?}");
        assert_eq!(proxy.encrypted(), 2);

        // The same against a server without TLS.
        let mut options = t.options.clone();
        let proxy = Proxy::start(&mut options, None).await;
        let open = |tls| {
            let mut o = options.clone();
            o.tls = tls;
            o.max_idle_conns = 0;
            Db::open_with(o)
        };
        let preferred = open(TlsMode::Preferred);
        preferred.ping().await.unwrap();
        preferred.ping().await.unwrap();
        // Only the first connection tries TLS.
        assert_eq!(proxy.connections(), 3);
        let err = open(TlsMode::SkipVerify).ping().await.unwrap_err();
        assert_eq!(err.to_string(), "TLS requested but server does not support TLS");
    })
    .await;
}

/// A certificate issued by a CA of the system is accepted for its host. The
/// system's list is replaced through the environment, hence the subprocess.
#[tokio::test]
async fn tls_verified() {
    if let (Ok(cert), Ok(key)) = (std::env::var("GQLGATE_TLS_CERT"), std::env::var("GQLGATE_TLS_KEY")) {
        let acceptor = acceptor(std::fs::read(cert).unwrap(), std::fs::read(key).unwrap());
        return with_db("", |mut t| async move {
            let proxy = Proxy::start(&mut t.options, Some(acceptor)).await;
            let db = t.open(|o| o.tls = TlsMode::Verify);
            assert_eq!(single(db.query("SELECT ?", &[i(5)]).await), i(5));
            assert_eq!(proxy.encrypted(), 1);
            // Reached under a name the certificate does not cover.
            let err = t.open(|o| (o.tls, o.host) = (TlsMode::Verify, "127.0.0.1".to_owned())).ping().await.unwrap_err();
            assert!(err.to_string().contains("not valid for name"), "{err}");
        })
        .await;
    }
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let dir = std::env::temp_dir().join(format!("gqlgate_ut_tls_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = |name: &str, data: &[u8]| {
        let path = dir.join(name);
        std::fs::write(&path, data).unwrap();
        path
    };
    let status = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args(["tls_verified", "--exact", "--nocapture"])
        .env("SSL_CERT_FILE", file("ca.pem", ck.cert.pem().as_bytes()))
        .env("GQLGATE_TLS_CERT", file("cert.der", ck.cert.der()))
        .env("GQLGATE_TLS_KEY", file("key.der", &ck.signing_key.serialize_der()))
        .status()
        .await
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(status.success());
}

/// Without a runtime a connection can still be dropped.
#[test]
fn outside_a_runtime() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let kept = runtime.block_on(async {
        let mut kept = None;
        with_db("", |t| {
            let kept = &mut kept;
            async move {
                let db = t.open(|_| {});
                db.ping().await.unwrap();
                *kept = Some((db.begin(Isolation::ReadCommitted).await.unwrap(), db));
            }
        })
        .await;
        kept
    });
    drop(runtime);
    drop(kept);
}
