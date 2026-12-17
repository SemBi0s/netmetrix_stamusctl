//! Hourly volume profiles, spikes and silences (spec §6.3), accepting a
//! volume alert (§6.4, ruling R2) and the baseline's own retention (§6.4,
//! §7).
//!
//! **Event time.** An hour `H` is evaluated once the collector, caught up,
//! has committed live lines up to `H + 1h + HOUR_GRACE`
//! ([`HealthCounters::caught_up_through`](crate::health::HealthCounters::caught_up_through),
//! ruling R1), and the wall clock is past `H + 1h` (a sensor clock ahead of
//! ours must not close an hour early). Evaluated hours are recorded in
//! `baseline_hours_done`, in the transaction that writes the hour's
//! profiles and alerts: a restart neither skips nor repeats one.
//!
//! **Lock.** Each hour is one short transaction ([`evaluate_next_hour`]);
//! the maintenance loop takes the store lock per hour (ruling R17).
//!
//! **Profiles** (`baseline_volume`): per internal host (key `''`) and per
//! (host, served port) (key `tcp/445`, the host's `service` keys in
//! `baseline_seen`), per hour of day (UTC), the last [`HISTORY`] hourly
//! values of bytes and flows. A key with a profile but no traffic this hour
//! gets a 0. A value that raised an alert stays out of the history until
//! the alert is accepted ([`accept_value`]); a value seen while not alerting
//! (learning, an hour older than 24 h, a disabled kind) enters it.
//!
//! **Outage**: an hour without any live flow, with live flows in fewer
//! than [`MIN_COVERED_MINUTES`] of its minutes while the same hour
//! [`COVERAGE_REFERENCE`] before had them in at least as many (Suricata
//! stopped or restarted while `eve.json` stayed in place, on a network busy
//! enough to fill its minutes; read from `host_1m`), or
//! overlapping an interval during which `eve.json` was missing
//! (`baseline_eve_missing`, written by the collector, kept across
//! restarts; ruling R22), is marked done and skipped: no silence, nothing
//! enters the profiles.
//!
//! **Mass silence**: when more than [`MASS_SILENCE_PCT`] % of the regular
//! hosts (those whose history allows a silence), and at least
//! [`MASS_SILENCE_MIN_HOSTS`], would be silent in the same hour, the
//! sensor lost part of the traffic: no silence is raised and the hour
//! stays out of the profiles (logged).
//!
//! **Accept** ([`accept_value`], ruling R21): the alert's values enter the
//! history and a [`REBASELINE`] window opens for its (host, key): every
//! hour evaluated in it enters the history and raises nothing, so a lasting
//! level shift becomes normal for all 24 hours of the day.
//!
//! An hour failing [`MAX_HOUR_FAILURES`] times in a row is given up
//! ([`evaluate_step`]).
//!
//! Alerts go through `baseline_alert_log` and [`fold_alerts`] in the same
//! transaction (rulings R14–R16): one open alert per (host, kind, key), a
//! repeat after `traitee` opens a new one (volume kinds recur).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, DurationRound, NaiveDate, NaiveTime, TimeZone, Timelike, Utc};
use duckdb::types::Value as DbValue;
use duckdb::{Connection, OptionalExt, Transaction, appender_params_from_iter, params};
use netmap_types::{AlertKind, BaselineSettings};
use serde_json::{Value, json};

use super::rules::{silence, spike};
use super::state::{ALERT_MAX_AGE, AlertUpsert, SEED_STATE};
use super::store::{self as bstore, fold_alerts, kind_str, log_alerts};
use crate::net::u128_to_ip;
use crate::store::ts;

/// Rollups of an hour are final this long after its end: the archive's
/// grace for live days (flows are logged when they time out, after their
/// last packet).
pub const HOUR_GRACE: Duration = Duration::minutes(10);
/// After an accepted volume alert, this many evaluated hours of its key
/// enter the history and raise nothing (ruling R21).
pub const REBASELINE: Duration = Duration::hours(24);
/// Values kept per (host, key, hour of day): about two weeks.
pub const HISTORY: usize = 14;

/// An hour whose live flows fall in fewer of its minutes than this is a
/// partial outage, when the same hour [`COVERAGE_REFERENCE`] before
/// reached it (a quiet network, or the quiet nights of one busy by day, is
/// not judged by this). Nor is an hour without any `host_1m` row (minute
/// rollups already dropped by retention).
pub const MIN_COVERED_MINUTES: i64 = 50;
/// How far back the hour [`MIN_COVERED_MINUTES`] compares with is: the
/// same hour of the day before.
pub const COVERAGE_REFERENCE: Duration = Duration::hours(24);
/// Silent regular hosts in one hour, in percent of them, above which the
/// hour raises no silence (a partial sensor outage)…
pub const MASS_SILENCE_PCT: usize = 10;
/// …provided at least this many are silent (on a small network one or
/// two silent hosts still alert).
pub const MASS_SILENCE_MIN_HOSTS: usize = 3;

/// `silent` of `regular` hosts silent in one hour is a mass silence.
pub fn mass_silence(silent: usize, regular: usize) -> bool {
    silent >= MASS_SILENCE_MIN_HOSTS && silent * 100 > regular * MASS_SILENCE_PCT
}

/// Ready hours looked at per transaction: bounds the lock time of a long
/// run of outage hours (or of the first run on an older install).
pub const WINDOW_HOURS: i64 = 168;

/// What [`evaluate_next_hour`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HourStep {
    /// Live flows were found in this hour: profiles updated, alerts raised
    /// if any (outage hours before it may have been skipped in the same
    /// transaction).
    Evaluated(DateTime<Utc>),
    /// Only outage hours (no live flow at all) were found: `hours` of them,
    /// up to `last`, marked done, nothing else.
    Skipped { last: DateTime<Utc>, hours: usize },
    /// This hour failed [`MAX_HOUR_FAILURES`] times in a row: marked done
    /// without evaluation, so the hours after it are not blocked.
    GaveUp(DateTime<Utc>),
}

/// Consecutive failures of one hour before it is given up.
pub const MAX_HOUR_FAILURES: u32 = 3;

/// Failures of the hour [`evaluate_step`] tried last (kept across calls).
#[derive(Debug, Clone, Default)]
pub struct Retries {
    hour: Option<DateTime<Utc>>,
    failures: u32,
}

/// [`evaluate_next_hour`], giving an hour up after [`MAX_HOUR_FAILURES`]
/// consecutive failures (logged).
pub fn evaluate_step(
    conn: &mut Connection,
    settings: &BaselineSettings,
    caught_up_through: DateTime<Utc>,
    now: DateTime<Utc>,
    retries: &mut Retries,
) -> Result<Option<HourStep>> {
    match evaluate_next_hour(conn, settings, caught_up_through, now) {
        Ok(step) => {
            *retries = Retries::default();
            Ok(step)
        }
        Err(e) => {
            let Some(&HourFailed(h)) = e.downcast_ref::<HourFailed>() else {
                return Err(e);
            };
            if retries.hour == Some(h) {
                retries.failures += 1;
            } else {
                *retries = Retries {
                    hour: Some(h),
                    failures: 1,
                };
            }
            if retries.failures < MAX_HOUR_FAILURES {
                return Err(e);
            }
            tracing::warn!(hour = %h, "volume hour failed {MAX_HOUR_FAILURES} times, given up: {e:#}");
            conn.execute(
                "INSERT INTO baseline_hours_done (hour) VALUES (?) ON CONFLICT DO NOTHING",
                [ts(h)],
            )?;
            *retries = Retries::default();
            Ok(Some(HourStep::GaveUp(h)))
        }
    }
}

/// Error context naming the hour an [`evaluate_next_hour`] failure is
/// counted against (the hour evaluated, or the window start when finding
/// it failed).
#[derive(Debug, Clone, Copy)]
struct HourFailed(DateTime<Utc>);

impl std::fmt::Display for HourFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "evaluating the volume of {}", self.0)
    }
}

/// Evaluates every ready hour, oldest first, each in its own transaction.
/// Returns the hours evaluated (outage hours skipped are not counted).
pub fn evaluate_ready_hours(
    conn: &mut Connection,
    settings: &BaselineSettings,
    caught_up_through: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<usize> {
    let mut n = 0;
    while let Some(step) = evaluate_next_hour(conn, settings, caught_up_through, now)? {
        if matches!(step, HourStep::Evaluated(_)) {
            n += 1;
        }
    }
    Ok(n)
}

/// One transaction: the outage hours before the next ready hour holding
/// live flows are marked done, then that hour is evaluated. Looks at
/// [`WINDOW_HOURS`] ready hours at most. `None` when no hour is ready.
/// Hours are considered from the first learned hour on (the baseline's own
/// start), and while seeding runs from its boundary on (older hours are the
/// seeder's, [`super::seed`]).
pub fn evaluate_next_hour(
    conn: &mut Connection,
    settings: &BaselineSettings,
    caught_up_through: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Option<HourStep>> {
    let tx = conn.transaction()?;
    let Some((from, to)) = ready_window(&tx, caught_up_through, now)? else {
        return Ok(None);
    };
    let dir = data_dir(&tx)?;
    let cold = cold_days(&tx, from, to).context(HourFailed(from))?;
    let next = next_hour_with_flows(&tx, &dir, from, to, &cold).context(HourFailed(from))?;
    // Not done and without a live flow (outage hours), or in cold storage.
    let skip_to = next.map_or(to, |h| h - Duration::hours(1));
    log_cold_hours(&cold, from, skip_to);
    let skipped = if skip_to >= from {
        tx.execute(
            "INSERT INTO baseline_hours_done (hour)
             SELECT to_timestamp(s) FROM range(?, ?, 3600) AS r(s)
             WHERE s NOT IN (SELECT epoch(hour)::BIGINT FROM baseline_hours_done
                             WHERE hour >= ? AND hour <= ?)",
            params![
                from.timestamp(),
                skip_to.timestamp() + 1,
                ts(from),
                ts(skip_to)
            ],
        )?
    } else {
        0
    };
    let step = match next {
        Some(h) => {
            evaluate_hour(&tx, &dir, settings, h, now).context(HourFailed(h))?;
            tx.execute("INSERT INTO baseline_hours_done (hour) VALUES (?)", [ts(h)])?;
            HourStep::Evaluated(h)
        }
        None => HourStep::Skipped {
            last: skip_to,
            hours: skipped,
        },
    };
    tx.commit().context("committing a volume hour")?;
    Ok(Some(step))
}

/// `[first, last]`: the oldest ready hour not done (from the first learned
/// hour on, and from the seed boundary on while seeding runs), and the last
/// ready hour, at most [`WINDOW_HOURS`] later. An hour `H` is ready when
/// `H + 1h + HOUR_GRACE <= caught_up_through` and `H + 1h <= now`.
fn ready_window(
    conn: &Connection,
    caught_up_through: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Option<(DateTime<Utc>, DateTime<Utc>)>> {
    let Some(mut first) = bstore::learned_hours(conn)?.into_iter().next() else {
        return Ok(None);
    };
    // While seeding runs, the hours before its boundary are the seeder's.
    if let Some(until) = super::seed::boundary(conn)? {
        first = first.max(until);
    }
    let limit = (caught_up_through - HOUR_GRACE).min(now) - Duration::hours(1);
    let last = limit.duration_trunc(Duration::hours(1))?;
    if last < first {
        return Ok(None);
    }
    let h: Option<i64> = conn
        .query_row(
            "SELECT min(s) FROM range(?, ?, 3600) AS r(s)
             WHERE s NOT IN (SELECT epoch(hour)::BIGINT FROM baseline_hours_done
                             WHERE hour >= ? AND hour <= ?)",
            params![first.timestamp(), last.timestamp() + 1, ts(first), ts(last)],
            |r| r.get(0),
        )
        .context("finding the next volume hour")?;
    let Some(from) = h.and_then(|s| Utc.timestamp_opt(s, 0).single()) else {
        return Ok(None);
    };
    Ok(Some((
        from,
        last.min(from + Duration::hours(WINDOW_HOURS - 1)),
    )))
}

/// The oldest hour of `[from, to]` not done that holds live flows in at
/// least [`MIN_COVERED_MINUTES`] of its minutes. Hours with live flows in
/// fewer are partial outages (logged; the caller marks them done).
fn next_hour_with_flows(
    tx: &Transaction,
    dir: &std::path::Path,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    cold: &BTreeSet<NaiveDate>,
) -> Result<Option<DateTime<Utc>>> {
    let (sql, mut p) = crate::store::scan_sql_warm(
        tx,
        dir,
        "host_1h",
        "live",
        from.date_naive(),
        to.date_naive(),
    )?;
    p.extend([ts(from), ts(to), ts(from), ts(to)]);
    let hours: Vec<i64> = tx
        .prepare(&format!(
            "SELECT DISTINCT epoch(bucket)::BIGINT FROM ({sql}) AS s
             WHERE bucket >= ? AND bucket <= ? AND flows_out > 0
               -- eve.json missing during part of the hour: an outage (R22)
               AND NOT EXISTS (SELECT 1 FROM baseline_eve_missing AS m
                               WHERE m.start_ts < bucket + INTERVAL 1 HOUR
                                 AND coalesce(m.end_ts, 'infinity'::TIMESTAMPTZ) > bucket)
               AND bucket NOT IN (SELECT hour FROM baseline_hours_done
                                  WHERE hour >= ? AND hour <= ?)
             ORDER BY 1"
        ))?
        .query_map(duckdb::params_from_iter(p), |r| r.get(0))?
        .collect::<duckdb::Result<_>>()
        .context("finding the next hour with live flows")?;
    for s in hours {
        let Some(h) = Utc.timestamp_opt(s, 0).single() else {
            continue;
        };
        // Late rows next to a cold file: the hour is incomplete without it.
        if cold.contains(&h.date_naive()) {
            continue;
        }
        let minutes = live_minutes(tx, dir, h)?;
        if minutes == 0 || minutes >= MIN_COVERED_MINUTES {
            return Ok(Some(h));
        }
        // Rare on a busy network; a quiet one has small minute tables.
        let reference = live_minutes(tx, dir, h - COVERAGE_REFERENCE)?;
        if reference < MIN_COVERED_MINUTES {
            return Ok(Some(h));
        }
        tracing::info!(hour = %h, minutes, reference,
            "volume hour with live flows in few minutes: skipped as an outage");
    }
    Ok(None)
}

/// The days of `[from, to]` whose `host_1h` or `conv_1h` rows are (partly)
/// in cold storage (`conv_1h` days are packed before `host_1h` ones). The
/// baseline never unpacks them ([`crate::store::scan_sql_warm`]): their
/// hours are marked done, unevaluated.
fn cold_days(
    tx: &Transaction,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<BTreeSet<NaiveDate>> {
    tx.prepare(
        "SELECT DISTINCT day::VARCHAR FROM archive_parts WHERE table_name IN ('host_1h', 'conv_1h') \
         AND dataset = 'live' AND cold AND day BETWEEN ?::DATE AND ?::DATE",
    )?
    .query_map(
        params![from.date_naive().to_string(), to.date_naive().to_string()],
        |r| r.get::<_, String>(0),
    )?
    .map(|d| Ok(NaiveDate::parse_from_str(&d?, "%Y-%m-%d")?))
    .collect::<Result<_>>()
    .context("listing cold days")
}

/// Logs the hours of `[from, to]` (being marked done) that fall on a cold
/// day, once per day.
fn log_cold_hours(cold: &BTreeSet<NaiveDate>, from: DateTime<Utc>, to: DateTime<Utc>) {
    for &day in cold {
        let start = Utc.from_utc_datetime(&day.and_time(NaiveTime::MIN));
        let (first, last) = (start.max(from), (start + Duration::hours(23)).min(to));
        if first <= last {
            tracing::info!(%day, first = %first, last = %last,
                hours = (last - first).num_hours() + 1,
                "hour data is in cold storage; not evaluated");
        }
    }
}

/// The minutes of hour `h` holding live flows (`host_1m` buckets).
fn live_minutes(tx: &Transaction, dir: &std::path::Path, h: DateTime<Utc>) -> Result<i64> {
    let (sql, mut p) =
        crate::store::scan_sql_warm(tx, dir, "host_1m", "live", h.date_naive(), h.date_naive())?;
    p.extend([ts(h), ts(h + Duration::hours(1))]);
    tx.query_row(
        &format!(
            "SELECT count(DISTINCT bucket) FROM ({sql}) AS s WHERE bucket >= ? AND bucket < ?"
        ),
        duckdb::params_from_iter(p),
        |r| r.get(0),
    )
    .context("counting the live minutes of an hour")
}

/// The directory holding `netmap.duckdb` (archive parts are relative to it).
fn data_dir(conn: &Connection) -> Result<PathBuf> {
    let path: Option<String> = conn.query_row(
        "SELECT path FROM duckdb_databases() WHERE database_name = current_database()",
        [],
        |r| r.get(0),
    )?;
    Ok(path
        .map(PathBuf::from)
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_default())
}

/// `(bytes, flows)` of one hour, or a history.
#[derive(Debug, Clone, Default, PartialEq)]
struct Series {
    bytes: Vec<u64>,
    flows: Vec<u64>,
}

impl Series {
    fn push(&mut self, bytes: u64, flows: u64) {
        self.bytes.push(bytes);
        self.flows.push(flows);
        for v in [&mut self.bytes, &mut self.flows] {
            let extra = v.len().saturating_sub(HISTORY);
            v.drain(..extra);
        }
    }
}

type Key = (u128, String);

/// Global and per-host learning (§6.1) and the other alert gates.
struct Gates {
    /// Seeded, past global learning at `H`, `H` not older than 24 h.
    alerting: bool,
    /// Start of the hour that ended global learning.
    learning_end: Option<DateTime<Utc>>,
    min_hours: i64,
    /// `first_seen` of every known (internal) host.
    hosts: HashMap<u128, DateTime<Utc>>,
}

impl Gates {
    fn load(
        conn: &Connection,
        s: &BaselineSettings,
        h: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Gates> {
        let learned = bstore::learned_hours(conn)?;
        let min = s.min_learning_hours as usize;
        let global_done = learned.iter().filter(|t| **t <= h).count() >= min;
        let seeded = bstore::meta_get(conn, SEED_STATE)?.as_deref() == Some("done");
        let recent = now - (h + Duration::hours(1)) < ALERT_MAX_AGE;
        let mut hosts = HashMap::new();
        let mut st = conn
            .prepare("SELECT host, epoch_us(first_seen) FROM baseline_seen WHERE kind = 'host'")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, u128>(0)?, r.get::<_, i64>(1)?)))?;
        for r in rows {
            let (host, us) = r?;
            hosts.insert(
                host,
                DateTime::from_timestamp_micros(us).unwrap_or_default(),
            );
        }
        Ok(Gates {
            alerting: seeded && global_done && recent,
            learning_end: learned.get(min.max(1) - 1).copied(),
            min_hours: i64::from(s.min_learning_hours),
            hosts,
        })
    }

    /// The host may alert at `h`: known, and not in its own learning window.
    fn host_may_alert(&self, host: u128, h: DateTime<Utc>) -> bool {
        let (Some(first), Some(end)) = (self.hosts.get(&host), self.learning_end) else {
            return false;
        };
        !(*first >= end && h - *first < Duration::hours(self.min_hours))
    }
}

fn enabled(s: &BaselineSettings, k: AlertKind) -> bool {
    s.enabled.get(&k).copied().unwrap_or(true)
}

/// Evaluates hour `h`, known to hold live flows: spikes, silences,
/// profiles, alerts.
fn evaluate_hour(
    tx: &Transaction,
    dir: &std::path::Path,
    s: &BaselineSettings,
    h: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<()> {
    let day = h.date_naive();
    let (host_sql, host_params) =
        crate::store::scan_sql_warm(tx, dir, "host_1h", "live", day, day)?;
    let (conv_sql, conv_params) =
        crate::store::scan_sql_warm(tx, dir, "conv_1h", "live", day, day)?;
    let gates = Gates::load(tx, s, h, now)?;

    // Hosts of the hour; only known (internal) ones get a profile.
    let mut p = host_params.clone();
    p.push(ts(h));
    let mut st = tx.prepare(&format!(
        "SELECT ip, sum(bytes_out + bytes_in)::UBIGINT, sum(flows_out + flows_in)::UBIGINT
         FROM ({host_sql}) AS s WHERE bucket = ? GROUP BY ip"
    ))?;
    let rows = st.query_map(duckdb::params_from_iter(p), |r| {
        Ok((
            r.get::<_, u128>(0)?,
            r.get::<_, u64>(1)?,
            r.get::<_, u64>(2)?,
        ))
    })?;
    let mut observed: BTreeMap<Key, (u64, u64)> = BTreeMap::new();
    for r in rows {
        let (ip, bytes, flows) = r?;
        if gates.hosts.contains_key(&ip) {
            observed.insert((ip, String::new()), (bytes, flows));
        }
    }

    // Served ports: the host is the flow's server (dst) and the port one of
    // its `service` keys (successful, not dynamic; §5, ruling R13).
    let mut p = conv_params.clone();
    p.push(ts(h));
    let mut st = tx.prepare(&format!(
        "SELECT s.dst_ip, b.key, sum(s.bytes_ts + s.bytes_tc)::UBIGINT, sum(s.flows)::UBIGINT
         FROM ({conv_sql}) AS s
         JOIN baseline_seen AS b ON b.host = s.dst_ip AND b.kind = 'service'
              AND b.key = lower(s.proto) || '/' || s.dst_port::VARCHAR
         WHERE s.bucket = ? AND s.dst_port IS NOT NULL
         GROUP BY s.dst_ip, b.key"
    ))?;
    let rows = st.query_map(duckdb::params_from_iter(p), |r| {
        Ok((
            r.get::<_, u128>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, u64>(2)?,
            r.get::<_, u64>(3)?,
        ))
    })?;
    for r in rows {
        let (ip, key, bytes, flows) = r?;
        observed.insert((ip, key), (bytes, flows));
    }

    let hod = h.hour() as u8;
    let (prev, next) = ((hod + 23) % 24, (hod + 1) % 24);
    let mut profiles: HashMap<u8, HashMap<Key, Series>> = HashMap::new();
    let mut st = tx.prepare(
        "SELECT host, key, hour, bytes, flows FROM baseline_volume WHERE hour IN (?, ?, ?)",
    )?;
    let rows = st.query_map(params![hod, prev, next], |r| {
        Ok((
            r.get::<_, u128>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, u8>(2)?,
            r.get::<_, DbValue>(3)?,
            r.get::<_, DbValue>(4)?,
        ))
    })?;
    for r in rows {
        let (host, key, hour, bytes, flows) = r?;
        let series = Series {
            bytes: list_u64(bytes),
            flows: list_u64(flows),
        };
        profiles
            .entry(hour)
            .or_default()
            .insert((host, key), series);
    }
    let mut current = profiles.remove(&hod).unwrap_or_default();
    let empty = HashMap::new();
    let neighbours = [
        profiles.get(&prev).unwrap_or(&empty),
        profiles.get(&next).unwrap_or(&empty),
    ];

    // Keys in an accepted alert's rebaseline window (R21).
    let mut rebaseline = BTreeSet::new();
    let mut st = tx.prepare("SELECT host, key FROM baseline_rebaseline WHERE until > ?")?;
    let rows = st.query_map([ts(h)], |r| {
        Ok((r.get::<_, u128>(0)?, r.get::<_, String>(1)?))
    })?;
    for r in rows {
        rebaseline.insert(r?);
    }

    // Mass silence: a partial sensor outage, not that many hosts going quiet.
    let (mut regular, mut quiet) = (0, 0);
    for (key, hist) in &current {
        if key.1.is_empty() && silence(0, &hist.flows, s.silence_min_flows) {
            regular += 1;
            if observed.get(key).is_none_or(|&(_, f)| f == 0) {
                quiet += 1;
            }
        }
    }
    let mass = mass_silence(quiet, regular);
    if mass {
        tracing::warn!(hour = %h, silent = quiet, regular,
            "volume hour with many silent hosts: no silence raised, kept out of the profiles");
    }

    let keys: BTreeSet<Key> = observed.keys().chain(current.keys()).cloned().collect();
    let mut alerts = Vec::new();
    for key in keys {
        let (bytes, flows) = observed.get(&key).copied().unwrap_or((0, 0));
        let hist = current.entry(key.clone()).or_default();
        let near = |f: fn(&Series) -> &Vec<u64>| -> Vec<u64> {
            neighbours
                .iter()
                .filter_map(|m| m.get(&key))
                .flat_map(|x| f(x).iter().copied())
                .collect()
        };
        let by_bytes = spike(
            bytes,
            &hist.bytes,
            &near(|x| &x.bytes),
            s.spike_factor,
            s.spike_floor_bytes,
        );
        let by_flows = spike(
            flows,
            &hist.flows,
            &near(|x| &x.flows),
            s.spike_factor,
            s.spike_floor_flows,
        );
        let host_active = observed
            .get(&(key.0, String::new()))
            .is_some_and(|&(_, f)| f > 0);
        let silent = !mass
            && silence(flows, &hist.flows, s.silence_min_flows)
            && (key.1.is_empty() || host_active);
        let found = if let Some((lo, hi)) = by_bytes {
            Some((AlertKind::VolumeSpike, bytes_range(lo, hi)))
        } else if let Some((lo, hi)) = by_flows {
            Some((AlertKind::VolumeSpike, flows_range(lo, hi)))
        } else if silent {
            let lo = hist.flows.iter().copied().min().unwrap_or(0);
            let hi = hist.flows.iter().copied().max().unwrap_or(0);
            Some((AlertKind::VolumeSilence, flows_range(lo, hi)))
        } else {
            None
        };
        match found {
            Some((kind, expected))
                if gates.alerting
                    && enabled(s, kind)
                    && gates.host_may_alert(key.0, h)
                    && !rebaseline.contains(&key) =>
            {
                let peers = if flows > 0 {
                    top_peers(tx, &conv_sql, &conv_params, h, &key)?
                } else {
                    Vec::new()
                };
                let ev = json!({
                    "hour": h.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    "observed_bytes": bytes,
                    "observed_flows": flows,
                    "expected": expected,
                    "top_peers": peers,
                });
                alerts.push(AlertUpsert {
                    host: key.0,
                    kind,
                    key: key.1.clone(),
                    first_at: h,
                    at: h,
                    count: 1,
                    first_evidence: ev.clone(),
                    evidence: ev,
                    // Recurring kinds (R14): may open a new alert.
                    may_open: true,
                    // The range only: the web localises the evidence hour.
                    expected: Some(expected),
                });
            }
            // An alerting outlier stays out of the history until accepted;
            // in a rebaseline window every value enters it.
            _ => hist.push(bytes, flows),
        }
    }
    if !mass {
        write_hour_profiles(tx, hod, &current)?;
    }
    if !alerts.is_empty() {
        log_alerts(tx, &alerts)?;
        fold_alerts(tx, now)?;
    }
    Ok(())
}

/// Replaces the profiles of hour of day `hod` with `rows`.
fn write_hour_profiles(tx: &Transaction, hod: u8, rows: &HashMap<Key, Series>) -> Result<()> {
    tx.execute("DELETE FROM baseline_volume WHERE hour = ?", [hod])?;
    let mut app = tx.appender("baseline_volume")?;
    for ((host, key), s) in rows {
        if s.flows.is_empty() {
            continue;
        }
        app.append_row(appender_params_from_iter(profile_row(*host, key, hod, s)))?;
    }
    app.flush().context("writing volume profiles")?;
    Ok(())
}

fn profile_row(host: u128, key: &str, hod: u8, s: &Series) -> [DbValue; 5] {
    let list = |v: &[u64]| DbValue::List(v.iter().map(|x| DbValue::UBigInt(*x)).collect());
    [
        DbValue::UHugeInt(host),
        DbValue::Text(key.to_owned()),
        DbValue::UTinyInt(hod),
        list(&s.bytes),
        list(&s.flows),
    ]
}

fn list_u64(v: DbValue) -> Vec<u64> {
    match v {
        DbValue::List(items) => items
            .into_iter()
            .filter_map(|x| match x {
                DbValue::UBigInt(n) => Some(n),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The 3 peers that moved the most bytes with the key's traffic in `h`:
/// any peer for the host level, the clients for a served port.
fn top_peers(
    tx: &Transaction,
    conv_sql: &str,
    conv_params: &[DbValue],
    h: DateTime<Utc>,
    (host, key): &Key,
) -> Result<Vec<String>> {
    let host_s = host.to_string();
    let (sql, mut p) = if key.is_empty() {
        let mut p = vec![DbValue::Text(host_s.clone())];
        p.extend(conv_params.iter().cloned());
        p.extend([ts(h), DbValue::Text(host_s.clone()), DbValue::Text(host_s)]);
        (
            format!(
                "SELECT CASE WHEN s.src_ip = ?::UHUGEINT THEN s.dst_ip ELSE s.src_ip END AS peer,
                        sum(s.bytes_ts + s.bytes_tc) AS b
                 FROM ({conv_sql}) AS s
                 WHERE s.bucket = ? AND (s.src_ip = ?::UHUGEINT OR s.dst_ip = ?::UHUGEINT)
                 GROUP BY peer ORDER BY b DESC, peer LIMIT 3"
            ),
            p,
        )
    } else {
        let mut p = conv_params.to_vec();
        p.extend([ts(h), DbValue::Text(host_s), DbValue::Text(key.clone())]);
        (
            format!(
                "SELECT s.src_ip AS peer, sum(s.bytes_ts + s.bytes_tc) AS b
                 FROM ({conv_sql}) AS s
                 WHERE s.bucket = ? AND s.dst_ip = ?::UHUGEINT
                   AND lower(s.proto) || '/' || s.dst_port::VARCHAR = ?
                 GROUP BY peer ORDER BY b DESC, peer LIMIT 3"
            ),
            p,
        )
    };
    let mut st = tx.prepare(&sql)?;
    let peers = st
        .query_map(duckdb::params_from_iter(p.drain(..)), |r| {
            r.get::<_, u128>(0)
        })?
        .map(|r| r.map(|ip| u128_to_ip(ip).to_string()))
        .collect::<Result<_, _>>()?;
    Ok(peers)
}

/// `2–4 Mo`, `10 Mo` (decimal units, French).
fn bytes_range(lo: u64, hi: u64) -> String {
    const UNITS: [&str; 5] = ["o", "ko", "Mo", "Go", "To"];
    let mut i = 0;
    let mut div = 1f64;
    while i + 1 < UNITS.len() && hi as f64 >= div * 1000.0 {
        div *= 1000.0;
        i += 1;
    }
    let f = |v: u64| {
        let x = v as f64 / div;
        let tenths = (x * 10.0).round() / 10.0;
        if x < 10.0 && tenths.fract() != 0.0 {
            format!("{tenths:.1}").replace('.', ",")
        } else {
            format!("{}", x.round())
        }
    };
    if f(lo) == f(hi) {
        format!("{} {}", f(hi), UNITS[i])
    } else {
        format!("{}–{} {}", f(lo), f(hi), UNITS[i])
    }
}

/// `40–60 flux`.
fn flows_range(lo: u64, hi: u64) -> String {
    if lo == hi {
        format!("{hi} flux")
    } else {
        format!("{lo}–{hi} flux")
    }
}

/// Accepting a volume alert as normal (§6.4): each hour of its evidence
/// (first and latest) enters the profile it was kept out of, and a
/// [`REBASELINE`] window opens for its (host, key) (ruling R21). A no-op for
/// other kinds, an unknown id, or an alert already `acceptee` (call it
/// before setting the status). Task 6's accept route calls it in its write
/// transaction (ruling R2).
pub fn accept_value(tx: &Transaction, alert_id: i64) -> Result<()> {
    let row = tx
        .query_row(
            "SELECT host, kind, key, status, evidence FROM baseline_alerts WHERE id = ?",
            [alert_id],
            |r| {
                Ok((
                    r.get::<_, u128>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((host, kind, key, status, evidence)) = row else {
        return Ok(());
    };
    let volume = [AlertKind::VolumeSpike, AlertKind::VolumeSilence]
        .into_iter()
        .any(|k| kind_str(k) == kind);
    if !volume || status == "acceptee" {
        return Ok(());
    }
    let evidence: Vec<Value> = serde_json::from_str(evidence.as_deref().unwrap_or("[]"))
        .with_context(|| format!("evidence of alert {alert_id}"))?;
    let mut hours = BTreeSet::new();
    for ev in &evidence {
        let Some(hour) = ev["hour"]
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        else {
            continue;
        };
        if !hours.insert(hour) {
            continue;
        }
        let bytes = ev["observed_bytes"].as_u64().unwrap_or(0);
        let flows = ev["observed_flows"].as_u64().unwrap_or(0);
        push_value(tx, host, &key, hour.hour() as u8, bytes, flows)?;
    }
    // R21: the next 24 evaluated hours of the key are the new normal. The
    // window starts at the newer of the alert's latest hour and the latest
    // hour evaluated (event time).
    let latest = hours.iter().max().map(|t| t.with_timezone(&Utc));
    let done: Option<i64> = tx.query_row(
        "SELECT epoch(max(hour))::BIGINT FROM baseline_hours_done",
        [],
        |r| r.get(0),
    )?;
    let done = done.and_then(|s| Utc.timestamp_opt(s, 0).single());
    if let Some(anchor) = latest.max(done) {
        let until = anchor + Duration::hours(1) + REBASELINE;
        tx.execute(
            "INSERT INTO baseline_rebaseline (host, key, until) VALUES (?::UHUGEINT, ?, ?)
             ON CONFLICT (host, key) DO UPDATE SET until = greatest(until, EXCLUDED.until)",
            params![host.to_string(), key, ts(until)],
        )?;
    }
    Ok(())
}

/// Appends one value to the (host, key, hour of day) history.
fn push_value(
    tx: &Transaction,
    host: u128,
    key: &str,
    hod: u8,
    bytes: u64,
    flows: u64,
) -> Result<()> {
    let host_s = host.to_string();
    let mut series = tx
        .query_row(
            "SELECT bytes, flows FROM baseline_volume WHERE host = ?::UHUGEINT AND key = ? AND hour = ?",
            params![host_s, key, hod],
            |r| {
                Ok(Series {
                    bytes: list_u64(r.get(0)?),
                    flows: list_u64(r.get(1)?),
                })
            },
        )
        .optional()?
        .unwrap_or_default();
    series.push(bytes, flows);
    tx.execute(
        "DELETE FROM baseline_volume WHERE host = ?::UHUGEINT AND key = ? AND hour = ?",
        params![host_s, key, hod],
    )?;
    let mut app = tx.appender("baseline_volume")?;
    app.append_row(appender_params_from_iter(profile_row(
        host, key, hod, &series,
    )))?;
    app.flush()?;
    Ok(())
}

/// The baseline's daily retention (§6.4): alerts whose last occurrence is
/// older than `alert_retention_days` are deleted; a host whose `last_seen`
/// is older than `baseline_forget_days` is forgotten (all its
/// `baseline_seen` keys and volume profiles), so it would be new again.
/// Nothing is forgotten while seeding runs: it writes the oldest days
/// first and moves `last_seen` forward late, so the hosts it has seeded so
/// far look long unseen until it ends.
/// Returns (alerts deleted, hosts forgotten).
pub fn baseline_retention(
    conn: &mut Connection,
    s: &BaselineSettings,
    now: DateTime<Utc>,
) -> Result<(usize, usize)> {
    let alerts_before = ts(now - Duration::days(i64::from(s.alert_retention_days)));
    let seen_before = ts(now - Duration::days(i64::from(s.baseline_forget_days)));
    let tx = conn.transaction()?;
    let alerts = tx.execute(
        "DELETE FROM baseline_alerts WHERE last_ts < ?",
        [&alerts_before],
    )?;
    let seeded = bstore::meta_get(&tx, SEED_STATE)?.as_deref() == Some("done");
    let mut hosts = 0;
    if seeded {
        tx.execute_batch("CREATE OR REPLACE TEMP TABLE forget_hosts (host UHUGEINT)")?;
        hosts = tx.execute(
            "INSERT INTO temp.forget_hosts
             SELECT host FROM baseline_seen WHERE kind = 'host' AND last_seen < ?",
            [&seen_before],
        )?;
        tx.execute_batch(
            "DELETE FROM baseline_volume WHERE host IN (SELECT host FROM temp.forget_hosts);
             DELETE FROM baseline_seen WHERE host IN (SELECT host FROM temp.forget_hosts);
             DELETE FROM baseline_rebaseline WHERE host IN (SELECT host FROM temp.forget_hosts);
             DROP TABLE temp.forget_hosts;",
        )?;
    }
    // Expired rebaseline windows; closed eve.json-missing intervals of
    // hours long evaluated.
    tx.execute(
        "DELETE FROM baseline_rebaseline WHERE until < ?",
        [ts(now - Duration::days(1))],
    )?;
    tx.execute(
        "DELETE FROM baseline_eve_missing WHERE end_ts < ?",
        [&seen_before],
    )?;
    tx.commit().context("committing the baseline retention")?;
    Ok((alerts, hosts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_the_last_14() {
        let mut s = Series::default();
        for i in 0..20 {
            s.push(i, i * 2);
        }
        assert_eq!(s.bytes, (6..20).collect::<Vec<_>>());
        assert_eq!(s.flows.len(), HISTORY);
        assert_eq!(s.flows[0], 12);
    }

    #[test]
    fn mass_silence_needs_more_than_10_percent_and_3_hosts() {
        assert!(!mass_silence(1, 1));
        assert!(!mass_silence(2, 2));
        assert!(!mass_silence(2, 20));
        assert!(mass_silence(3, 20));
        assert!(!mass_silence(3, 30));
        assert!(mass_silence(4, 30));
    }

    #[test]
    fn ranges_in_words() {
        assert_eq!(bytes_range(2_000_000, 4_000_000), "2–4 Mo");
        assert_eq!(bytes_range(10_000_000, 10_000_000), "10 Mo");
        assert_eq!(bytes_range(1_500_000, 2_500_000), "1,5–2,5 Mo");
        assert_eq!(bytes_range(0, 900), "0–900 o");
        assert_eq!(bytes_range(500, 1_200_000_000), "0–1,2 Go");
        assert_eq!(flows_range(40, 60), "40–60 flux");
        assert_eq!(flows_range(5, 5), "5 flux");
    }
}
