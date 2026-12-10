//! Short-lived cache of `/graph` answers (Task 19b ruling 2).
//!
//! A 7-day graph reads ~4.5 M hour-rollup rows: ~0.8 s of SQL on the
//! load-test store, over the 1 s target with JSON on top. The web asks for
//! the same graph again on every refresh tick, page return or second tab,
//! so answers are kept for a short TTL (30 s by default), keyed by the
//! normalised query: dataset, window rounded out to whole minutes
//! ([`round_window`], also applied to the query itself so a key always
//! names one answer), filters, node limit and edge cap. Live data can thus
//! be up to TTL + 1 min old on the graph. Deleting a dataset clears it.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use chrono::{DateTime, DurationRound, TimeDelta, Utc};

use crate::query::Params;

/// Default lifetime of a cached answer.
pub const GRAPH_CACHE_TTL: Duration = Duration::from_secs(30);
/// Answers kept at most (a few datasets × ranges × filters).
pub const GRAPH_CACHE_ENTRIES: usize = 16;

/// What a `/graph` answer depends on, once the window is rounded.
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// Widens `[from, to)` to whole minutes: `from` down, `to` up (so the
/// current, partial minute stays in).
pub fn round_window(p: &mut Params) {
    let m = TimeDelta::minutes(1);
    if let Ok(f) = p.from.duration_trunc(m) {
        p.from = f;
    }
    if let Ok(t) = p.to.duration_trunc(m)
        && t != p.to
    {
        p.to = t + m;
    }
}

/// Serialised answers with their insertion time, oldest first.
pub struct GraphCache {
    ttl: Duration,
    max: usize,
    entries: Mutex<Vec<(GraphKey, Instant, Bytes)>>,
}

impl GraphCache {
    /// A zero `ttl` disables the cache.
    pub fn new(ttl: Duration, max: usize) -> GraphCache {
        GraphCache {
            ttl,
            max: max.max(1),
            entries: Mutex::new(Vec::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(GraphKey, Instant, Bytes)>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The answer for `k` if it is younger than the TTL at `now`.
    pub fn get(&self, k: &GraphKey, now: Instant) -> Option<Bytes> {
        let mut v = self.lock();
        v.retain(|(_, at, _)| now.saturating_duration_since(*at) < self.ttl);
        v.iter()
            .find(|(key, _, _)| key == k)
            .map(|(_, _, b)| b.clone())
    }

    /// Stores `body` for `k`, evicting the oldest answer beyond the bound.
    pub fn put(&self, k: GraphKey, body: Bytes, now: Instant) {
        if self.ttl.is_zero() {
            return;
        }
        let mut v = self.lock();
        v.retain(|(key, _, _)| *key != k);
        v.push((k, now, body));
        v.sort_by_key(|e| e.1);
        while v.len() > self.max {
            v.remove(0);
        }
    }

    pub fn clear(&self) {
        self.lock().clear();
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn key(dataset: &str, limit: usize) -> GraphKey {
        let t = Utc.with_ymd_and_hms(2026, 12, 9, 10, 0, 0).unwrap();
        let mut p = Params::new(dataset, t - chrono::Duration::hours(24), t);
        p.proto = Some("TCP".into());
        GraphKey::new(&p, limit, 2500)
    }

    #[test]
    fn hit_until_the_ttl_then_miss() {
        let c = GraphCache::new(Duration::from_secs(30), 4);
        let t0 = Instant::now();
        assert!(c.get(&key("live", 300), t0).is_none());
        c.put(key("live", 300), Bytes::from_static(b"{}"), t0);
        assert_eq!(
            c.get(&key("live", 300), t0 + Duration::from_secs(29)),
            Some(Bytes::from_static(b"{}"))
        );
        assert!(c.get(&key("live", 301), t0).is_none(), "other limit");
        assert!(c.get(&key("x.pcap", 300), t0).is_none(), "other dataset");
        assert!(
            c.get(&key("live", 300), t0 + Duration::from_secs(30))
                .is_none()
        );
        // A zero TTL disables the cache.
        let off = GraphCache::new(Duration::ZERO, 4);
        off.put(key("live", 300), Bytes::from_static(b"{}"), t0);
        assert!(off.get(&key("live", 300), t0).is_none());
        assert_eq!(off.len(), 0);
    }

    #[test]
    fn bounded_and_clearable() {
        let c = GraphCache::new(Duration::from_secs(30), 2);
        let t0 = Instant::now();
        for (i, l) in [300, 301, 302].into_iter().enumerate() {
            c.put(
                key("live", l),
                Bytes::from_static(b"{}"),
                t0 + Duration::from_secs(i as u64),
            );
        }
        assert_eq!(c.len(), 2);
        assert!(c.get(&key("live", 300), t0).is_none(), "oldest evicted");
        assert!(c.get(&key("live", 302), t0).is_some());
        c.put(key("live", 302), Bytes::from_static(b"[]"), t0);
        assert_eq!(c.len(), 2, "same key replaced");
        c.clear();
        assert_eq!(c.len(), 0);
    }

    #[test]
    fn window_rounds_out_to_whole_minutes() {
        let at = |h, m, s, ms| {
            Utc.with_ymd_and_hms(2026, 12, 9, h, m, s).unwrap() + chrono::Duration::milliseconds(ms)
        };
        let mut p = Params::new("live", at(9, 59, 30, 250), at(10, 59, 30, 250));
        round_window(&mut p);
        assert_eq!((p.from, p.to), (at(9, 59, 0, 0), at(11, 0, 0, 0)));
        let mut q = Params::new("live", at(9, 0, 0, 0), at(10, 0, 0, 0));
        round_window(&mut q);
        assert_eq!((q.from, q.to), (at(9, 0, 0, 0), at(10, 0, 0, 0)), "aligned");
        // Two requests a few seconds apart share a key.
        let mut a = Params::new("live", at(9, 0, 1, 0), at(10, 0, 1, 0));
        let mut b = Params::new("live", at(9, 0, 7, 0), at(10, 0, 7, 0));
        round_window(&mut a);
        round_window(&mut b);
        assert_eq!(GraphKey::new(&a, 300, 2500), GraphKey::new(&b, 300, 2500));
    }
}
