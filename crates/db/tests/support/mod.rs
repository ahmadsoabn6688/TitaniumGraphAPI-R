//! Shared by the database tests, which need `GQLGATE_E2E_DSN`
//! (`root@tcp(host:port)/`) and are skipped without it.

// Each test binary uses its own part of this.
#![allow(dead_code)]

pub mod proxy;

use std::future::Future;
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use futures::FutureExt;
use gqlgate_db::{Db, DbError, DbOptions, Rows};
use gqlgate_graphql::value::Value;

/// A database of its own for one test.
#[derive(Clone)]
pub struct TestDb {
    pub options: DbOptions,
    /// A separate pool to look at things from outside.
    pub admin: Db,
}

impl TestDb {
    /// A pool on the test database after adjusting the options.
    pub fn open(&self, adjust: impl FnOnce(&mut DbOptions)) -> Db {
        let mut options = self.options.clone();
        adjust(&mut options);
        Db::open_with(options)
    }

    /// The connections in use on the test database, with their statements.
    pub async fn processes(&self) -> Vec<(i64, String)> {
        let rows = self
            .admin
            .query(
                "SELECT id, IFNULL(info, '') FROM information_schema.processlist WHERE db = ? AND id <> CONNECTION_ID()",
                &[Value::str(self.options.schema.as_str())],
            )
            .await
            .unwrap();
        rows.rows.iter().map(|r| (int(&r[0]), r[1].as_str().unwrap().to_owned())).collect()
    }

    pub async fn kill(&self, id: i64) {
        self.admin.exec(&format!("KILL {id}"), &[]).await.unwrap();
        eventually("the killed connection to go", async || !self.processes().await.iter().any(|(p, _)| *p == id)).await;
    }
}

/// Runs `test` with a new database, which is dropped afterwards in any case.
pub async fn with_db<F: Future<Output = ()>>(params: &str, test: impl FnOnce(TestDb) -> F) {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let Ok(dsn) = std::env::var("GQLGATE_E2E_DSN") else {
        eprintln!("GQLGATE_E2E_DSN not set; skipping");
        return;
    };
    let admin = Db::open_with(DbOptions::from_dsn(&dsn).unwrap());
    let name = format!("gqlgate_ut_db_{}_{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
    admin.exec(&format!("CREATE DATABASE {name}"), &[]).await.unwrap();
    let separator = if dsn.contains('?') { '&' } else { '?' };
    let mut options = DbOptions::from_dsn(&format!("{dsn}{separator}{params}")).unwrap();
    options.schema = name.clone();
    let outcome = AssertUnwindSafe(test(TestDb { options, admin: admin.clone() })).catch_unwind().await;
    admin.exec(&format!("DROP DATABASE {name}"), &[]).await.unwrap();
    admin.close().await;
    if let Err(panic) = outcome {
        resume_unwind(panic);
    }
}

pub fn int(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("not an integer: {v:?}"))
}

/// The only value of the only row.
pub fn single(rows: Result<Rows, DbError>) -> Value {
    let rows = rows.unwrap().rows;
    assert_eq!((rows.len(), rows.first().map(Vec::len)), (1, Some(1)), "{rows:?}");
    rows[0][0].clone()
}

pub async fn connection_id(db: &Db) -> i64 {
    int(&single(db.query("SELECT CONNECTION_ID()", &[]).await))
}

/// Polls until `check` holds.
pub async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    let start = Instant::now();
    while !check().await {
        assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
