//! Short-lived cache of `/graph` answers (Task 19b ruling 2, review I1).
//!
//! A 7-day graph reads ~4.5 M hour-rollup rows: ~0.8 s of SQL on the
//! load-test store, about 0.9–1.2 s per request. The web refreshes every
//! 30 s (`REFRESH_MS`) with a window recomputed from "now", so the key must
//! not move at every tick. [`round_window`] widens the window to the grain
//! the query reads anyway, and also applies it to the query, so a key
//! always names one answer:
//! - windows up to 2 days (minute rollups): whole minutes, cached 30 s;
//! - longer windows (hour rollups): whole hours, cached 5 min, so a 7-day
//!   graph kept open is computed about once per 5 min instead of at every
//!   refresh.
//!
//! The key also holds dataset, filters, node limit and edge cap. A graph
//! can thus be up to TTL + one grain step behind live data. What this does
//! not fix: a first load, and the refresh after each expiry, still run the
//! full query (7 days: ~0.9–1.2 s on the load-test store, a known miss).
//!
//! Deleting a dataset clears the cache and bumps its generation: a query
//! that started before the delete does not put its answer back. Concurrent
//! misses on one key share one query ([`GraphCache::flight`]); the requests
//! waiting for another one's query are bounded ([`Flight::turn`]).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use tokio::sync::Semaphore;

use super::error::{ApiError, BUSY_MESSAGE};
use super::pool::MAX_WAITING;
use crate::query::{Grain, MAX_SPAN_DAYS, Params, grain_for};

/// Lifetime of a minute-grain answer (windows up to 2 days).
pub const GRAPH_CACHE_TTL: Duration = Duration::from_secs(30);
/// Lifetime of an hour-grain answer (windows over 2 days).
pub const GRAPH_CACHE_TTL_HOURS: Duration = Duration::from_secs(300);
/// Answers kept at most (a few datasets × ranges × filters).
pub const GRAPH_CACHE_ENTRIES: usize = 16;

/// The rounding applied to a window, which sets its TTL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Span {
    Minutes,
    Hours,
}

/// What a `/graph` answer depends on, once the window is rounded.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GraphKey {
    dataset: String,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    proto: Option<String>,
    port: Option<u16>,
    limit: usize,
    max_edges: usize,
}

impl GraphKey {
    /// `limit` must already be clamped as the query clamps it.
    pub fn new(p: &Params, limit: usize, max_edges: usize) -> GraphKey {
        GraphKey {
            dataset: p.dataset.clone(),
            from: p.from,
            to: p.to,
            proto: p.proto.as_ref().map(|s| s.to_ascii_lowercase()),
            port: p.port,
            limit,
            max_edges,
        }
    }
}

/// Widens `[from, to)` to the grain the query reads: `from` down, `to` up
/// (the current, partial step stays in), whole minutes up to 2 days, whole
/// hours beyond. When widening would cross the 2-day grain limit or
/// [`MAX_SPAN_DAYS`], `from` is set to `to` minus that limit instead, so a
/// valid request stays valid and keeps its grain; the first, partial minute
/// or hour of a window at that limit is then dropped.
pub fn round_window(p: &mut Params) -> Span {
    let (span, step, limit) = match grain_for(p.from, p.to) {
        Grain::Minute => (Span::Minutes, TimeDelta::minutes(1), TimeDelta::days(2)),
        Grain::Hour => (
            Span::Hours,
            TimeDelta::hours(1),
            TimeDelta::days(MAX_SPAN_DAYS),
        ),
    };
    let (Ok(from), Ok(mut to)) = (p.from.duration_trunc(step), p.to.duration_trunc(step)) else {
        return span;
    };
    if to != p.to {
        to += step;
    }
    p.from = if to - from > limit { to - limit } else { from };
    p.to = to;
    span
}

struct Entry {
    key: GraphKey,
    at: Instant,
    ttl: Duration,
    body: Bytes,
}

#[derive(Default)]
struct State {
    /// Oldest first.
    entries: Vec<Entry>,
    /// Bumped by [`GraphCache::clear`].
    generation: u64,
}

/// Serialised answers with their insertion time.
pub struct GraphCache {
    ttl_minutes: Duration,
    ttl_hours: Duration,
    max: usize,
    state: Mutex<State>,
    flights: Mutex<HashMap<GraphKey, Arc<tokio::sync::Mutex<()>>>>,
    /// Places to wait for another request's flight, all keys together
    /// ([`MAX_WAITING`]).
    queue: Semaphore,
}

impl GraphCache {
    /// A zero TTL disables the cache for that span.
    pub fn new(ttl_minutes: Duration, ttl_hours: Duration, max: usize) -> GraphCache {
        GraphCache {
            ttl_minutes,
            ttl_hours,
            max: max.max(1),
            state: Mutex::new(State::default()),
            flights: Mutex::new(HashMap::new()),
            queue: Semaphore::new(MAX_WAITING),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The answer for `k` if it is younger than its TTL at `now`.
    pub fn get(&self, k: &GraphKey, now: Instant) -> Option<Bytes> {
        let mut st = self.lock();
        st.entries
            .retain(|e| now.saturating_duration_since(e.at) < e.ttl);
        st.entries
            .iter()
            .find(|e| e.key == *k)
            .map(|e| e.body.clone())
    }

    /// Read before running a query; pass it to [`GraphCache::put`].
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// Stores `body` for `k`, unless the cache was cleared since
    /// `generation` was read; evicts the oldest answer beyond the bound.
    pub fn put(&self, k: GraphKey, span: Span, body: Bytes, now: Instant, generation: u64) {
        let ttl = match span {
            Span::Minutes => self.ttl_minutes,
            Span::Hours => self.ttl_hours,
        };
        let mut st = self.lock();
        if ttl.is_zero() || st.generation != generation {
            return;
        }
        st.entries.retain(|e| e.key != k);
        st.entries.push(Entry {
            key: k,
            at: now,
            ttl,
            body,
        });
        st.entries.sort_by_key(|e| e.at);
        while st.entries.len() > self.max {
            st.entries.remove(0);
        }
    }

    /// Drops every answer; puts of queries already running are ignored.
    pub fn clear(&self) {
        let mut st = self.lock();
        st.entries.clear();
        st.generation += 1;
    }

    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn flights_lock(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<GraphKey, Arc<tokio::sync::Mutex<()>>>> {
        self.flights.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The lock of `k`'s query: a miss holds it while it computes, so
    /// concurrent misses on one key wait, then read the cache. The entry is
    /// removed when the last [`Flight`] for `k` is dropped, also when its
    /// request is aborted (client gone, API timeout) mid-query.
    ///
    /// When the leader fails, nothing is cached: each waiter then runs the
    /// query itself, one after the other (rare; the error is usually the
    /// same for all, e.g. a timeout).
    pub fn flight(&self, k: &GraphKey) -> Flight<'_> {
        let lock = self.flights_lock().entry(k.clone()).or_default().clone();
        Flight {
            cache: self,
            key: k.clone(),
            lock,
        }
    }

    /// Keys with a query in flight (tests).
    pub fn flights(&self) -> usize {
        self.flights_lock().len()
    }

    /// Requests waiting for another one's flight right now (tests).
    pub fn waiting(&self) -> usize {
        MAX_WAITING - self.queue.available_permits()
    }
}

/// A turn on one key's query lock (see [`GraphCache::flight`]); dropping
/// it, on any path, forgets the key once nobody else holds it.
pub struct Flight<'a> {
    cache: &'a GraphCache,
    key: GraphKey,
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl Flight<'_> {
    /// Waits for the flights before this one on the same key, if the queue
    /// (shared by all keys) has room; a 503 at once if not.
    pub async fn turn(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, ApiError> {
        if let Ok(turn) = self.lock.try_lock() {
            return Ok(turn);
        }
        // Given back when its turn comes, or when the caller goes away.
        let Ok(_place) = self.cache.queue.try_acquire() else {
            return Err(ApiError::Unavailable(BUSY_MESSAGE.into()));
        };
        Ok(self.lock.lock().await)
    }
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let mut m = self.cache.flights_lock();
        // The map's reference plus ours: nobody else is waiting. Counted
        // under the map lock, so no new flight can clone it meanwhile.
        if Arc::strong_count(&self.lock) == 2 {
            m.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    const SHORT: Duration = Duration::from_secs(30);
    const LONG: Duration = Duration::from_secs(300);

    fn key(dataset: &str, limit: usize) -> GraphKey {
        let t = Utc.with_ymd_and_hms(2026, 12, 9, 10, 0, 0).unwrap();
        let mut p = Params::new(dataset, t - chrono::Duration::hours(24), t);
        p.proto = Some("TCP".into());
        GraphKey::new(&p, limit, 2500)
    }

    fn at(d: u32, h: u32, m: u32, s: u32, ms: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, d, h, m, s).unwrap() + chrono::Duration::milliseconds(ms)
    }

    #[test]
    fn hit_until_the_ttl_then_miss() {
        let c = GraphCache::new(SHORT, LONG, 4);
        let t0 = Instant::now();
        let g = c.generation();
        assert!(c.get(&key("live", 300), t0).is_none());
        c.put(
            key("live", 300),
            Span::Minutes,
            Bytes::from_static(b"{}"),
            t0,
            g,
        );
        assert_eq!(
            c.get(&key("live", 300), t0 + Duration::from_secs(29)),
            Some(Bytes::from_static(b"{}"))
        );
        assert!(c.get(&key("live", 301), t0).is_none(), "other limit");
        assert!(c.get(&key("x.pcap", 300), t0).is_none(), "other dataset");
        assert!(c.get(&key("live", 300), t0 + SHORT).is_none());
        // Hour-grain windows live longer.
        c.put(
            key("live", 302),
            Span::Hours,
            Bytes::from_static(b"{}"),
            t0,
            g,
        );
        assert!(
            c.get(&key("live", 302), t0 + Duration::from_secs(299))
                .is_some()
        );
        assert!(c.get(&key("live", 302), t0 + LONG).is_none());
        // A zero TTL disables the cache for that span.
        let off = GraphCache::new(Duration::ZERO, LONG, 4);
        off.put(
            key("live", 300),
            Span::Minutes,
            Bytes::from_static(b"{}"),
            t0,
            0,
        );
        assert!(off.get(&key("live", 300), t0).is_none());
        assert_eq!(off.len(), 0);
    }

    #[test]
    fn bounded_and_clearable() {
        let c = GraphCache::new(SHORT, LONG, 2);
        let t0 = Instant::now();
        for (i, l) in [300, 301, 302].into_iter().enumerate() {
            let at = t0 + Duration::from_secs(i as u64);
            c.put(
                key("live", l),
                Span::Minutes,
                Bytes::from_static(b"{}"),
                at,
                0,
            );
        }
        assert_eq!(c.len(), 2);
        assert!(c.get(&key("live", 300), t0).is_none(), "oldest evicted");
        assert!(c.get(&key("live", 302), t0).is_some());
        c.put(
            key("live", 302),
            Span::Minutes,
            Bytes::from_static(b"[]"),
            t0,
            0,
        );
        assert_eq!(c.len(), 2, "same key replaced");
        c.clear();
        assert_eq!(c.len(), 0);
    }

    #[test]
    fn a_put_started_before_a_clear_is_dropped() {
        // A query running while a dataset is deleted must not put the
        // deleted dataset's answer back (review M1).
        let c = GraphCache::new(SHORT, LONG, 4);
        let t0 = Instant::now();
        let before = c.generation();
        c.clear();
        c.put(
            key("x.pcap", 300),
            Span::Minutes,
            Bytes::from_static(b"{}"),
            t0,
            before,
        );
        assert!(c.get(&key("x.pcap", 300), t0).is_none());
        assert_eq!(c.len(), 0);
        let now = c.generation();
        assert_ne!(now, before);
        c.put(
            key("x.pcap", 300),
            Span::Minutes,
            Bytes::from_static(b"{}"),
            t0,
            now,
        );
        assert!(c.get(&key("x.pcap", 300), t0).is_some());
    }

    #[test]
    fn short_windows_round_out_to_minutes() {
        let mut p = Params::new("live", at(9, 9, 59, 30, 250), at(9, 10, 59, 30, 250));
        assert_eq!(round_window(&mut p), Span::Minutes);
        assert_eq!((p.from, p.to), (at(9, 9, 59, 0, 0), at(9, 11, 0, 0, 0)));
        let mut q = Params::new("live", at(9, 9, 0, 0, 0), at(9, 10, 0, 0, 0));
        round_window(&mut q);
        assert_eq!(
            (q.from, q.to),
            (at(9, 9, 0, 0, 0), at(9, 10, 0, 0, 0)),
            "aligned"
        );
        // Two requests a few seconds apart share a key.
        let mut a = Params::new("live", at(9, 9, 0, 1, 0), at(9, 10, 0, 1, 0));
        let mut b = Params::new("live", at(9, 9, 0, 7, 0), at(9, 10, 0, 7, 0));
        round_window(&mut a);
        round_window(&mut b);
        assert_eq!(GraphKey::new(&a, 300, 2500), GraphKey::new(&b, 300, 2500));
    }

    #[test]
    fn long_windows_round_out_to_hours() {
        // A 7-day window (hour rollups): the key holds for an hour of
        // 30 s refreshes (review I1).
        let mut a = Params::new("live", at(2, 10, 0, 1, 0), at(9, 10, 0, 1, 0));
        let mut b = Params::new("live", at(2, 10, 59, 31, 0), at(9, 10, 59, 31, 0));
        assert_eq!(round_window(&mut a), Span::Hours);
        assert_eq!(round_window(&mut b), Span::Hours);
        assert_eq!((a.from, a.to), (at(2, 10, 0, 0, 0), at(9, 11, 0, 0, 0)));
        assert_eq!(GraphKey::new(&a, 300, 2500), GraphKey::new(&b, 300, 2500));
    }

    #[test]
    fn rounding_never_crosses_a_grain_or_span_limit() {
        // Exactly 365 days with seconds: still at most 365 days (review M2).
        let to = at(9, 10, 30, 15, 500);
        let mut p = Params::new("live", to - chrono::Duration::days(MAX_SPAN_DAYS), to);
        round_window(&mut p);
        assert!(
            p.to - p.from <= TimeDelta::days(MAX_SPAN_DAYS),
            "{:?}",
            p.to - p.from
        );
        assert!(p.to >= to && p.to - to < TimeDelta::hours(1));
        // Exactly 2 days (minute grain) stays minute grain once rounded.
        let mut m = Params::new("live", to - chrono::Duration::days(2), to);
        assert_eq!(round_window(&mut m), Span::Minutes);
        assert!(m.to - m.from <= TimeDelta::days(2));
        assert_eq!(grain_for(m.from, m.to), Grain::Minute);
    }

    #[tokio::test]
    async fn concurrent_misses_share_one_flight() {
        let c = GraphCache::new(SHORT, LONG, 4);
        let k = key("live", 300);
        let a = c.flight(&k);
        let b = c.flight(&k);
        assert!(Arc::ptr_eq(&a.lock, &b.lock), "same key, same flight");
        {
            let other = c.flight(&key("live", 301));
            assert!(!Arc::ptr_eq(&a.lock, &other.lock));
        }
        let held = a.turn().await.unwrap();
        assert!(b.lock.try_lock().is_err(), "the second waits for the first");
        drop(held);
        drop(a);
        assert_eq!(c.flights(), 1, "still held by the second");
        drop(b);
        assert_eq!(c.flights(), 0, "landed flights are forgotten");
    }

    #[tokio::test]
    async fn an_aborted_flight_is_forgotten() {
        // A client that goes away mid-query (or an API timeout) drops the
        // handler future: its flight must not stay in the map (review N1).
        let c = Arc::new(GraphCache::new(SHORT, LONG, 4));
        let (started_tx, started) = tokio::sync::oneshot::channel();
        let task = {
            let c = c.clone();
            tokio::spawn(async move {
                let f = c.flight(&key("live", 300));
                let _turn = f.turn().await.unwrap();
                let _ = started_tx.send(());
                std::future::pending::<()>().await;
            })
        };
        started.await.unwrap();
        assert_eq!(c.flights(), 1);
        task.abort();
        let _ = task.await;
        assert_eq!(c.flights(), 0);
    }
}
