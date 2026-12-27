//! server.subscriptions.max_concurrent_polls: a FIFO counting semaphore
//! whose size may change while it is in use.

use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::oneshot;

/// Reads the current size; 0 or less = unlimited.
type Limit = Box<dyn Fn() -> i64 + Send + Sync>;

/// The size is read whenever slots are granted, so a reload that changes it
/// applies to the next grant. Requests are granted strictly in arrival
/// order: a waiting request is never overtaken by a later one, so a query
/// that needs several slots cannot be starved by a stream of single-slot
/// polls; and a release wakes only the requests it can grant, not every
/// waiter.
pub(crate) struct Limiter {
    limit: Limit,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    used: usize,
    /// Waiting requests, oldest first.
    queue: VecDeque<Waiter>,
    next_id: u64,
}

struct Waiter {
    id: u64,
    slots: usize,
    /// Told how many slots it got.
    granted: oneshot::Sender<usize>,
}

/// Held slots, handed back when dropped.
pub(crate) struct Permit {
    limiter: Arc<Limiter>,
    pub slots: usize,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.limiter.release(self.slots);
    }
}

impl Limiter {
    pub fn new(limit: impl Fn() -> i64 + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self { limit: Box::new(limit), inner: Mutex::default() })
    }

    fn limit(&self) -> Option<usize> {
        usize::try_from((self.limit)()).ok().filter(|n| *n > 0)
    }

    /// Takes `slots` slots, waiting in line until they are granted; dropping
    /// the future leaves the line. The number is capped at the limit, and a
    /// request is granted whenever nothing else holds a slot, so a shrunken
    /// limit never deadlocks.
    pub async fn acquire(self: &Arc<Self>, slots: usize) -> Permit {
        let mut queued = {
            let limit = self.limit();
            let mut inner = self.inner.lock();
            let slots = slots.min(limit.unwrap_or(slots));
            if inner.queue.is_empty() && fits(inner.used, slots, limit) {
                inner.used += slots;
                return Permit { limiter: self.clone(), slots };
            }
            let (granted, receiver) = oneshot::channel();
            let id = inner.next_id;
            inner.next_id += 1;
            inner.queue.push_back(Waiter { id, slots, granted });
            Queued { limiter: self, id, receiver }
        };
        // Only a grant takes a waiter out of the queue while its `Queued`
        // lives, so there always is an answer.
        let slots = (&mut queued.receiver).await.unwrap_or(0);
        Permit { limiter: self.clone(), slots }
    }

    fn release(&self, slots: usize) {
        let limit = self.limit();
        let mut inner = self.inner.lock();
        inner.used -= slots;
        inner.grant(limit);
    }

    #[cfg(test)]
    pub fn queued(&self) -> usize {
        self.inner.lock().queue.len()
    }
}

fn fits(used: usize, slots: usize, limit: Option<usize>) -> bool {
    limit.is_none_or(|max| used == 0 || used + slots <= max)
}

impl Inner {
    /// Grants queued requests in order while the oldest one fits.
    fn grant(&mut self, limit: Option<usize>) {
        while let Some(w) = self.queue.front() {
            // The limit may have shrunk while it waited.
            let slots = w.slots.min(limit.unwrap_or(w.slots));
            if !fits(self.used, slots, limit) {
                return;
            }
            let Some(w) = self.queue.pop_front() else { return };
            self.used += slots;
            if w.granted.send(slots).is_err() {
                self.used -= slots;
            }
        }
    }
}

/// A request waiting in line.
struct Queued<'a> {
    limiter: &'a Limiter,
    id: u64,
    receiver: oneshot::Receiver<usize>,
}

impl Drop for Queued<'_> {
    /// Leaves the line, or hands back slots granted at the last moment.
    fn drop(&mut self) {
        if self.receiver.is_terminated() {
            return; // answered: the slots are the permit's
        }
        let limit = self.limiter.limit();
        let mut inner = self.limiter.inner.lock();
        self.receiver.close();
        match self.receiver.try_recv() {
            Ok(slots) => inner.used -= slots,
            Err(_) => inner.queue.retain(|w| w.id != self.id),
        }
        // The head may have changed, or slots are free: grant whoever fits.
        inner.grant(limit);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
    use std::time::Duration;

    use tokio::time::{sleep, timeout};

    use super::*;

    async fn wait_queued(l: &Limiter, n: usize) {
        timeout(Duration::from_secs(2), async {
            while l.queued() != n {
                sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("queue never reached {n} waiters"));
    }

    fn acquire(l: &Arc<Limiter>, n: usize) -> tokio::task::JoinHandle<Permit> {
        let l = l.clone();
        tokio::spawn(async move { l.acquire(n).await })
    }

    #[tokio::test]
    async fn test_ws_limiter() {
        let limit = Arc::new(AtomicI64::new(2));
        let l = Limiter::new({
            let limit = limit.clone();
            move || limit.load(Relaxed)
        });
        let one = l.acquire(1).await;
        assert_eq!(one.slots, 1);
        // A weight above the limit is capped at it, and waits for the slot
        // held.
        let big = acquire(&l, 5);
        sleep(Duration::from_millis(50)).await;
        assert!(!big.is_finished(), "acquired while a slot is held");
        drop(one);
        let big = big.await.unwrap();
        assert_eq!(big.slots, 2, "capped weight");
        // Waiting ends when the caller gives up.
        assert!(timeout(Duration::from_millis(50), l.acquire(1)).await.is_err(), "acquired over the limit");
        assert_eq!(l.queued(), 0);
        drop(big);
        // <= 0 is unlimited.
        limit.store(0, Relaxed);
        let mut held = Vec::new();
        for _ in 0..10 {
            held.push(timeout(Duration::from_secs(1), l.acquire(1)).await.expect("unlimited"));
        }
        // A limit that shrinks while a request waits caps it too.
        limit.store(5, Relaxed);
        let waiting = acquire(&l, 4);
        wait_queued(&l, 1).await;
        limit.store(1, Relaxed);
        drop(held);
        assert_eq!(waiting.await.unwrap().slots, 1);
        assert_eq!(l.inner.lock().used, 0);
    }

    /// A request for several slots is granted in arrival order: later
    /// single-slot requests queue behind it instead of overtaking it forever.
    #[tokio::test]
    async fn test_ws_limiter_fifo() {
        let l = Limiter::new(|| 5);
        let mut held = Vec::new();
        for _ in 0..5 {
            held.push(l.acquire(1).await);
        }
        let big = acquire(&l, 4);
        wait_queued(&l, 1).await;
        let small: Vec<_> = (0..3).map(|_| acquire(&l, 1)).collect();
        wait_queued(&l, 4).await;
        // Free slots one by one: the big request is granted once 4 are free,
        // before any small one.
        for _ in 0..4 {
            assert!(small.iter().all(|s| !s.is_finished()), "a later request overtook the queue");
            held.pop();
        }
        let big = timeout(Duration::from_secs(2), big).await.expect("starved").unwrap();
        assert_eq!(big.slots, 4);
        sleep(Duration::from_millis(20)).await;
        assert!(small.iter().all(|s| !s.is_finished()), "a later request overtook the queue");
        // Releasing the big one lets the small ones in.
        drop(big);
        for s in small {
            timeout(Duration::from_secs(2), s).await.expect("small requests not granted").unwrap();
        }

        // A waiter that gives up leaves the queue, and the one behind it
        // moves up.
        let l = Limiter::new(|| 2);
        let both = l.acquire(2).await;
        let gone = acquire(&l, 2);
        wait_queued(&l, 1).await;
        let next = acquire(&l, 1);
        wait_queued(&l, 2).await;
        gone.abort();
        wait_queued(&l, 1).await;
        drop(both);
        timeout(Duration::from_secs(2), next).await.expect("the waiter behind must be granted").unwrap();
    }

    /// Slots granted to a request in the moment it gives up are not lost.
    #[tokio::test]
    async fn slots_granted_too_late_are_handed_back() {
        let l = Limiter::new(|| 1);
        let held = l.acquire(1).await;
        let mut waiting = Box::pin(l.acquire(1));
        assert!(futures::poll!(&mut waiting).is_pending());
        drop(held); // grants it, but it never looks again
        assert_eq!(l.inner.lock().used, 1);
        drop(waiting);
        assert_eq!(l.inner.lock().used, 0);
        timeout(Duration::from_secs(1), l.acquire(1)).await.expect("the slot was lost");
    }
}
