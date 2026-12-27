//! A bounded cache of database lookups with a fixed time to live.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::OnceCell;

/// How many ids a cache holds before the oldest entries make room.
const MAX_ENTRIES: usize = 50_000;

/// Longer times to live are cut to this (30 years), which keeps the clock
/// arithmetic in range.
const MAX_TTL: Duration = Duration::from_secs(30 * 365 * 24 * 60 * 60);

type Lookup<T> = Arc<OnceCell<Result<T, String>>>;

/// Results by id. Concurrent misses of one id share a single lookup; failures
/// are reported to those waiting for it but never kept.
pub(crate) struct LookupCache<T> {
    ttl: Duration,
    capacity: usize,
    state: Mutex<State<T>>,
}

struct State<T> {
    entries: HashMap<Arc<str>, (T, Instant)>,
    /// The entries by insertion and therefore expiry time. An id that expired
    /// and was looked up again before its old position was reached is in here
    /// twice; the times tell which one counts.
    order: VecDeque<(Arc<str>, Instant)>,
    /// The lookups under way.
    pending: HashMap<Arc<str>, Lookup<T>>,
}

impl<T: Clone> LookupCache<T> {
    /// A cache keeping results for `seconds`; with 0 or less every call does
    /// its own lookup, so that changes take effect immediately.
    pub(crate) fn new(seconds: i64) -> Self {
        let ttl = Duration::from_secs(u64::try_from(seconds).unwrap_or(0)).min(MAX_TTL);
        Self::with(ttl, MAX_ENTRIES)
    }

    fn with(ttl: Duration, capacity: usize) -> Self {
        let state = State { entries: HashMap::new(), order: VecDeque::new(), pending: HashMap::new() };
        Self { ttl, capacity, state: Mutex::new(state) }
    }

    /// The cached result for `key`, or that of `lookup`.
    pub(crate) async fn get_or(&self, key: &str, lookup: impl Future<Output = Result<T, String>>) -> Result<T, String> {
        if self.ttl.is_zero() {
            return lookup.await;
        }
        let waiter = {
            let mut state = self.state.lock();
            if let Some((value, expires)) = state.entries.get(key)
                && Instant::now() < *expires
            {
                return Ok(value.clone());
            }
            let key: Arc<str> = key.into();
            let cell = state.pending.entry(key.clone()).or_default().clone();
            Waiter { cache: self, key, cell: Some(cell) }
        };
        let Some(cell) = &waiter.cell else { return lookup.await };
        // When the caller doing the lookup is cancelled, the next one waiting
        // starts its own.
        let result = cell.get_or_init(|| async {
            let result = lookup.await;
            self.finish(&waiter.key, &result);
            result
        });
        result.await.clone()
    }

    fn finish(&self, key: &Arc<str>, result: &Result<T, String>) {
        let mut state = self.state.lock();
        state.pending.remove(key);
        let Ok(value) = result else { return };
        let now = Instant::now();
        while let Some((oldest, expires)) = state.order.front()
            && (*expires <= now || state.order.len() >= self.capacity)
        {
            if state.entries.get(oldest).is_some_and(|(_, e)| e == expires) {
                let oldest = oldest.clone();
                state.entries.remove(&oldest);
            }
            state.order.pop_front();
        }
        let expires = now + self.ttl;
        state.entries.insert(key.clone(), (value.clone(), expires));
        state.order.push_back((key.clone(), expires));
    }
}

/// Drops a pending lookup that all of its callers gave up on.
struct Waiter<'a, T> {
    cache: &'a LookupCache<T>,
    key: Arc<str>,
    cell: Option<Lookup<T>>,
}

impl<T> Drop for Waiter<'_, T> {
    fn drop(&mut self) {
        let mut state = self.cache.state.lock();
        // Under the lock: cells are only cloned and dropped while holding it,
        // so a count of one means that nobody but the map has this one.
        self.cell = None;
        if state.pending.get(&self.key).is_some_and(|cell| Arc::strong_count(cell) == 1) {
            state.pending.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::time::{sleep, timeout};

    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    /// Looks `key` up, counting the lookups that are not answered from the cache.
    async fn get(cache: &LookupCache<String>, key: &str, lookups: &AtomicUsize) -> String {
        let lookup = async {
            let n = lookups.fetch_add(1, Ordering::SeqCst) + 1;
            sleep(Duration::from_millis(5)).await;
            Ok(format!("{key}{n}"))
        };
        cache.get_or(key, lookup).await.unwrap()
    }

    fn sizes(cache: &LookupCache<String>) -> (usize, usize, usize) {
        let state = cache.state.lock();
        (state.entries.len(), state.order.len(), state.pending.len())
    }

    #[tokio::test]
    async fn hits_until_expiry() {
        let n = AtomicUsize::new(0);
        let cache = LookupCache::with(Duration::from_millis(80), 10);
        assert_eq!(get(&cache, "a", &n).await, "a1");
        assert_eq!(get(&cache, "a", &n).await, "a1");
        assert_eq!(get(&cache, "b", &n).await, "b2");
        sleep(Duration::from_millis(100)).await;
        assert_eq!(get(&cache, "a", &n).await, "a3");
        // The expired entries were removed on the way.
        assert_eq!(sizes(&cache), (1, 1, 0));
    }

    #[tokio::test]
    async fn no_ttl_means_no_cache_and_no_sharing() {
        for seconds in [0, -5] {
            let n = AtomicUsize::new(0);
            let cache = LookupCache::new(seconds);
            let (a, b) = tokio::join!(get(&cache, "a", &n), get(&cache, "a", &n));
            assert_ne!(a, b);
            assert_eq!(sizes(&cache), (0, 0, 0));
        }
        assert_eq!(LookupCache::<String>::new(i64::MAX).ttl, MAX_TTL);
    }

    #[tokio::test]
    async fn bounded() {
        let n = AtomicUsize::new(0);
        let cache = LookupCache::with(HOUR, 3);
        for key in ["a", "b", "c", "d", "e"] {
            get(&cache, key, &n).await;
        }
        assert_eq!(sizes(&cache), (3, 3, 0));
        assert_eq!(get(&cache, "c", &n).await, "c3");
        assert_eq!(get(&cache, "a", &n).await, "a6");
    }

    #[tokio::test]
    async fn concurrent_misses_share_one_lookup() {
        let n = AtomicUsize::new(0);
        let cache = LookupCache::with(HOUR, 10);
        let all = futures::future::join_all((0..20).map(|_| get(&cache, "a", &n))).await;
        assert!(all.iter().all(|v| v == "a1"), "{all:?}");
        assert_eq!(sizes(&cache), (1, 1, 0));
    }

    #[tokio::test]
    async fn failures_are_shared_but_not_kept() {
        let cache = LookupCache::<String>::with(HOUR, 10);
        let fail = |text: &'static str| {
            cache.get_or("a", async move {
                sleep(Duration::from_millis(5)).await;
                Err(text.to_owned())
            })
        };
        let (first, second) = tokio::join!(fail("one"), fail("two"));
        assert_eq!((first, second), (Err("one".to_owned()), Err("one".to_owned())));
        assert_eq!(fail("three").await, Err("three".to_owned()));
        assert_eq!(sizes(&cache), (0, 0, 0));
    }

    #[tokio::test]
    async fn an_abandoned_lookup_is_taken_over() {
        let n = AtomicUsize::new(0);
        let cache = LookupCache::with(HOUR, 10);
        let abandoned = timeout(Duration::from_millis(20), cache.get_or("a", pending()));
        let waiting = async {
            sleep(Duration::from_millis(5)).await;
            get(&cache, "a", &n).await
        };
        let (abandoned, value) = tokio::join!(abandoned, waiting);
        assert!(abandoned.is_err());
        assert_eq!(value, "a1");
        // Nothing stays behind when everybody gives up.
        let abandoned = timeout(Duration::from_millis(5), cache.get_or("b", pending())).await;
        assert!(abandoned.is_err());
        assert_eq!(sizes(&cache), (1, 1, 0));
    }
}
