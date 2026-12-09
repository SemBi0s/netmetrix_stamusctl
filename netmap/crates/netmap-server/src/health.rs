//! Collector health counters and the `/api/health` snapshot.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use netmap_types::Health;

/// Window over which `events_per_sec` is averaged.
const RATE_WINDOW: Duration = Duration::from_secs(60);

/// Longest skip example kept, in bytes.
const MAX_EXAMPLE: usize = 200;

/// Sentinel for "no live line yet" in [`HealthCounters::last_event_ts`].
const NONE: i64 = i64::MIN;

/// Counters updated by the collector, read by the API. Plain atomics except
/// the rate window and the parse-error example; [`HealthCounters::snapshot`]
/// never touches the store (nor its lock).
pub struct HealthCounters {
    /// `eve.json` exists at its configured path.
    pub eve_present: AtomicBool,
    /// Timestamp (µs since epoch) of the newest committed line from the live
    /// sensor, of any event type (`stats` included, every 8 s on ClearNDR).
    pub last_event_ts: AtomicI64,
    /// Diagnostic: commit time minus the newest live timestamp of the last
    /// batch that had one, in ms.
    pub last_commit_lag_ms: AtomicU64,
    /// Events committed to the store (all datasets).
    pub events_total: AtomicU64,
    /// Lines skipped: unparsable, or longer than the line limit.
    pub skipped_lines: AtomicU64,
    /// At most one skip example (an error message, never the line).
    last_skip: Mutex<Option<String>>,
    /// `(commit instant, events)` over the last [`RATE_WINDOW`].
    rate: Mutex<VecDeque<(Instant, u64)>>,
    started: Instant,
    data_dir: PathBuf,
}

impl HealthCounters {
    /// `data_dir` holds `netmap.duckdb` and the Parquet archives.
    pub fn new(data_dir: impl Into<PathBuf>) -> HealthCounters {
        HealthCounters {
            eve_present: AtomicBool::new(false),
            last_event_ts: AtomicI64::new(NONE),
            last_commit_lag_ms: AtomicU64::new(0),
            events_total: AtomicU64::new(0),
            skipped_lines: AtomicU64::new(0),
            last_skip: Mutex::new(None),
            rate: Mutex::new(VecDeque::new()),
            started: Instant::now(),
            data_dir: data_dir.into(),
        }
    }

    /// Counts `n` skipped lines and keeps `example` (an error message, not
    /// the line), truncated, as the latest example.
    pub fn record_skipped(&self, n: u64, example: Option<String>) {
        if n == 0 {
            return;
        }
        self.skipped_lines.fetch_add(n, Ordering::Relaxed);
        if let Some(ex) = example {
            *lock(&self.last_skip) = Some(truncate(ex));
        }
    }

    /// The latest skip example, if any line was ever skipped.
    pub fn last_skip_error(&self) -> Option<String> {
        lock(&self.last_skip).clone()
    }

    /// Records a committed batch of `events`; `newest_live` is the newest
    /// timestamp among its live-sensor lines, of any type. Replays carry old
    /// timestamps and say nothing about ingest lag.
    pub fn record_commit(&self, events: u64, newest_live: Option<DateTime<Utc>>) {
        self.events_total.fetch_add(events, Ordering::Relaxed);
        if let Some(ts) = newest_live {
            // A future-dated line (clock skew) would pin the lag at 0 and
            // hide a later stall: count it as read now.
            let now = Utc::now();
            let ts = ts.min(now);
            self.last_event_ts
                .fetch_max(ts.timestamp_micros(), Ordering::Relaxed);
            let lag = (now - ts).num_milliseconds().max(0) as u64;
            self.last_commit_lag_ms.store(lag, Ordering::Relaxed);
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

    /// Ingest lag as the spec defines it for `/health`: now − the newest live line committed. It
    /// keeps growing while nothing is read, so a stalled collector shows.
    fn ingest_lag_secs(&self) -> Option<f64> {
        let last = self.last_event_ts.load(Ordering::Relaxed);
        if last == NONE {
            return None;
        }
        let now = Utc::now().timestamp_micros();
        Some(now.saturating_sub(last).max(0) as f64 / 1e6)
    }

    pub fn snapshot(&self) -> Health {
        let db = self.data_dir.join("netmap.duckdb");
        let wal = self.data_dir.join("netmap.duckdb.wal");
        Health {
            eve_present: self.eve_present.load(Ordering::Relaxed),
            ingest_lag_secs: self.ingest_lag_secs(),
            events_per_sec: self.events_per_sec(),
            skipped_lines: self.skipped_lines.load(Ordering::Relaxed),
            db_bytes: file_len(&db) + file_len(&wal),
            parquet_bytes: parquet_bytes(&self.data_dir),
            rss_bytes: rss_bytes(),
            skip_example: self.last_skip_error(),
        }
    }
}

fn truncate(mut s: String) -> String {
    if s.len() > MAX_EXAMPLE {
        let mut cut = MAX_EXAMPLE;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push('…');
    }
    s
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_is_truncated_on_a_char_boundary() {
        let t = truncate("é".repeat(150));
        assert!(t.len() <= MAX_EXAMPLE + '…'.len_utf8());
        assert!(t.ends_with('…'));
        assert_eq!(truncate("short".into()), "short");
    }
}
