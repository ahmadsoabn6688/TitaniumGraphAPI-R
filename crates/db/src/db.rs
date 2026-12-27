use std::sync::Arc;
use std::time::Duration;

use gqlgate_graphql::value::Value;
use tokio::runtime::Handle;
use tokio::sync::Mutex;
use tokio::time::timeout;

use crate::conn::{Failure, Output};
use crate::decode::ColumnMeta;
use crate::options::DbOptions;
use crate::pool::{Lease, Pool};
use crate::{DbError, Stats};

/// How often a call moves on to another pooled connection when the one it
/// got turns out dead, before it insists on a new one.
const REUSE_ATTEMPTS: usize = 2;

/// The rows of a query.
#[derive(Clone, Debug, Default)]
pub struct Rows {
    pub columns: Arc<Vec<ColumnMeta>>,
    /// One value per column in each row.
    pub rows: Vec<Vec<Value>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecResult {
    /// Rows inserted, deleted, or matched by an UPDATE (changed or not).
    pub affected: u64,
    /// The first generated AUTO_INCREMENT value; 0 = none.
    pub last_insert_id: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Isolation {
    /// The server's default.
    #[default]
    Default,
    ReadCommitted,
    RepeatableRead,
}

impl From<Output> for ExecResult {
    fn from(o: Output) -> Self {
        ExecResult { affected: o.affected, last_insert_id: o.last_insert_id }
    }
}

/// The database: a cheaply cloned handle on a connection pool.
#[derive(Clone)]
pub struct Db {
    pool: Arc<Pool>,
}

impl Db {
    /// Prepares the pool; connections are opened on demand.
    pub fn open(cfg: &gqlgate_config::Database) -> Result<Db, DbError> {
        Ok(Db::open_with(DbOptions::try_from(cfg)?))
    }

    pub fn open_with(options: DbOptions) -> Db {
        Db { pool: Pool::new(options) }
    }

    /// Verifies that the database can be reached.
    pub async fn ping(&self) -> Result<(), DbError> {
        for attempt in 0.. {
            let mut lease = self.pool.get(attempt >= REUSE_ATTEMPTS).await?;
            match lease.conn()?.ping().await {
                Ok(()) => {
                    lease.release();
                    break;
                }
                Err(f) => {
                    let retry = lease.reused;
                    lease.discard();
                    if !retry {
                        return Err(f.error);
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn query(&self, sql: &str, args: &[Value]) -> Result<Rows, DbError> {
        Ok(self.run(sql, args).await?.rows)
    }

    pub async fn exec(&self, sql: &str, args: &[Value]) -> Result<ExecResult, DbError> {
        Ok(self.run(sql, args).await?.into())
    }

    async fn run(&self, sql: &str, args: &[Value]) -> Result<Output, DbError> {
        let mut attempt = 0;
        loop {
            let mut lease = self.pool.get(attempt >= REUSE_ATTEMPTS).await?;
            match lease.conn()?.run(sql, args).await {
                Ok(output) => {
                    lease.release();
                    return Ok(output);
                }
                Err(Failure { error, broken: false, .. }) => {
                    lease.release();
                    return Err(error);
                }
                Err(Failure { error, unsent, .. }) => {
                    let retry = lease.reused && unsent;
                    lease.discard();
                    if !retry {
                        return Err(error);
                    }
                }
            }
            attempt += 1;
        }
    }

    /// Starts a transaction. The isolation level applies to it alone.
    pub async fn begin(&self, iso: Isolation) -> Result<Tx, DbError> {
        // Sent together to save a round trip. SET TRANSACTION without SESSION
        // covers only the next transaction, which START makes this one.
        let sql = match iso {
            Isolation::Default => "START TRANSACTION",
            Isolation::ReadCommitted => "SET TRANSACTION ISOLATION LEVEL READ COMMITTED; START TRANSACTION",
            Isolation::RepeatableRead => "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ; START TRANSACTION",
        };
        let mut attempt = 0;
        loop {
            let mut lease = self.pool.get(attempt >= REUSE_ATTEMPTS).await?;
            match lease.conn()?.command(sql).await {
                Ok(()) => return Ok(Tx { lease: Mutex::new(Some(lease)) }),
                Err(f) => {
                    // Starting over is harmless whether or not it was
                    // executed. After a server error the isolation level may
                    // be left set, so the connection goes too.
                    let retry = lease.reused && f.broken;
                    if f.broken {
                        lease.discard();
                    }
                    if !retry {
                        return Err(f.error);
                    }
                }
            }
            attempt += 1;
        }
    }

    /// Closes the pool: idle connections now, others when they are done.
    /// Further calls fail.
    pub async fn close(&self) {
        self.pool.close().await;
    }

    pub fn stats(&self) -> Stats {
        self.pool.stats()
    }
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db").field("stats", &self.stats()).finish_non_exhaustive()
    }
}

/// A transaction on its own connection. Statements run one at a time.
/// Dropping it without a commit rolls it back.
pub struct Tx {
    /// Taken while a statement runs, so an interrupted statement drops the
    /// connection; none is left once it broke.
    lease: Mutex<Option<Lease>>,
}

impl Tx {
    pub async fn query(&self, sql: &str, args: &[Value]) -> Result<Rows, DbError> {
        Ok(self.run(sql, args).await?.rows)
    }

    pub async fn exec(&self, sql: &str, args: &[Value]) -> Result<ExecResult, DbError> {
        Ok(self.run(sql, args).await?.into())
    }

    async fn run(&self, sql: &str, args: &[Value]) -> Result<Output, DbError> {
        let mut slot = self.lease.lock().await;
        let mut lease = slot.take().ok_or_else(DbError::tx_done)?;
        match lease.conn()?.run(sql, args).await {
            Ok(output) => {
                *slot = Some(lease);
                Ok(output)
            }
            Err(Failure { error, broken: false, .. }) => {
                *slot = Some(lease);
                Err(error)
            }
            Err(f) => {
                lease.discard();
                Err(f.error)
            }
        }
    }

    pub async fn commit(self) -> Result<(), DbError> {
        self.finish("COMMIT").await
    }

    pub async fn rollback(self) -> Result<(), DbError> {
        self.finish("ROLLBACK").await
    }

    async fn finish(mut self, sql: &str) -> Result<(), DbError> {
        let mut lease = self.lease.get_mut().take().ok_or_else(DbError::tx_done)?;
        match lease.conn()?.command(sql).await {
            Ok(()) => {
                lease.release();
                Ok(())
            }
            Err(f) if f.broken => {
                lease.discard();
                Err(f.error)
            }
            Err(f) => {
                // A failed COMMIT normally ends the transaction; make sure
                // before anyone else gets the connection.
                roll_back_later(lease);
                Err(f.error)
            }
        }
    }
}

impl Drop for Tx {
    fn drop(&mut self) {
        if let Some(lease) = self.lease.get_mut().take() {
            roll_back_later(lease);
        }
    }
}

/// Rolls back in the background and returns the connection to the pool. If
/// that is not possible the connection is cut, which rolls back as well.
fn roll_back_later(mut lease: Lease) {
    let Ok(runtime) = Handle::try_current() else { return };
    runtime.spawn(async move {
        let Ok(conn) = lease.conn() else { return };
        if let Ok(Ok(())) = timeout(Duration::from_secs(5), conn.command("ROLLBACK")).await {
            lease.release();
        }
    });
}

/// Either a pool or a transaction: what a statement runs on.
#[derive(Clone, Copy)]
pub enum Queryer<'a> {
    Db(&'a Db),
    Tx(&'a Tx),
}

impl Queryer<'_> {
    pub async fn query(&self, sql: &str, args: &[Value]) -> Result<Rows, DbError> {
        match self {
            Queryer::Db(db) => db.query(sql, args).await,
            Queryer::Tx(tx) => tx.query(sql, args).await,
        }
    }

    pub async fn exec(&self, sql: &str, args: &[Value]) -> Result<ExecResult, DbError> {
        match self {
            Queryer::Db(db) => db.exec(sql, args).await,
            Queryer::Tx(tx) => tx.exec(sql, args).await,
        }
    }
}

impl<'a> From<&'a Db> for Queryer<'a> {
    fn from(db: &'a Db) -> Self {
        Queryer::Db(db)
    }
}

impl<'a> From<&'a Tx> for Queryer<'a> {
    fn from(tx: &'a Tx) -> Self {
        Queryer::Tx(tx)
    }
}
