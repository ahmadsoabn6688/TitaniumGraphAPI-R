//! One server session: connecting, running statements, and its cache of
//! prepared statements.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures::FutureExt;
use gqlgate_graphql::value::Value;
use mysql_async::consts::StatusFlags;
use mysql_async::prelude::{Protocol, Queryable};
use mysql_async::{Column, DriverError, Error as MyError, Opts, Params, QueryResult, Statement};
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::time::timeout;

use crate::decode::Shape;
use crate::encode::{encode, guard_names, maybe_multiple};
use crate::error::{connect_error, packet_too_large, statement_error};
use crate::options::{DbOptions, TlsMode};
use crate::{DbError, Rows};

/// Longer texts (bulk inserts, big IN lists) rarely repeat; caching them
/// would only push out the statements that do.
const MAX_CACHED_SQL: usize = 16 << 10;

/// The server-wide limit on prepared statements is reached.
const TOO_MANY_STATEMENTS: u16 = 1461;
/// The server no longer accepts a statement prepared earlier: it is unknown,
/// must be prepared again, or the schema changed under it.
const STALE_STATEMENT: [u16; 3] = [1243, 1615, 8113];

/// How long stopping abandoned statements may take before it is given up.
const STOP_LIMIT: Duration = Duration::from_secs(5);

/// What every connection of a pool shares.
pub(crate) struct Session {
    pub(crate) options: DbOptions,
    opts: Opts,
    /// The options without TLS, for `tls=preferred`.
    plain: Option<Opts>,
    server_lacks_tls: AtomicBool,
    /// Statements to keep prepared per connection; lowered when the server
    /// runs out of them.
    statement_limit: AtomicUsize,
    abandoned: Mutex<Abandoned>,
}

/// Server sessions whose statement nobody waits for any more.
#[derive(Default)]
struct Abandoned {
    ids: Vec<u64>,
    /// A task is working on them.
    stopping: bool,
}

impl Session {
    pub(crate) fn new(options: DbOptions) -> Self {
        Session {
            opts: options.driver_opts(false),
            plain: (options.tls == TlsMode::Preferred).then(|| options.driver_opts(true)),
            server_lacks_tls: AtomicBool::new(false),
            statement_limit: AtomicUsize::new(options.statement_cache),
            abandoned: Mutex::default(),
            options,
        }
    }

    async fn dial(&self) -> Result<mysql_async::Conn, MyError> {
        let Some(plain) = &self.plain else { return mysql_async::Conn::new(self.opts.clone()).await };
        if !self.server_lacks_tls.load(Ordering::Relaxed) {
            match mysql_async::Conn::new(self.opts.clone()).await {
                Err(MyError::Driver(DriverError::NoClientSslFlagFromServer)) => {
                    self.server_lacks_tls.store(true, Ordering::Relaxed);
                }
                done => return done,
            }
        }
        mysql_async::Conn::new(plain.clone()).await
    }

    /// Stops the statement of a session whose connection was cut. TiDB does
    /// not notice a closed connection while it executes, and would run the
    /// statement (and hold its transaction's locks) to the end.
    fn stop(self: &Arc<Self>, id: u64) {
        let Ok(runtime) = Handle::try_current() else { return };
        let mut abandoned = self.abandoned.lock();
        abandoned.ids.push(id);
        if !abandoned.stopping {
            abandoned.stopping = true;
            runtime.spawn(self.clone().stop_abandoned());
        }
    }

    /// Works off the queue on one connection outside the pool, whose slots
    /// may all be taken.
    async fn stop_abandoned(self: Arc<Self>) {
        let mut conn = None;
        loop {
            let ids = {
                let mut abandoned = self.abandoned.lock();
                abandoned.stopping = !abandoned.ids.is_empty();
                std::mem::take(&mut abandoned.ids)
            };
            if ids.is_empty() {
                break;
            }
            let work = async {
                let raw = match &mut conn {
                    Some(raw) => raw,
                    None => conn.insert(self.dial().await?),
                };
                for id in ids {
                    match raw.query_drop(format!("KILL QUERY {id}")).await {
                        // It ended by itself, or may not be stopped.
                        Err(MyError::Server(e)) => tracing::debug!(id, error = %e, "statement not stopped"),
                        done => done?,
                    }
                }
                Ok::<_, MyError>(())
            };
            let failed = match timeout(STOP_LIMIT, work).await {
                Ok(Ok(())) => continue,
                Ok(Err(e)) => e.to_string(),
                Err(_) => "timed out".to_owned(),
            };
            tracing::debug!(error = failed, "cannot stop abandoned statements");
            conn = None;
        }
        if let Some(raw) = conn {
            let _ = timeout(STOP_LIMIT, raw.disconnect()).await;
        }
    }
}

/// A failed statement, and what that means for its connection.
pub(crate) struct Failure {
    pub(crate) error: DbError,
    /// The connection is unusable.
    pub(crate) broken: bool,
    /// The connection broke before the statement was sent, so it certainly
    /// was not executed.
    pub(crate) unsent: bool,
    /// Nobody waited for the server's answer.
    timed_out: bool,
}

impl Failure {
    fn new(error: DbError, broken: bool) -> Self {
        Failure { error, broken, unsent: false, timed_out: false }
    }

    fn timed_out() -> Self {
        Failure { timed_out: true, ..Failure::new(DbError::invalid_connection(), true) }
    }
}

impl From<MyError> for Failure {
    /// After a server error the session goes on; anything else ends it.
    fn from(err: MyError) -> Self {
        let broken = !matches!(err, MyError::Server(_));
        Failure::new(statement_error(err), broken)
    }
}

pub(crate) struct Output {
    pub(crate) rows: Rows,
    pub(crate) affected: u64,
    pub(crate) last_insert_id: u64,
}

struct Prepared {
    statement: Statement,
    last_used: u64,
    /// The decoding of the last result, reused while its columns stay equal.
    shape: Option<(Arc<[Column]>, Arc<Shape>)>,
}

/// Counts an open connection for as long as it lives.
pub(crate) struct OpenCount(Arc<AtomicUsize>);

impl OpenCount {
    pub(crate) fn new(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        OpenCount(counter.clone())
    }
}

impl Drop for OpenCount {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) struct Conn {
    /// Always present until the connection is closed or dropped.
    raw: Option<mysql_async::Conn>,
    /// The server's id of the session.
    id: u64,
    /// The server may still be executing a statement.
    running: bool,
    session: Arc<Session>,
    prepared: HashMap<Arc<str>, Prepared>,
    clock: u64,
    pub(crate) created: Instant,
    _open: OpenCount,
}

impl Conn {
    pub(crate) async fn connect(session: Arc<Session>, open: OpenCount) -> Result<Self, DbError> {
        let addr = session.options.address();
        let establish = async {
            let mut raw = session.dial().await.map_err(|e| connect_error(&addr, e))?;
            let (names, vars) = session.options.session_setup();
            let mut outcome = Ok(());
            for sql in names {
                outcome = raw.query_drop(sql).await;
                // The charset may not exist: try the next one.
                if !matches!(outcome, Err(MyError::Server(_))) {
                    break;
                }
            }
            outcome.map_err(statement_error)?;
            if let Some(sql) = vars {
                raw.query_drop(sql).await.map_err(statement_error)?;
            }
            // Not the driver's `raw.id()`: that one is cut to 32 bits, and is
            // a proxy's own number when there is one in between.
            let id = match session.options.stop_abandoned {
                true => raw.query_first("SELECT CONNECTION_ID()").await.map_err(statement_error)?,
                false => None,
            };
            Ok((raw, id.unwrap_or(0)))
        };
        let (raw, id) = match session.options.connect_timeout {
            Some(limit) => timeout(limit, establish)
                .await
                .unwrap_or_else(|_| Err(DbError::Unavailable(format!("dial tcp {addr}: i/o timeout"))))?,
            None => establish.await?,
        };
        Ok(Conn {
            raw: Some(raw),
            id,
            running: false,
            session,
            prepared: HashMap::new(),
            clock: 0,
            created: Instant::now(),
            _open: open,
        })
    }

    fn raw(&mut self) -> Result<&mut mysql_async::Conn, Failure> {
        self.raw.as_mut().ok_or_else(|| Failure::new(DbError::invalid_connection(), true))
    }

    pub(crate) async fn ping(&mut self) -> Result<(), Failure> {
        let limit = self.session.options.read_timeout;
        let ping = self.raw()?.ping();
        bounded(limit, ping).await
    }

    /// Closes the session in an orderly way.
    pub(crate) async fn close(mut self) {
        if let Some(raw) = self.raw.take() {
            // The socket is closed either way.
            let _ = timeout(Duration::from_secs(2), raw.disconnect()).await;
        }
    }

    /// Whether the next caller may get this connection: it is alive, and no
    /// statement left a transaction open (someone ran a plain BEGIN).
    pub(crate) fn is_reusable(&self) -> bool {
        let stray = StatusFlags::SERVER_STATUS_IN_TRANS | StatusFlags::SERVER_STATUS_AUTOCOMMIT;
        self.raw.as_ref().is_some_and(|raw| {
            !raw.is_disconnected() && !raw.last_ok_packet().is_some_and(|ok| ok.status_flags().contains(stray))
        })
    }

    /// Runs trusted SQL without arguments or results; several statements may
    /// be sent at once.
    pub(crate) async fn command(&mut self, sql: &str) -> Result<(), Failure> {
        let limit = send_limit(&self.session.options);
        self.running = true;
        let outcome = bounded(limit, self.raw()?.query_drop(sql)).await;
        self.running = matches!(&outcome, Err(f) if f.timed_out);
        outcome
    }

    /// Runs one statement: as text without arguments, else prepared.
    pub(crate) async fn run(&mut self, sql: &str, args: &[Value]) -> Result<Output, Failure> {
        // Stays set when this future is dropped half way.
        self.running = true;
        let outcome = self.run_statement(sql, args).await;
        self.running = matches!(&outcome, Err(f) if f.timed_out);
        outcome
    }

    async fn run_statement(&mut self, sql: &str, args: &[Value]) -> Result<Output, Failure> {
        let session = self.session.clone();
        let options = &session.options;
        if options.max_allowed_packet > 0 && sql.len() >= options.max_allowed_packet {
            return Err(Failure::new(packet_too_large(), false));
        }
        // The driver always lets the server accept several statements in one
        // text. Preparing refuses that, as the Go driver's default does.
        if args.is_empty() && (options.multi_statements || !maybe_multiple(sql)) {
            let limit = send_limit(options);
            let result = bounded(limit, self.raw()?.query_iter(sql)).await?;
            return read(result, options, &mut None).await;
        }

        let mut may_prepare_again = true;
        loop {
            let values = encode(args, options.loc, options.time_truncate).map_err(|e| Failure::new(e, false))?;
            let (mut prepared, reused) = self.prepare(sql).await?;
            let wanted = usize::from(prepared.statement.num_params());
            let outcome = if wanted == args.len() {
                self.execute(&mut prepared, values).await
            } else {
                Err(Failure::new(
                    DbError::Other(format!("sql: expected {wanted} arguments, got {}", args.len())),
                    false,
                ))
            };
            match &outcome {
                Err(f) if f.broken => return outcome,
                Err(Failure { error: DbError::Server { code, .. }, .. })
                    if reused && may_prepare_again && STALE_STATEMENT.contains(code) =>
                {
                    self.raw()?.close(prepared.statement).await?;
                    may_prepare_again = false;
                }
                _ => {
                    // The outcome stands even if the connection breaks now;
                    // the pool will not take it back.
                    let _ = self.keep(sql, prepared).await;
                    return outcome;
                }
            }
        }
    }

    async fn execute(&mut self, prepared: &mut Prepared, values: Vec<mysql_async::Value>) -> Result<Output, Failure> {
        let session = self.session.clone();
        let run = self.raw()?.exec_iter(prepared.statement.clone(), Params::Positional(values));
        let result = bounded(send_limit(&session.options), run).await?;
        read(result, &session.options, &mut prepared.shape).await
    }

    /// Takes the statement out of the cache (true) or prepares it.
    async fn prepare(&mut self, sql: &str) -> Result<(Prepared, bool), Failure> {
        if let Some(prepared) = self.prepared.remove(sql) {
            return Ok((prepared, true));
        }
        let limit = send_limit(&self.session.options);
        let text = guard_names(sql);
        let mut outcome = bounded(limit, self.raw()?.prep(&*text)).await;
        if let Err(Failure { error, .. }) = &outcome
            && error.code() == Some(TOO_MANY_STATEMENTS)
            && !self.prepared.is_empty()
        {
            // The limit covers all sessions of the server, so keep fewer
            // everywhere from now on and give back what this one holds.
            let keep = self.session.statement_limit.load(Ordering::Relaxed) / 2;
            self.session.statement_limit.store(keep, Ordering::Relaxed);
            tracing::warn!(keep, "the database is out of prepared statements (max_prepared_stmt_count); caching fewer");
            self.forget_statements().await?;
            outcome = bounded(limit, self.raw()?.prep(&*text)).await;
        }
        match outcome {
            Ok(statement) => Ok((Prepared { statement, last_used: 0, shape: None }, false)),
            Err(f) => Err(Failure { unsent: f.broken, ..f }),
        }
    }

    /// Puts a statement (back) into the cache, closing what no longer fits.
    async fn keep(&mut self, sql: &str, mut prepared: Prepared) -> Result<(), Failure> {
        let limit = self.session.statement_limit.load(Ordering::Relaxed);
        if limit == 0 || sql.len() > MAX_CACHED_SQL {
            return Ok(self.raw()?.close(prepared.statement).await?);
        }
        while self.prepared.len() >= limit {
            let oldest = self.prepared.iter().min_by_key(|(_, p)| p.last_used).map(|(sql, _)| sql.clone());
            let Some(evicted) = oldest.and_then(|sql| self.prepared.remove(&sql)) else { break };
            self.raw()?.close(evicted.statement).await?;
        }
        self.clock += 1;
        prepared.last_used = self.clock;
        self.prepared.insert(sql.into(), prepared);
        Ok(())
    }

    async fn forget_statements(&mut self) -> Result<(), Failure> {
        for (_, prepared) in std::mem::take(&mut self.prepared) {
            self.raw()?.close(prepared.statement).await?;
        }
        Ok(())
    }
}

impl Drop for Conn {
    /// Dropping a connection cuts it at once, whatever it is doing. The
    /// server stops the statement and rolls back.
    fn drop(&mut self) {
        let Some(mut raw) = self.raw.take() else { return };
        // Left alone, the driver would first read a pending result to its
        // end in the background. It only closes the socket right away when a
        // command was interrupted, so interrupt one.
        if !raw.is_disconnected() {
            let _ = raw.ping().now_or_never();
        }
        drop(raw);
        if self.running && self.id != 0 {
            self.session.stop(self.id);
        }
    }
}

/// The wait allowed for sending a statement and its first response.
fn send_limit(options: &DbOptions) -> Option<Duration> {
    options.read_timeout.map(|read| read + options.write_timeout.unwrap_or_default())
}

async fn bounded<T>(limit: Option<Duration>, work: impl Future<Output = Result<T, MyError>>) -> Result<T, Failure> {
    match limit {
        Some(limit) => Ok(timeout(limit, work).await.map_err(|_| Failure::timed_out())??),
        None => Ok(work.await?),
    }
}

/// Reads the first result set; any further ones are discarded.
async fn read<P: Protocol>(
    mut result: QueryResult<'_, 'static, P>,
    options: &DbOptions,
    cache: &mut Option<(Arc<[Column]>, Arc<Shape>)>,
) -> Result<Output, Failure> {
    let columns = result.columns().unwrap_or_default();
    let mut output = Output { rows: Rows::default(), affected: 0, last_insert_id: 0 };
    if columns.is_empty() {
        output.affected = result.affected_rows();
        output.last_insert_id = result.last_insert_id().unwrap_or(0);
    } else {
        let shape = match cache {
            Some((known, shape)) if **known == *columns => shape.clone(),
            _ => {
                let shape = Arc::new(Shape::new(&columns, options.columns_with_alias, options.loc));
                *cache = Some((columns, shape.clone()));
                shape
            }
        };
        output.rows.columns = shape.metas.clone();
        while let Some(row) = bounded(options.read_timeout, result.next()).await? {
            // Rows are still pending on a decoding error: give up on it all.
            output.rows.rows.push(shape.decode(row).map_err(|e| Failure::new(e, true))?);
        }
    }
    bounded(options.read_timeout, result.drop_result()).await?;
    Ok(output)
}
