//! Collector health counters and the `/api/health` snapshot.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use netmap_types::Health;

use crate::config::DEFAULT_COLD_AFTER_DAYS;

/// Window over which `events_per_sec` is averaged.
const RATE_WINDOW: Duration = Duration::from_secs(60);

/// Longest skip example kept, in bytes.
const MAX_EXAMPLE: usize = 200;

/// Sentinel for "no live line yet" in [`HealthCounters::last_event_ts`].
const NONE: i64 = i64::MIN;

/// The collector counts as caught up when it reached the end of `eve.json`
/// this recently (it polls every 250 ms when idle).
pub const CAUGHT_UP_WINDOW: Duration = Duration::from_secs(2);

/// Counters updated by the collector, read by the API. Plain atomics except
/// the rate window and the parse-error example; [`HealthCounters::snapshot`]
/// never touches the store (nor its lock).
pub struct HealthCounters {
    /// `eve.json` exists at its configured path.
    pub eve_present: AtomicBool,
    /// Timestamp (µs since epoch) of the newest committed line from the live
    /// sensor, of any event type (`stats` included, every 8 s on ClearNDR).
    pub last_event_ts: AtomicI64,
    /// `last_event_ts` as it was when the collector last reached the end of
    /// `eve.json` (µs since epoch, [`NONE`] before): see
    /// [`HealthCounters::caught_up_through`].
    caught_up_ts: AtomicI64,
    /// When the collector last reached the end of `eve.json`, everything
    /// before it committed.
    at_eof: Mutex<Option<Instant>>,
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
    /// `NETMAP_COLD_AFTER_DAYS` as configured (0 = no packing).
    cold_after_days: u32,
}

impl HealthCounters {
    /// `data_dir` holds `netmap.duckdb` and the Parquet archives.
    pub fn new(data_dir: impl Into<PathBuf>) -> HealthCounters {
        HealthCounters {
            eve_present: AtomicBool::new(false),
            last_event_ts: AtomicI64::new(NONE),
            caught_up_ts: AtomicI64::new(NONE),
            at_eof: Mutex::new(None),
            events_total: AtomicU64::new(0),
            skipped_lines: AtomicU64::new(0),
            last_skip: Mutex::new(None),
            rate: Mutex::new(VecDeque::new()),
            started: Instant::now(),
            data_dir: data_dir.into(),
            cold_after_days: DEFAULT_COLD_AFTER_DAYS,
        }
    }

    /// Reports `days` (`NETMAP_COLD_AFTER_DAYS`, 0 = no packing) as the
    /// cold threshold.
    pub fn with_cold_after_days(mut self, days: u32) -> HealthCounters {
        self.cold_after_days = days;
        self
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
            // A future-dated line (clock skew) would pin the age at 0 and
            // hide a later stall: count it as read now.
            let ts = ts.min(Utc::now());
            self.last_event_ts
                .fetch_max(ts.timestamp_micros(), Ordering::Relaxed);
        }
        if events > 0 {
            let mut r = lock(&self.rate);
            let t = Instant::now();
            r.push_back((t, events));
            trim(&mut r, t);
        }
    }

    /// The collector read up to the end of `eve.json` and committed it all.
    pub fn record_caught_up(&self) {
        self.record_caught_up_at(Instant::now());
    }

    /// [`HealthCounters::record_caught_up`] at a given instant (tests).
    pub fn record_caught_up_at(&self, at: Instant) {
        // Everything read so far is committed: so is every live line up to
        // the newest live timestamp committed.
        let last = self.last_event_ts.load(Ordering::Relaxed);
        if last != NONE {
            self.caught_up_ts.fetch_max(last, Ordering::Relaxed);
        }
        *lock(&self.at_eof) = Some(at);
    }

    /// Newest live event timestamp committed in a batch that ended at the
    /// end of `eve.json` (ruling R1): every live line up to it is in the
    /// store. `None` until the collector first catches up.
    ///
    /// Drives the hourly volume evaluation (event time, §6.3). Like
    /// `last_event_ts`, a future-dated line counts as read at commit time.
    pub fn caught_up_through(&self) -> Option<DateTime<Utc>> {
        match self.caught_up_ts.load(Ordering::Relaxed) {
            NONE => None,
            us => DateTime::from_timestamp_micros(us),
        }
    }

    /// Time since the collector last reached the end of `eve.json`.
    fn since_eof(&self) -> Option<Duration> {
        lock(&self.at_eof).map(|t| t.elapsed())
    }

    fn caught_up(&self) -> bool {
        self.eve_present.load(Ordering::Relaxed)
            && self.since_eof().is_some_and(|d| d <= CAUGHT_UP_WINDOW)
    }

    /// 0 when caught up; else the age of the newest live event, bounded by
    /// the time since the end of the file was last reached (netmap cannot
    /// be later than that: a quiet sensor's hour-old last event says
    /// nothing about a commit waiting 3 s on the store lock).
    fn ingest_lag_secs(&self, caught_up: bool, age: Option<f64>) -> Option<f64> {
        if caught_up {
            return Some(0.0);
        }
        match (age, self.since_eof()) {
            (Some(a), Some(d)) => Some(a.min(d.as_secs_f64())),
            (a, _) => a,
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

    /// now − the newest live line committed. It keeps growing while
    /// nothing is read, whether Suricata is quiet or the collector stalled.
    fn last_event_age_secs(&self) -> Option<f64> {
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
        let caught_up = self.caught_up();
        let age = self.last_event_age_secs();
        Health {
            eve_present: self.eve_present.load(Ordering::Relaxed),
            // Caught up: nothing is waiting to be read, whatever the age of
            // the last line (an idle link writes a `stats` line every 8 s).
            ingest_lag_secs: self.ingest_lag_secs(caught_up, age),
            last_event_age_secs: age,
            caught_up,
            events_per_sec: self.events_per_sec(),
            skipped_lines: self.skipped_lines.load(Ordering::Relaxed),
            db_bytes: file_len(&db) + file_len(&wal),
            parquet_bytes: parquet_bytes(&self.data_dir),
            cold_bytes: cold_bytes(&self.data_dir.join("cold")),
            thaw_bytes: dir_bytes(&self.data_dir.join("thaw")),
            cold_after_days: self.cold_after_days,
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

/// Total size of `*.parquet` files under `dir` (archives, sealed replays),
/// leaving out `thaw/`: the temporary unpacked copies of cold days.
fn parquet_bytes(dir: &Path) -> u64 {
    sum_files(dir, "parquet", Some("thaw"))
}

/// Total size of `*.zst` files under `dir` (the cold archive).
fn cold_bytes(dir: &Path) -> u64 {
    sum_files(dir, "zst", None)
}

/// Size of every file under `dir`, recursively (the unpacked copies of
/// cold days under `thaw/`, an unpack in progress included).
fn dir_bytes(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten()
        .map(|e| match e.file_type() {
            Ok(ft) if ft.is_dir() => dir_bytes(&e.path()),
            Ok(ft) if ft.is_file() => file_len(&e.path()),
            _ => 0,
        })
        .sum()
}

/// Size of the `*.<ext>` files under `dir`, recursively. A directory named
/// `skip` directly under `dir` is not entered.
fn sum_files(dir: &Path, ext: &str, skip: Option<&str>) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0;
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_dir() {
            if skip.is_some_and(|s| e.file_name() == s) {
                continue;
            }
            total += sum_files(&p, ext, None);
        } else if ft.is_file() && p.extension().is_some_and(|x| x == ext) {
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
    fn lag_is_zero_only_while_caught_up() {
        let dir = tempfile::TempDir::new().unwrap();
        let h = HealthCounters::new(dir.path());
        h.eve_present.store(true, Ordering::Relaxed);
        h.record_commit(0, Some(Utc::now() - chrono::Duration::seconds(20)));
        // Never at the end of the file yet: the lag is the event's age.
        let s = h.snapshot();
        assert!(!s.caught_up);
        let lag = s.ingest_lag_secs.unwrap();
        assert!((19.0..30.0).contains(&lag), "{lag}");
        // At the end of the file: nothing waits, the lag is 0, the age stays.
        h.record_caught_up();
        let s = h.snapshot();
        assert!(s.caught_up);
        assert_eq!(s.ingest_lag_secs, Some(0.0));
        assert!(s.last_event_age_secs.unwrap() >= 19.0);
        // The end of the file was last reached long ago: a stall shows.
        h.record_caught_up_at(Instant::now() - Duration::from_secs(60));
        let s = h.snapshot();
        assert!(!s.caught_up);
        assert!(s.ingest_lag_secs.unwrap() >= 19.0);
        // No eve.json: never caught up.
        h.record_caught_up();
        h.eve_present.store(false, Ordering::Relaxed);
        assert!(!h.snapshot().caught_up);
    }

    #[test]
    fn lag_is_bounded_by_the_time_since_the_end_of_the_file() {
        // Review F-2: the last live event is an hour old, a new line is
        // being committed (the commit waits on the store lock). netmap is
        // at most as late as the time since it last reached the end.
        let dir = tempfile::TempDir::new().unwrap();
        let h = HealthCounters::new(dir.path());
        h.eve_present.store(true, Ordering::Relaxed);
        h.record_commit(0, Some(Utc::now() - chrono::Duration::hours(1)));
        h.record_caught_up_at(Instant::now() - Duration::from_secs(3));
        let s = h.snapshot();
        assert!(!s.caught_up);
        let lag = s.ingest_lag_secs.unwrap();
        assert!((3.0..4.0).contains(&lag), "{lag}");
        assert!(s.last_event_age_secs.unwrap() >= 3599.0);
    }

    #[test]
    fn caught_up_through_is_the_newest_live_event_committed_at_eof() {
        let dir = tempfile::TempDir::new().unwrap();
        let h = HealthCounters::new(dir.path());
        assert_eq!(h.caught_up_through(), None);
        let t1 = Utc::now() - chrono::Duration::hours(2);
        let t2 = t1 + chrono::Duration::minutes(30);
        // Committed, but the end of the file is not reached yet.
        h.record_commit(10, Some(t1));
        assert_eq!(h.caught_up_through(), None);
        h.record_caught_up();
        assert_eq!(
            h.caught_up_through().map(|t| t.timestamp_micros()),
            Some(t1.timestamp_micros())
        );
        // A later batch moves it only once it reaches the end again.
        h.record_commit(10, Some(t2));
        assert_eq!(
            h.caught_up_through().map(|t| t.timestamp_micros()),
            Some(t1.timestamp_micros())
        );
        h.record_caught_up();
        assert_eq!(
            h.caught_up_through().map(|t| t.timestamp_micros()),
            Some(t2.timestamp_micros())
        );
        // Never moves back.
        h.record_commit(1, Some(t1));
        h.record_caught_up();
        assert_eq!(
            h.caught_up_through().map(|t| t.timestamp_micros()),
            Some(t2.timestamp_micros())
        );
    }

    fn write(p: &Path, n: usize) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![0u8; n]).unwrap();
    }

    #[test]
    fn parquet_bytes_ignores_thaw() {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        write(
            &d.join("flows/dataset=live/day=2026-12-01/part-1.parquet"),
            100,
        );
        write(&d.join("replay/x.parquet"), 10);
        // Unpacked copies of cold days are temporary: not counted.
        write(
            &d.join("thaw/flows/dataset=live/day=2026-11-01/cold-1.parquet"),
            5000,
        );
        assert_eq!(parquet_bytes(d), 110);
        assert_eq!(HealthCounters::new(d).snapshot().parquet_bytes, 110);
    }

    #[test]
    fn cold_bytes_sums_zst_under_cold_only() {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        let h = HealthCounters::new(d);
        assert_eq!(h.snapshot().cold_bytes, 0, "no cold directory yet");
        write(
            &d.join("cold/flows/dataset=live/day=2026-11-01/cold-1.parquet.zst"),
            300,
        );
        write(
            &d.join("cold/dns/dataset=live/day=2026-11-01/cold-2.parquet.zst"),
            40,
        );
        write(&d.join("cold/dns/dataset=live/day=2026-11-01/other.tmp"), 7);
        // A `.zst` elsewhere is not cold storage.
        write(&d.join("flows/stray.parquet.zst"), 9000);
        assert_eq!(h.snapshot().cold_bytes, 340);
    }

    #[test]
    fn thaw_bytes_sums_the_unpacked_copies() {
        let dir = tempfile::TempDir::new().unwrap();
        let d = dir.path();
        let h = HealthCounters::new(d);
        assert_eq!(h.snapshot().thaw_bytes, 0, "no thaw directory yet");
        write(
            &d.join("thaw/flows/dataset=live/day=2026-11-01/cold-1.parquet"),
            5000,
        );
        // An unpack in progress takes room too.
        write(
            &d.join("thaw/dns/dataset=live/day=2026-11-01/cold-2.parquet.tmp"),
            70,
        );
        write(
            &d.join("cold/flows/dataset=live/day=2026-11-01/cold-1.parquet.zst"),
            300,
        );
        write(&d.join("flows/part-1.parquet"), 9);
        let snap = h.snapshot();
        assert_eq!(snap.thaw_bytes, 5070);
        assert_eq!(snap.cold_bytes, 300);
        assert_eq!(snap.parquet_bytes, 9);
    }

    #[test]
    fn cold_after_days_comes_from_the_config() {
        let dir = tempfile::TempDir::new().unwrap();
        assert_eq!(
            HealthCounters::new(dir.path()).snapshot().cold_after_days,
            7
        );
        let h = HealthCounters::new(dir.path()).with_cold_after_days(0);
        assert_eq!(h.snapshot().cold_after_days, 0);
        let h = HealthCounters::new(dir.path()).with_cold_after_days(14);
        assert_eq!(h.snapshot().cold_after_days, 14);
    }

    #[test]
    fn example_is_truncated_on_a_char_boundary() {
        let t = truncate("é".repeat(150));
        assert!(t.len() <= MAX_EXAMPLE + '…'.len_utf8());
        assert!(t.ends_with('…'));
        assert_eq!(truncate("short".into()), "short");
    }
}
