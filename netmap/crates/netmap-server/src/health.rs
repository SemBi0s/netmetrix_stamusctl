//! Collector health counters and the `/api/health` snapshot.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use netmap_types::Health;

use crate::store::Store;

/// Window over which `events_per_sec` is averaged.
const RATE_WINDOW: Duration = Duration::from_secs(60);

/// Sentinel for "no live event yet" in [`HealthCounters::last_event_ts`].
const NONE: i64 = i64::MIN;

/// Counters updated by the collector, read by the API. All plain atomics
/// except the rate window and the parse-error example.
pub struct HealthCounters {
    /// `eve.json` exists at its configured path.
    pub eve_present: AtomicBool,
    /// Timestamp (µs since epoch) of the newest committed *live* event.
    pub last_event_ts: AtomicI64,
    /// Commit time minus [`Self::last_event_ts`], in ms, at the last commit
    /// that carried a live event.
    pub last_lag_ms: AtomicU64,
    /// Events committed to the store (all datasets).
    pub events_total: AtomicU64,
    /// Lines that failed to parse.
    pub skipped_lines: AtomicU64,
    /// At most one parse-error example, for the logs. Never the line itself.
    last_skip: Mutex<Option<String>>,
    /// `(commit instant, events)` over the last [`RATE_WINDOW`].
    rate: Mutex<VecDeque<(Instant, u64)>>,
    started: Instant,
}

impl Default for HealthCounters {
    fn default() -> Self {
        Self::new()
    }
}

impl HealthCounters {
    pub fn new() -> HealthCounters {
        HealthCounters {
            eve_present: AtomicBool::new(false),
            last_event_ts: AtomicI64::new(NONE),
            last_lag_ms: AtomicU64::new(0),
            events_total: AtomicU64::new(0),
            skipped_lines: AtomicU64::new(0),
            last_skip: Mutex::new(None),
            rate: Mutex::new(VecDeque::new()),
            started: Instant::now(),
        }
    }

    /// Counts `n` unparsable lines and keeps `example` (an error message,
    /// not the line) as the latest example.
    pub fn record_skipped(&self, n: u64, example: Option<String>) {
        if n == 0 {
            return;
        }
        self.skipped_lines.fetch_add(n, Ordering::Relaxed);
        if let Some(ex) = example {
            *lock(&self.last_skip) = Some(ex);
        }
    }

    /// The latest parse-error example, if any line was ever skipped.
    pub fn last_skip_error(&self) -> Option<String> {
        lock(&self.last_skip).clone()
    }

    /// Records a committed batch of `events`; `newest_live` is the newest
    /// live-dataset event timestamp in it (replays carry old timestamps and
    /// say nothing about ingest lag).
    pub fn record_commit(&self, events: u64, newest_live: Option<DateTime<Utc>>) {
        let now = Utc::now();
        self.events_total.fetch_add(events, Ordering::Relaxed);
        if let Some(ts) = newest_live {
            let us = ts.timestamp_micros();
            if us >= self.last_event_ts.load(Ordering::Relaxed) {
                self.last_event_ts.store(us, Ordering::Relaxed);
                let lag = (now - ts).num_milliseconds().max(0) as u64;
                self.last_lag_ms.store(lag, Ordering::Relaxed);
            }
        }
        if events > 0 {
            let mut r = lock(&self.rate);
            let t = Instant::now();
            r.push_back((t, events));
            trim(&mut r, t);
        }
    }

    fn events_per_sec(&self) -> f64 {
        let now = Instant::now();
        let mut r = lock(&self.rate);
        trim(&mut r, now);
        let total: u64 = r.iter().map(|(_, n)| n).sum();
        let span = now
            .duration_since(self.started)
            .min(RATE_WINDOW)
            .as_secs_f64()
            .max(1.0);
        total as f64 / span
    }

    pub fn snapshot(&self, store: &Store) -> Health {
        let has_event = self.last_event_ts.load(Ordering::Relaxed) != NONE;
        let data_dir = store.data_dir();
        let db = data_dir.join("netmap.duckdb");
        let wal = data_dir.join("netmap.duckdb.wal");
        Health {
            eve_present: self.eve_present.load(Ordering::Relaxed),
            ingest_lag_secs: has_event
                .then(|| self.last_lag_ms.load(Ordering::Relaxed) as f64 / 1000.0),
            events_per_sec: self.events_per_sec(),
            skipped_lines: self.skipped_lines.load(Ordering::Relaxed),
            db_bytes: file_len(&db) + file_len(&wal),
            parquet_bytes: parquet_bytes(data_dir),
            rss_bytes: rss_bytes(),
        }
    }
}

fn trim(r: &mut VecDeque<(Instant, u64)>, now: Instant) {
    while r
        .front()
        .is_some_and(|(t, _)| now.duration_since(*t) > RATE_WINDOW)
    {
        r.pop_front();
    }
}

/// Poisoning cannot leave these values inconsistent: recover the guard.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).map_or(0, |m| m.len())
}

/// Total size of `*.parquet` files under `dir` (archives, sealed replays).
fn parquet_bytes(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0;
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_dir() {
            total += parquet_bytes(&p);
        } else if ft.is_file() && p.extension().is_some_and(|x| x == "parquet") {
            total += file_len(&p);
        }
    }
    total
}

/// Resident set size of this process (Linux), 0 when unavailable.
fn rss_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.trim().strip_suffix("kB"))
                .and_then(|v| v.trim().parse::<u64>().ok())
        })
        .map_or(0, |kb| kb * 1024)
}
