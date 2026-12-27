//! The connection pool, with database/sql's rules: a hard cap with fair
//! waiting, a bounded number of idle connections reused last in first out,
//! and a maximum lifetime.
//!
//! The cap holds at every moment, also for the server: whoever closes a
//! connection has a slot until it is closed, and whoever opens one first uses
//! up or closes what is idle.
//!
//! A connection goes back to the pool without a COM_RESET_CONNECTION round
//! trip, and keeps its prepared statements. That is safe because nothing a
//! statement does outlives it here: a transaction's isolation level is set
//! for that transaction only, a transaction owns its connection until COMMIT
//! or ROLLBACK succeeded, and a connection that was interrupted, broke, or
//! was left inside a transaction by a plain BEGIN is closed instead.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};

use crate::DbError;
use crate::conn::{Conn, OpenCount, Session};
use crate::options::DbOptions;

/// A connection idle for longer is pinged before use, so that a statement is
/// not sent into a connection the server has closed meanwhile. Under load
/// connections are never idle this long and nothing is pinged.
const TRUST_IDLE: Duration = Duration::from_millis(100);

/// A snapshot of the pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// The cap; 0 = unlimited.
    pub max_open: usize,
    pub open: usize,
    pub in_use: usize,
    pub idle: usize,
    /// How many callers had to wait for a connection so far.
    pub wait_count: u64,
    pub wait_duration: Duration,
}

pub(crate) struct Pool {
    session: Arc<Session>,
    slots: Arc<Semaphore>,
    open: Arc<AtomicUsize>,
    state: Mutex<State>,
    wait_count: AtomicU64,
    wait_micros: AtomicU64,
}

#[derive(Default)]
struct State {
    /// The most recently used is last.
    idle: Vec<Idle>,
    closed: bool,
    /// A task is closing idle connections that reach their lifetime.
    reaping: bool,
    /// When a connection was last found broken: idle ones that were returned
    /// before are pinged first, as the server may have gone away.
    suspect: Option<Instant>,
}

struct Idle {
    conn: Conn,
    since: Instant,
}

impl Pool {
    pub(crate) fn new(options: DbOptions) -> Arc<Self> {
        let slots = match options.max_open_conns {
            0 => Semaphore::MAX_PERMITS,
            n => n.min(Semaphore::MAX_PERMITS),
        };
        Arc::new(Pool {
            session: Arc::new(Session::new(options)),
            slots: Arc::new(Semaphore::new(slots)),
            open: Arc::default(),
            state: Mutex::default(),
            wait_count: AtomicU64::new(0),
            wait_micros: AtomicU64::new(0),
        })
    }

    /// Checks out a connection, waiting for a slot if necessary. With `fresh`
    /// a new one takes the place of an idle one.
    pub(crate) async fn get(self: &Arc<Self>, fresh: bool) -> Result<Lease, DbError> {
        let slot = match self.slots.clone().try_acquire_owned() {
            Ok(slot) => slot,
            Err(TryAcquireError::Closed) => return Err(DbError::closed()),
            Err(TryAcquireError::NoPermits) => {
                let start = Instant::now();
                self.wait_count.fetch_add(1, Ordering::Relaxed);
                let slot = self.slots.clone().acquire_owned().await.map_err(|_| DbError::closed())?;
                let waited = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
                self.wait_micros.fetch_add(waited, Ordering::Relaxed);
                slot
            }
        };
        while let Some((mut conn, trusted)) = self.pop_idle() {
            if fresh || conn.created.elapsed() >= self.session.options.max_lifetime {
                conn.close().await;
                if fresh {
                    break;
                }
                continue;
            }
            if trusted || conn.ping().await.is_ok() {
                return Ok(self.lease(conn, true, slot));
            }
            self.suspect();
        }
        let conn = Conn::connect(self.session.clone(), OpenCount::new(&self.open)).await?;
        Ok(self.lease(conn, false, slot))
    }

    fn lease(self: &Arc<Self>, conn: Conn, reused: bool, slot: OwnedSemaphorePermit) -> Lease {
        Lease { conn: Some(conn), reused, clean: false, pool: self.clone(), slot: Some(slot) }
    }

    /// The next idle connection, and whether it can be assumed alive.
    fn pop_idle(&self) -> Option<(Conn, bool)> {
        let mut state = self.state.lock();
        let Idle { conn, since } = state.idle.pop()?;
        let trusted = !self.session.options.check_liveness
            || (since.elapsed() < TRUST_IDLE && state.suspect.is_none_or(|broke| broke < since));
        Some((conn, trusted))
    }

    /// Notes that a connection broke.
    pub(crate) fn suspect(&self) {
        self.state.lock().suspect = Some(Instant::now());
    }

    /// Takes a connection back; the slot is freed once it is idle or closed.
    fn put(self: &Arc<Self>, conn: Conn, slot: Option<OwnedSemaphorePermit>) {
        let options = &self.session.options;
        // The cap also limits the idle ones, as every one of them held a slot.
        if conn.created.elapsed() < options.max_lifetime && conn.is_reusable() {
            let mut state = self.state.lock();
            if !state.closed && state.idle.len() < options.max_idle_conns {
                state.idle.push(Idle { conn, since: Instant::now() });
                if !state.reaping
                    && let Ok(runtime) = Handle::try_current()
                {
                    state.reaping = true;
                    runtime.spawn(reap(Arc::downgrade(self), options.max_lifetime));
                }
                return;
            }
        }
        // In the background; without a runtime it is just cut.
        if let Ok(runtime) = Handle::try_current() {
            runtime.spawn(async move {
                conn.close().await;
                drop(slot);
            });
        }
    }

    pub(crate) async fn close(&self) {
        self.slots.close();
        let idle = {
            let mut state = self.state.lock();
            state.closed = true;
            std::mem::take(&mut state.idle)
        };
        futures::future::join_all(idle.into_iter().map(|i| i.conn.close())).await;
    }

    pub(crate) fn stats(&self) -> Stats {
        let idle = self.state.lock().idle.len();
        let open = self.open.load(Ordering::Relaxed);
        Stats {
            max_open: self.session.options.max_open_conns,
            open,
            in_use: open.saturating_sub(idle),
            idle,
            wait_count: self.wait_count.load(Ordering::Relaxed),
            wait_duration: Duration::from_micros(self.wait_micros.load(Ordering::Relaxed)),
        }
    }
}

/// Closes idle connections as they reach their lifetime, until none is left
/// or the pool is gone.
async fn reap(pool: Weak<Pool>, max_lifetime: Duration) {
    loop {
        let (next, slots) = {
            let Some(pool) = pool.upgrade() else { return };
            let mut state = pool.state.lock();
            let next = state.idle.iter().map(|i| i.conn.created + max_lifetime).min();
            state.reaping = next.is_some();
            let Some(next) = next else { return };
            (next, pool.slots.clone())
        };
        tokio::time::sleep_until(next.into()).await;
        // One at a time, as each needs a slot.
        let Ok(_slot) = slots.acquire_owned().await else { return };
        let expired = {
            let Some(pool) = pool.upgrade() else { return };
            let mut state = pool.state.lock();
            let at = state.idle.iter().position(|i| i.conn.created.elapsed() >= max_lifetime);
            at.map(|at| state.idle.remove(at))
        };
        if let Some(idle) = expired {
            idle.conn.close().await;
        }
    }
}

/// A checked out connection and its slot. Unless marked clean it is cut when
/// dropped, which is what happens to it when a caller stops waiting.
pub(crate) struct Lease {
    conn: Option<Conn>,
    /// It had been idle in the pool.
    pub(crate) reused: bool,
    clean: bool,
    pool: Arc<Pool>,
    /// Freed after the connection is back or gone (see `drop`).
    slot: Option<OwnedSemaphorePermit>,
}

impl Lease {
    pub(crate) fn conn(&mut self) -> Result<&mut Conn, DbError> {
        self.conn.as_mut().ok_or_else(DbError::invalid_connection)
    }

    /// Returns the connection to the pool for the next caller.
    pub(crate) fn release(mut self) {
        self.clean = true;
    }

    /// Cuts the connection, which turned out broken.
    pub(crate) fn discard(self) {
        self.pool.suspect();
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take()
            && self.clean
        {
            self.pool.put(conn, self.slot.take());
        }
    }
}
