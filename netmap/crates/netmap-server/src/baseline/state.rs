//! In-memory novelty state (spec §6.1, §6.2, §6.4), owned by the collector.
//!
//! [`BaselineState::observe`] turns each `live` flow into a [`BaselineDelta`]
//! (new `baseline_seen` keys, `last_seen` refreshes, learned hours, alert
//! upserts) that the store applies in the batch transaction. Keys found in a
//! batch are *pending* until [`BaselineState::on_committed`] moves them into
//! the committed set; [`BaselineState::on_failed`] drops them. The collector
//! retries a failed batch as is, delta included, so a key and its alert land
//! exactly once; after a collector restart the state is reloaded from the
//! store and the lines are observed again.
//!
//! Origins: `learned` (seen while not alerting), `alerted` (its first sight
//! raised an alert: later sights update that alert, §6.4), `accepted`
//! (marked normal by the user: never alerts again).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, RwLock};

use anyhow::Result;
use chrono::{DateTime, Duration, TimeZone, Utc};
use duckdb::Connection;
use netmap_types::{AlertKind, BaselineSettings};
use serde_json::{Value, json};

use super::rules::{ObsKind, Observation, ScanWindow, learning_done, observe_flow};
use super::store as bstore;
use crate::eve::FlowEv;
use crate::net::{Networks, u128_to_ip};

/// Events older than this at ingest learn without alerting (§6.2).
pub const ALERT_MAX_AGE: Duration = Duration::hours(24);
/// Events further ahead of the wall clock than this learn without alerting
/// and do not count as learned hours (clock skew).
pub const MAX_FUTURE: Duration = Duration::minutes(5);
/// Learned hours stored at most: the upper bound of `min_learning_hours`.
pub const MAX_LEARNING_HOURS: usize = 720;
/// A known host's `last_seen` is written again once it is this much older
/// than the newest sight (it drives forgetting, counted in days).
pub const HOST_LAST_SEEN_REFRESH: Duration = Duration::hours(1);
/// The same for the other keys: daily, so the writes stay a few per key
/// and day (hourly refreshes of ~30 000 keys cost ~8 % of backfill speed).
pub const KEY_LAST_SEEN_REFRESH: Duration = Duration::hours(24);
/// `baseline_meta` key whose value `done` ends seeding (ruling R6).
pub const SEED_STATE: &str = "seed_state";
/// `baseline_meta` key present while a first back-fill has not reached the
/// end of `eve.json`: it stays learn-only across restarts (§6.2).
pub const BACKFILL_PENDING: &str = "backfill_pending";
/// Buffered `last_seen` refreshes are written once this many are waiting…
const REFRESH_FLUSH_ROWS: usize = 4096;
/// …or this long (wall clock) after the previous write: each write costs a
/// staged `UPDATE` (~10 ms), too much for every batch.
const REFRESH_FLUSH_EVERY: Duration = Duration::minutes(5);
/// Alert occurrences are logged with every batch and folded into
/// `baseline_alerts` at most this often: one set-based fold costs ~4
/// statements, too much for every batch when many keys alert.
pub const ALERT_FOLD_EVERY: Duration = Duration::seconds(30);
/// Idle scan windows are dropped every this many scan attempts.
const SCAN_PRUNE_EVERY: u32 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Learned,
    Alerted,
    Accepted,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Learned => "learned",
            Origin::Alerted => "alerted",
            Origin::Accepted => "accepted",
        }
    }

    pub fn parse(s: &str) -> Origin {
        match s {
            "alerted" => Origin::Alerted,
            "accepted" => Origin::Accepted,
            _ => Origin::Learned,
        }
    }
}

/// A `baseline_seen` row to insert, or whose `last_seen` to move forward
/// (an existing row keeps its `origin`).
#[derive(Debug, Clone, PartialEq)]
pub struct SeenRow {
    pub host: u128,
    pub kind: ObsKind,
    pub key: String,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub origin: Origin,
}

/// One alert to raise or update: the open row for (host, kind, key) gets
/// `count += count`, `last_ts = at` and evidence `[its first, evidence]`;
/// without one, a new `nouvelle` row is inserted.
#[derive(Debug, Clone, PartialEq)]
pub struct AlertUpsert {
    pub host: u128,
    pub kind: AlertKind,
    pub key: String,
    /// The first and latest occurrences merged into this upsert.
    pub first_at: DateTime<Utc>,
    pub at: DateTime<Utc>,
    pub count: u64,
    pub first_evidence: Value,
    pub evidence: Value,
    /// Whether this upsert may open a new alert when none is open: true for
    /// the first sight of a key (a miss) and for the recurring kinds
    /// (`port_scan`). A later sight of an already-seen key only updates an
    /// open alert (ruling R14: a novelty marked `traitee`, or purged by
    /// retention, never reopens).
    pub may_open: bool,
    /// What was normal, in words (volume alerts; `None` for the others).
    /// The latest non-NULL one wins in the fold.
    pub expected: Option<String>,
}

type SeenKey = (u128, ObsKind, String);

/// Fx-style multiplicative hasher for the per-flow key lookups (SipHash
/// cost ~1/3 of the observation time). Keys are internal IPs and short
/// port/protocol strings: not attacker-chosen at a scale that matters.
#[derive(Default, Clone, Copy)]
pub struct FastHasher(u64);

impl std::hash::Hasher for FastHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for c in chunks {
            self.write_u64(u64::from_le_bytes(*c));
        }
        for &b in rest {
            self.write_u64(u64::from(b));
        }
    }

    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }

    fn write_u128(&mut self, v: u128) {
        self.write_u64(v as u64);
        self.write_u64((v >> 64) as u64);
    }

    fn write_u8(&mut self, v: u8) {
        self.write_u64(u64::from(v));
    }

    fn write_usize(&mut self, v: usize) {
        self.write_u64(v as u64);
    }
}

type FastMap<K, V> = HashMap<K, V, std::hash::BuildHasherDefault<FastHasher>>;
type AlertKey = (u128, AlertKind, String);

/// What one batch changes in the baseline tables.
#[derive(Debug, Clone, Default)]
pub struct BaselineDelta {
    /// Keys seen for the first time (each at most once per batch).
    pub seen: Vec<SeenRow>,
    /// Known keys whose `last_seen` moves forward (an absent row is not
    /// recreated: it was forgotten).
    pub refreshed: Vec<SeenRow>,
    pub alerts: Vec<AlertUpsert>,
    pub learned_hours: Vec<DateTime<Utc>>,
    /// `seen` rows are known to be absent from `baseline_seen` (the state is
    /// seeded, so the collector is its only writer): they are appended
    /// without conflict handling, which costs ~2 ms per batch instead of
    /// ~10 ms for a staged upsert. While seeding runs, both write the table
    /// and the upsert is used (ruling R6).
    pub append: bool,
    /// Fold `baseline_alert_log` into `baseline_alerts` in this batch
    /// (after appending `alerts`).
    pub fold_alerts: bool,
    /// `Some(true)`: record `BACKFILL_PENDING`; `Some(false)`: clear it.
    pub backfill_pending: Option<bool>,
    alert_at: HashMap<AlertKey, usize>,
}

impl BaselineDelta {
    pub fn is_empty(&self) -> bool {
        !self.fold_alerts
            && self.backfill_pending.is_none()
            && self.seen.is_empty()
            && self.refreshed.is_empty()
            && self.alerts.is_empty()
            && self.learned_hours.is_empty()
    }

    fn push_alert(
        &mut self,
        host: u128,
        kind: AlertKind,
        key: &str,
        at: DateTime<Utc>,
        ev: Value,
        may_open: bool,
    ) {
        let k = (host, kind, key.to_owned());
        match self.alert_at.get(&k) {
            Some(&i) => {
                let a = &mut self.alerts[i];
                a.count += 1;
                a.may_open |= may_open;
                if at >= a.at {
                    a.at = at;
                    a.evidence = ev;
                }
            }
            None => {
                self.alert_at.insert(k, self.alerts.len());
                self.alerts.push(AlertUpsert {
                    host,
                    kind,
                    key: key.to_owned(),
                    first_at: at,
                    at,
                    count: 1,
                    first_evidence: ev.clone(),
                    evidence: ev,
                    may_open,
                    expected: None,
                });
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    first_seen: DateTime<Utc>,
    last_seen: DateTime<Utc>,
    origin: Origin,
}

#[derive(Debug, Default)]
struct Scan {
    window: ScanWindow,
    /// Alerted since the window last reached `scan_min_ports`: one alert per
    /// scan, however long it lasts.
    alerted: bool,
    last: Option<DateTime<Utc>>,
}

/// Per-flow decisions that do not depend on the observation.
struct Gate<'a> {
    settings: &'a BaselineSettings,
    /// Seeded, past global learning, event age within bounds.
    alerting: bool,
    /// Where `first_seen`/`last_seen` are taken (the event time, clamped to now).
    at: DateTime<Utc>,
}

pub struct BaselineState {
    settings: Arc<RwLock<BaselineSettings>>,
    nets: Arc<Networks>,
    seeded: bool,
    seen: FastMap<SeenKey, Entry>,
    pending: FastMap<SeenKey, Entry>,
    /// Learned hours (hour index since the epoch), committed and pending.
    hours: BTreeSet<i64>,
    pending_hours: BTreeSet<i64>,
    /// Start of the hour that ended global learning, for `min` hours.
    learning_end: Option<(u32, Option<DateTime<Utc>>)>,
    scans: HashMap<u128, Scan>,
    scan_ticks: u32,
    /// `last_seen` refreshes not yet handed to a batch (lost on a crash:
    /// harmless, forgetting counts in days).
    refresh_buf: Vec<SeenRow>,
    refresh_flushed: Option<DateTime<Utc>>,
    /// `baseline_alert_log` may hold rows not folded yet.
    unfolded: bool,
    last_fold: Option<DateTime<Utc>>,
    fold_every: Duration,
}

impl BaselineState {
    /// Loads `baseline_seen`, the learned hours and the seed state.
    pub fn load(
        conn: &Connection,
        settings: Arc<RwLock<BaselineSettings>>,
        nets: Arc<Networks>,
    ) -> Result<BaselineState> {
        let mut st = BaselineState {
            settings,
            nets,
            seeded: false,
            seen: FastMap::default(),
            pending: FastMap::default(),
            hours: BTreeSet::new(),
            pending_hours: BTreeSet::new(),
            learning_end: None,
            scans: HashMap::new(),
            scan_ticks: 0,
            refresh_buf: Vec::new(),
            refresh_flushed: None,
            unfolded: false,
            last_fold: None,
            fold_every: ALERT_FOLD_EVERY,
        };
        st.reload(conn)?;
        // A previous run may have left occurrences in the log.
        st.unfolded = bstore::alert_log_rows(conn)? > 0;
        Ok(st)
    }

    fn reload(&mut self, conn: &Connection) -> Result<()> {
        self.seeded = bstore::meta_get(conn, SEED_STATE)?.as_deref() == Some("done");
        self.seen.clear();
        self.pending.clear();
        for r in bstore::seen_rows(conn)? {
            self.seen.insert(
                (r.host, r.kind, r.key),
                Entry {
                    first_seen: r.first_seen,
                    last_seen: r.last_seen,
                    origin: r.origin,
                },
            );
        }
        self.hours = bstore::learned_hours(conn)?
            .into_iter()
            .map(hour_index)
            .collect();
        self.pending_hours.clear();
        self.learning_end = None;
        Ok(())
    }

    /// How often logged alert occurrences are folded (tests use zero).
    pub fn set_alert_fold_every(&mut self, d: Duration) {
        self.fold_every = d;
    }

    /// Unfolded alert occurrences wait and the fold interval has passed.
    pub fn fold_due(&self, now: DateTime<Utc>) -> bool {
        self.unfolded && self.last_fold.is_none_or(|l| now >= l + self.fold_every)
    }

    /// The log was found empty (another writer, the hourly volume
    /// evaluation, folded it): nothing is waiting any more.
    pub fn log_found_empty(&mut self, now: DateTime<Utc>) {
        self.unfolded = false;
        self.last_fold = Some(now);
    }

    /// Ends a batch's delta: schedules the alert fold when due.
    pub fn finish_batch(&mut self, now: DateTime<Utc>, out: &mut BaselineDelta) {
        let waiting = self.unfolded || !out.alerts.is_empty();
        if waiting && self.last_fold.is_none_or(|l| now >= l + self.fold_every) {
            out.fold_alerts = true;
            self.last_fold = Some(now);
        }
    }

    /// Seeding (Task 5) done: live observation may alert.
    pub fn seeded(&self) -> bool {
        self.seeded
    }

    /// While seeding runs, checks whether it ended; if so, reloads the
    /// seeded keys and hours (call between batches, nothing pending).
    pub fn refresh_seed(&mut self, conn: &Connection) -> Result<()> {
        if !self.seeded && bstore::meta_get(conn, SEED_STATE)?.as_deref() == Some("done") {
            self.reload(conn)?;
        }
        Ok(())
    }

    /// Learned hours (committed and pending).
    pub fn learned_hours(&self) -> usize {
        self.hours.len() + self.pending_hours.len()
    }

    /// Distinct keys known (committed and pending).
    pub fn keys(&self) -> usize {
        self.seen.len() + self.pending.len()
    }

    /// Feeds one flow. Only dataset `live` is observed. `learn_only`
    /// (a first back-fill, until it has caught up once) never alerts.
    pub fn observe(
        &mut self,
        f: &FlowEv,
        now: DateTime<Utc>,
        learn_only: bool,
        out: &mut BaselineDelta,
    ) {
        if f.dataset != "live" {
            return;
        }
        let settings = Arc::clone(&self.settings);
        let settings = settings.read().unwrap_or_else(|e| e.into_inner());
        let future = f.ts > now + MAX_FUTURE;
        if !future {
            self.learn_hour(f.ts, out);
        }
        let min = settings.min_learning_hours;
        let alerting = !learn_only
            && self.seeded
            && !future
            && now - f.ts < ALERT_MAX_AGE
            && learning_done(self.learned_hours() as u32, min);
        let gate = Gate {
            settings: &settings,
            alerting,
            at: f.ts.min(now),
        };
        out.append = self.seeded;
        if !self.refresh_buf.is_empty() {
            let last = *self.refresh_flushed.get_or_insert(now);
            if self.refresh_buf.len() >= REFRESH_FLUSH_ROWS || now >= last + REFRESH_FLUSH_EVERY {
                out.refreshed.append(&mut self.refresh_buf);
                self.refresh_flushed = Some(now);
            }
        }
        let (obs, scan) = observe_flow(f, &self.nets);
        for o in obs {
            self.observe_one(o, f, &gate, out);
        }
        if let Some(a) = scan {
            self.scan(a.host, a.peer, &a.key, f.ts, &gate, out);
        }
    }

    fn learn_hour(&mut self, ts: DateTime<Utc>, out: &mut BaselineDelta) {
        let h = hour_index(ts);
        if self.learned_hours() >= MAX_LEARNING_HOURS
            || self.hours.contains(&h)
            || self.pending_hours.contains(&h)
        {
            return;
        }
        self.pending_hours.insert(h);
        self.learning_end = None;
        out.learned_hours.push(hour_start(h));
    }

    /// Start of the `min`-th learned hour: hosts first seen from then on
    /// have their own learning window (§6.1).
    fn learning_end(&mut self, min: u32) -> Option<DateTime<Utc>> {
        if let Some((m, end)) = self.learning_end
            && m == min
        {
            return end;
        }
        let n = (min as usize).max(1) - 1;
        let end = if self.learned_hours() > n {
            let mut all: Vec<i64> = self
                .hours
                .iter()
                .chain(&self.pending_hours)
                .copied()
                .collect();
            all.sort_unstable();
            Some(hour_start(all[n]))
        } else {
            None
        };
        self.learning_end = Some((min, end));
        end
    }

    fn entry(&self, k: &SeenKey) -> Option<&Entry> {
        self.seen.get(k).or_else(|| self.pending.get(k))
    }

    /// The host is in its own learning window at `ts`.
    fn host_learning(&mut self, host: u128, ts: DateTime<Utc>, min: u32) -> bool {
        let Some(first) = self
            .entry(&(host, ObsKind::Host, String::new()))
            .map(|e| e.first_seen)
        else {
            return true;
        };
        match self.learning_end(min) {
            Some(end) => first >= end && ts - first < Duration::hours(i64::from(min)),
            None => true,
        }
    }

    fn enabled(s: &BaselineSettings, kind: AlertKind) -> bool {
        s.enabled.get(&kind).copied().unwrap_or(true)
    }

    fn observe_one(&mut self, o: Observation, f: &FlowEv, g: &Gate, out: &mut BaselineDelta) {
        let alert_kind = o.kind.alert_kind();
        let ipv6_host_muted = o.kind == ObsKind::Host
            && !g.settings.new_host_ipv6
            && matches!(u128_to_ip(o.host), std::net::IpAddr::V6(_));
        let may_alert = |st: &mut Self| {
            g.alerting
                && Self::enabled(g.settings, alert_kind)
                && !ipv6_host_muted
                && (o.kind == ObsKind::Host
                    || !st.host_learning(o.host, f.ts, g.settings.min_learning_hours))
        };
        let key: SeenKey = (o.host, o.kind, o.key);
        let known = self
            .seen
            .get_mut(&key)
            .or_else(|| self.pending.get_mut(&key));
        if let Some(e) = known {
            let origin = e.origin;
            let refresh = if key.1 == ObsKind::Host {
                HOST_LAST_SEEN_REFRESH
            } else {
                KEY_LAST_SEEN_REFRESH
            };
            let due = g.at >= e.last_seen + refresh;
            if due {
                e.last_seen = g.at;
                self.refresh_buf.push(SeenRow {
                    host: key.0,
                    kind: key.1,
                    key: key.2.clone(),
                    first_seen: e.first_seen,
                    last_seen: g.at,
                    origin,
                });
            }
            if origin == Origin::Alerted && may_alert(self) {
                out.push_alert(key.0, alert_kind, &key.2, f.ts, self.evidence(f), false);
            }
            return;
        }
        // A miss: record the key; alert if past learning (§6.2).
        let alert = may_alert(self);
        let origin = if alert {
            Origin::Alerted
        } else {
            Origin::Learned
        };
        out.seen.push(SeenRow {
            host: key.0,
            kind: key.1,
            key: key.2.clone(),
            first_seen: g.at,
            last_seen: g.at,
            origin,
        });
        if alert {
            out.push_alert(key.0, alert_kind, &key.2, f.ts, self.evidence(f), true);
        }
        self.pending.insert(
            key,
            Entry {
                first_seen: g.at,
                last_seen: g.at,
                origin,
            },
        );
    }

    fn scan(
        &mut self,
        host: u128,
        peer: u128,
        key: &str,
        ts: DateTime<Utc>,
        g: &Gate,
        out: &mut BaselineDelta,
    ) {
        self.scan_ticks = self.scan_ticks.wrapping_add(1);
        if self.scan_ticks.is_multiple_of(SCAN_PRUNE_EVERY) {
            let cutoff = ts - Duration::minutes(5);
            self.scans.retain(|_, s| s.last.is_some_and(|l| l > cutoff));
        }
        let s = self.scans.entry(host).or_default();
        s.last = s.last.max(Some(ts));
        let n = s.window.push(ts, peer, key);
        let min = g.settings.scan_min_ports as usize;
        if n < min {
            s.alerted = false;
            return;
        }
        // Marked only once it alerts: a scan under way when the learning ends
        // (or when the kind is switched on) is not missed.
        if s.alerted || !(g.alerting && Self::enabled(g.settings, AlertKind::PortScan)) {
            return;
        }
        s.alerted = true;
        let mut targets: Vec<u128> = s.window.pairs().map(|p| p.0).collect();
        targets.sort_unstable();
        targets.dedup();
        let mut ports: Vec<&str> = s.window.pairs().map(|p| p.1.as_str()).collect();
        ports.sort_unstable();
        ports.dedup();
        let mut sample: Vec<&(u128, String)> = s.window.pairs().collect();
        sample.sort_unstable();
        let sample: Vec<Value> = sample
            .into_iter()
            .take(10)
            .map(|(ip, k)| json!({"ip": u128_to_ip(*ip).to_string(), "key": k}))
            .collect();
        let ev = json!({"ports": ports.len(), "targets": targets.len(), "sample": sample});
        out.push_alert(host, AlertKind::PortScan, "", ts, ev, true);
    }

    fn evidence(&self, f: &FlowEv) -> Value {
        json!({
            "ts": f.ts.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            "src_ip": u128_to_ip(f.src_ip).to_string(),
            "src_port": f.src_port,
            "dst_ip": u128_to_ip(f.dst_ip).to_string(),
            "dst_port": f.dst_port,
            "proto": f.proto,
            "app_proto": f.app_proto,
            "bytes_toserver": f.bytes_ts,
            "bytes_toclient": f.bytes_tc,
            "community_id": f.community_id,
            // No in-memory name cache exists on this path, and no DB read
            // is done per flow.
            "peer_names": [],
        })
    }

    /// The batch carrying `delta` committed: its keys and hours are known.
    pub fn on_committed(&mut self, delta: &BaselineDelta) {
        for r in &delta.seen {
            let k = (r.host, r.kind, r.key.clone());
            match self.pending.remove(&k) {
                Some(e) => {
                    self.seen.insert(k, e);
                }
                None => {
                    self.seen.entry(k).or_insert(Entry {
                        first_seen: r.first_seen,
                        last_seen: r.last_seen,
                        origin: r.origin,
                    });
                }
            }
        }
        if delta.fold_alerts {
            self.unfolded = false;
        } else if !delta.alerts.is_empty() {
            self.unfolded = true;
        }
        for h in &delta.learned_hours {
            let h = hour_index(*h);
            self.pending_hours.remove(&h);
            self.hours.insert(h);
        }
        self.learning_end = None;
    }

    /// The commit failed: pending keys and hours are dropped. The batch is
    /// retried as is, and [`on_committed`](Self::on_committed) then learns
    /// them from its delta.
    pub fn on_failed(&mut self) {
        self.pending.clear();
        self.pending_hours.clear();
        self.learning_end = None;
    }
}

fn hour_index(t: DateTime<Utc>) -> i64 {
    t.timestamp().div_euclid(3600)
}

fn hour_start(h: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(h * 3600, 0).single().expect("in range")
}
