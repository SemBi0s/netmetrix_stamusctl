//! Seeding the baseline from the stored **live** history (spec §6.5), once,
//! at the first start of a version with baseline alerts.
//!
//! **Plan** ([`prepare`], at server start, before the collector loads the
//! baseline): the UTC days holding live rows (`conv_1h`, `host_1h`, `flows`,
//! hot or archived) and the *seed boundary* `seed_until`, the start of the
//! newest stored live hour. Hours before it are the seeder's; that hour and
//! later ones are the hourly volume evaluator's, which leaves the seeder's
//! range alone until seeding is done (`volume::ready_window`). Without live
//! history (a fresh install) seeding is done at once (ruling R12).
//!
//! **Steps** ([`seed_step`]): one day per call, oldest first, as the live
//! path would have learned it:
//! - `baseline_seen` keys (origin `learned`) through the collector's own
//!   [`observe_flow`], from raw flows where they are still retained (only
//!   successful flows, ruling R13), else from `conv_1h` (rollup rows count
//!   as successful). Upserted: an existing key keeps its origin (`alerted`,
//!   `accepted`: ruling R6) and its times are merged. To keep the lock
//!   short, a known key is written only when first seen earlier or when its
//!   `last_seen` moved by [`SEED_REFRESH`] (on the last day: at all).
//! - Learned hours (`learned_hour:` meta rows): the day's hours holding a
//!   live flow, up to [`MAX_LEARNING_HOURS`] in all, like the collector.
//! - Volume: each of the day's hours before the boundary that holds a live
//!   flow, is not in `baseline_hours_done` (ruling R23: the evaluator may
//!   have done it) and does not overlap an `eve.json`-missing interval,
//!   pushes one value per known host and served port into a staging
//!   profile (`baseline_seed_volume`), exactly as the evaluator would (a
//!   key with a profile and no traffic gets 0). Every hour of the day before
//!   the boundary enters `baseline_hours_done` in the same transaction
//!   (ruling R18).
//! - The step's progress (`seed_done_days`) commits with the rest: a
//!   restart resumes at the next day, with the same result.
//!
//! The data is read on a reader connection, without the store lock; the
//! lock is held only for the day's write transaction.
//!
//! **End**: the staging profiles are merged *before* whatever the evaluator
//! wrote meanwhile (those hours are newer), keeping the newest
//! [`HISTORY`] values by time; the remaining hours before the boundary are
//! marked done and `seed_state` becomes `done`, in one transaction. The
//! collector then reloads the baseline and starts alerting (ruling R6).
//! Seeding itself never raises an alert.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, DurationRound, NaiveDate, SecondsFormat, TimeZone, Utc};
use duckdb::types::Value as DbValue;
use duckdb::{Connection, params};
use netmap_types::BaselineSettings;
use tracing::{error, info};

use super::rules::{ObsKind, is_reversed, observe_flow, port_key};
use super::state::{BaselineDelta, MAX_FUTURE, MAX_LEARNING_HOURS, Origin, SEED_STATE, SeenRow};
use super::store::{self as bstore, meta_get, meta_set};
use super::volume::{HISTORY, HOUR_GRACE};
use crate::eve::FlowEv;
use crate::net::Networks;
use crate::store::{Store, scan_sql_warm, ts};

/// `baseline_meta`: start of the newest stored live hour at planning time
/// (RFC 3339). Hours before it are seeded; while seeding runs, the volume
/// evaluator only looks at it and later hours.
pub const SEED_UNTIL: &str = "seed_until";
/// A known key's `last_seen` is written again by the seeder once it moved
/// this much, and on the last day whenever it moved (it drives forgetting,
/// counted in days; the collector refreshes it daily afterwards).
pub const SEED_REFRESH: Duration = Duration::days(3);
/// `baseline_meta`: the days to seed, `YYYY-MM-DD` comma-separated, oldest first.
pub const SEED_DAYS: &str = "seed_days";
/// `baseline_meta`: how many of [`SEED_DAYS`] are done.
pub const SEED_DONE_DAYS: &str = "seed_done_days";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeedProgress {
    Working { done_days: u32, total_days: u32 },
    Done,
}

struct Plan {
    until: DateTime<Utc>,
    days: Vec<NaiveDate>,
    done: usize,
}

impl Plan {
    fn progress(&self) -> SeedProgress {
        SeedProgress::Working {
            done_days: self.done as u32,
            total_days: self.days.len() as u32,
        }
    }
}

fn lock(store: &Mutex<Store>) -> MutexGuard<'_, Store> {
    store.lock().unwrap_or_else(|e| {
        error!("store lock was poisoned by a panic; recovering it");
        store.clear_poison();
        e.into_inner()
    })
}

fn done(conn: &Connection) -> Result<bool> {
    Ok(meta_get(conn, SEED_STATE)?.as_deref() == Some("done"))
}

fn read_plan(conn: &Connection) -> Result<Option<Plan>> {
    let (Some(until), Some(days)) = (meta_get(conn, SEED_UNTIL)?, meta_get(conn, SEED_DAYS)?)
    else {
        return Ok(None);
    };
    let until = DateTime::parse_from_rfc3339(&until)
        .with_context(|| format!("{SEED_UNTIL} {until:?}"))?
        .with_timezone(&Utc);
    let days = days
        .split(',')
        .filter(|d| !d.is_empty())
        .map(|d| {
            NaiveDate::parse_from_str(d, "%Y-%m-%d").with_context(|| format!("seed day {d:?}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let done = meta_get(conn, SEED_DONE_DAYS)?
        .map(|v| v.parse::<usize>())
        .transpose()
        .context(SEED_DONE_DAYS)?
        .unwrap_or(0);
    Ok(Some(Plan { until, days, done }))
}

/// The seed boundary while seeding runs: the volume evaluator does not look
/// at earlier hours (they are the seeder's). `None` once seeding is done
/// or before it was planned.
pub fn boundary(conn: &Connection) -> Result<Option<DateTime<Utc>>> {
    if done(conn)? {
        return Ok(None);
    }
    Ok(read_plan(conn)?.map(|p| p.until))
}

/// Seeding progress `(days done, days in all)` while it runs; `None` once
/// done (or not planned yet). For the learning status (Task 6).
pub fn progress(conn: &Connection) -> Result<Option<(u32, u32)>> {
    if done(conn)? {
        return Ok(None);
    }
    Ok(read_plan(conn)?.map(|p| (p.done as u32, p.days.len() as u32)))
}

/// Plans seeding (see the module docs), or marks it done when there is no
/// live history. A no-op once planned or done. Called at server start,
/// before the collector; [`seed_step`] calls it too.
pub fn prepare(store: &Mutex<Store>, now: DateTime<Utc>) -> Result<SeedProgress> {
    let mut st = lock(store);
    plan_locked(&mut st, now)
}

fn plan_locked(st: &mut Store, now: DateTime<Utc>) -> Result<SeedProgress> {
    let dir = st.data_dir().to_path_buf();
    let conn = st.writer_mut();
    if done(conn)? {
        return Ok(SeedProgress::Done);
    }
    if let Some(p) = read_plan(conn)? {
        return Ok(p.progress());
    }
    let tx = conn.transaction()?;
    let days: Vec<NaiveDate> = tx
        .prepare(
            "SELECT DISTINCT day::VARCHAR FROM (
               SELECT day FROM conv_1h WHERE dataset = 'live'
               UNION ALL SELECT day FROM host_1h WHERE dataset = 'live'
               UNION ALL SELECT day FROM flows WHERE dataset = 'live'
               UNION ALL SELECT day FROM archive_parts
                 WHERE dataset = 'live' AND table_name IN ('conv_1h', 'host_1h', 'flows'))
             -- the baseline never reads cold (packed) data: a day with any
             -- cold row is incomplete without it, so it is not seeded
             WHERE day NOT IN (SELECT day FROM archive_parts
                 WHERE dataset = 'live' AND cold
                   AND table_name IN ('conv_1h', 'host_1h', 'flows'))
             ORDER BY 1",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .map(|d| Ok(NaiveDate::parse_from_str(&d?, "%Y-%m-%d")?))
        .collect::<Result<_>>()?;
    let Some(&last) = days.last() else {
        // Nothing to seed (a fresh install): alerting may start (R12).
        meta_set(&tx, SEED_STATE, "done")?;
        tx.commit()?;
        info!("no live history: baseline seeding not needed");
        return Ok(SeedProgress::Done);
    };
    let (sql, p) = scan_sql_warm(&tx, &dir, "host_1h", "live", last, last)?;
    let newest: Option<i64> = tx.query_row(
        &format!("SELECT epoch(max(bucket))::BIGINT FROM ({sql}) AS s"),
        duckdb::params_from_iter(p),
        |r| r.get(0),
    )?;
    let until = match newest.and_then(|s| Utc.timestamp_opt(s, 0).single()) {
        Some(t) => t,
        None => midnight(last) + Duration::days(1),
    };
    // Never in the future (the fallback, or a sensor clock that was
    // ahead): hours after the current one are the evaluator's.
    let until = until.min(now.duration_trunc(Duration::hours(1))?);
    let list: Vec<String> = days.iter().map(NaiveDate::to_string).collect();
    meta_set(
        &tx,
        SEED_UNTIL,
        &until.to_rfc3339_opts(SecondsFormat::Secs, true),
    )?;
    meta_set(&tx, SEED_DAYS, &list.join(","))?;
    meta_set(&tx, SEED_DONE_DAYS, "0")?;
    tx.commit().context("committing the seed plan")?;
    info!(days = days.len(), until = %until, "baseline seeding planned");
    Ok(SeedProgress::Working {
        done_days: 0,
        total_days: days.len() as u32,
    })
}

fn midnight(d: NaiveDate) -> DateTime<Utc> {
    Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0).expect("valid time"))
}

/// One seeding step: the next day, or the end (see the module docs).
/// Never raises an alert. `Done` once seeding is over.
pub fn seed_step(
    store: &Mutex<Store>,
    _settings: &BaselineSettings,
    nets: &Networks,
    now: DateTime<Utc>,
) -> Result<SeedProgress> {
    let (plan, mut reader, dir) = {
        let mut st = lock(store);
        if plan_locked(&mut st, now)? == SeedProgress::Done {
            return Ok(SeedProgress::Done);
        }
        let plan = read_plan(st.writer())?.context("seed plan missing")?;
        (plan, st.reader()?, st.data_dir().to_path_buf())
    };
    if plan.done >= plan.days.len() {
        return finish(store, &plan);
    }
    let day = plan.days[plan.done];
    let t0 = Instant::now();
    // The last day leaves every `last_seen` exact.
    let refresh = if plan.done + 1 == plan.days.len() {
        Duration::zero()
    } else {
        SEED_REFRESH
    };
    let data = read_day(&mut reader, &dir, day, plan.until, nets, now, refresh)
        .with_context(|| format!("reading the live history of {day}"))?;
    drop(reader);
    let read = t0.elapsed();
    let mut st = lock(store);
    let t1 = Instant::now();
    let wrote = write_day(st.writer_mut(), &plan, day, &data, now)
        .with_context(|| format!("seeding the baseline from {day}"))?;
    let held = t1.elapsed();
    drop(st);
    info!(
        day = %day,
        read_ms = read.as_millis() as u64,
        lock_ms = held.as_millis() as u64,
        keys = data.keys,
        hours = wrote,
        raw = data.raw,
        "baseline seed: day done"
    );
    Ok(SeedProgress::Working {
        done_days: plan.done as u32 + 1,
        total_days: plan.days.len() as u32,
    })
}

/// What one day of history teaches, read without the store lock.
struct Day {
    /// Raw flows were read (else `conv_1h`).
    raw: bool,
    /// Keys written (`seen` + `refreshed`).
    keys: usize,
    /// New keys, or known ones first seen earlier: upserted.
    seen: Vec<SeenRow>,
    /// Known keys whose `last_seen` moves forward.
    refreshed: Vec<SeenRow>,
    /// Hours (epoch seconds) holding at least one live flow.
    hours: BTreeSet<i64>,
    /// `(hour, host, key, bytes, flows)`, internal hosts only, hours before
    /// the boundary.
    volume: Vec<(i64, u128, String, u64, u64)>,
}

type SeenKey = (u128, ObsKind, String);

fn read_day(
    conn: &mut Connection,
    dir: &Path,
    day: NaiveDate,
    until: DateTime<Utc>,
    nets: &Networks,
    now: DateTime<Utc>,
    refresh: Duration,
) -> Result<Day> {
    // One read transaction: the archive part list and the rows agree.
    let tx = conn.transaction()?;
    let (flows_sql, flows_p) = scan_sql_warm(&tx, dir, "flows", "live", day, day)?;
    let raw_rows: i64 = tx.query_row(
        &format!("SELECT count(*) FROM ({flows_sql}) AS s"),
        duckdb::params_from_iter(flows_p.iter().cloned()),
        |r| r.get(0),
    )?;
    let raw = raw_rows > 0;
    let (conv_sql, conv_p) = scan_sql_warm(&tx, dir, "conv_1h", "live", day, day)?;
    // The fields `observe_flow` reads, with the first and last time seen,
    // and whether the flows were successful as logged (`fwd`) or once turned
    // around (`rev`, for a flow logged server-first: `is_reversed`). Raw
    // flows keep the source port only when it is below the destination
    // port, so client ephemeral ports do not split the groups; rollups keep
    // it only when it is a service port, and count as successful.
    let (sql, p) = if raw {
        (
            format!(
                "SELECT src_ip, dst_ip, proto, sport, dst_port, app_proto,
                        epoch_us(min(ts_end)), epoch_us(max(ts_end)), bool_or(fwd), bool_or(rev)
                 FROM (SELECT *,
                              CASE WHEN src_port < dst_port THEN src_port END AS sport,
                              CASE WHEN lower(proto) = 'tcp' THEN pkts_ts >= 3 AND pkts_tc >= 2
                                   ELSE pkts_tc >= 1 END AS fwd,
                              CASE WHEN lower(proto) = 'tcp' THEN pkts_tc >= 3 AND pkts_ts >= 2
                                   ELSE pkts_ts >= 1 END AS rev
                       FROM ({flows_sql}) AS f) AS s
                 WHERE fwd OR rev
                 GROUP BY src_ip, dst_ip, proto, sport, dst_port, app_proto"
            ),
            flows_p,
        )
    } else {
        (
            format!(
                "SELECT src_ip, dst_ip, proto, src_port, dst_port, app_proto,
                        epoch_us(min(bucket)), epoch_us(max(bucket)), true, true
                 FROM ({conv_sql}) AS s
                 GROUP BY src_ip, dst_ip, proto, src_port, dst_port, app_proto"
            ),
            conv_p.clone(),
        )
    };
    let mut seen: HashMap<SeenKey, (DateTime<Utc>, DateTime<Utc>)> = HashMap::new();
    let mut st = tx.prepare(&sql)?;
    let rows = st.query_map(duckdb::params_from_iter(p), |r| {
        Ok((
            (
                r.get::<_, u128>(0)?,
                r.get::<_, u128>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<u16>>(3)?,
                r.get::<_, Option<u16>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ),
            r.get::<_, i64>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, bool>(8)?,
            r.get::<_, bool>(9)?,
        ))
    })?;
    let us = |v: i64| {
        DateTime::from_timestamp_micros(v)
            .unwrap_or_default()
            .min(now)
    };
    for r in rows {
        let ((src, dst, proto, src_port, dst_port, app_proto), first, last, fwd, rev) = r?;
        let mut f = successful_flow(src, dst, proto, dst_port, app_proto, us(last));
        f.src_port = src_port;
        if is_reversed(&f) {
            if !rev {
                continue;
            }
            // Successful once turned around: as logged, 2 out and 3 back.
            (f.pkts_ts, f.pkts_tc) = (2, 3);
        } else if !fwd {
            continue;
        }
        let (first, last) = (us(first), us(last));
        for o in observe_flow(&f, nets).0 {
            let e = seen.entry((o.host, o.kind, o.key)).or_insert((first, last));
            e.0 = e.0.min(first);
            e.1 = e.1.max(last);
        }
    }
    drop(st);

    let (host_sql, host_p) = scan_sql_warm(&tx, dir, "host_1h", "live", day, day)?;
    let mut hours = BTreeSet::new();
    let mut st = tx.prepare(&format!(
        "SELECT DISTINCT epoch(bucket)::BIGINT FROM ({host_sql}) AS s WHERE flows_out > 0"
    ))?;
    for h in st.query_map(duckdb::params_from_iter(host_p.iter().cloned()), |r| {
        r.get::<_, i64>(0)
    })? {
        hours.insert(h?);
    }
    drop(st);

    // Volume, keyed as the evaluator keys it (host `''`, served port).
    let mut volume = Vec::new();
    let mut p = host_p;
    p.push(ts(until));
    let mut st = tx.prepare(&format!(
        "SELECT epoch(bucket)::BIGINT, ip, sum(bytes_out + bytes_in)::UBIGINT,
                sum(flows_out + flows_in)::UBIGINT
         FROM ({host_sql}) AS s WHERE bucket < ? GROUP BY bucket, ip"
    ))?;
    for r in st.query_map(duckdb::params_from_iter(p), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, u128>(1)?,
            r.get::<_, u64>(2)?,
            r.get::<_, u64>(3)?,
        ))
    })? {
        let (h, ip, bytes, flows) = r?;
        if nets.is_internal(ip) {
            volume.push((h, ip, String::new(), bytes, flows));
        }
    }
    drop(st);
    let mut p = conv_p;
    p.push(ts(until));
    let mut st = tx.prepare(&format!(
        "SELECT epoch(bucket)::BIGINT, dst_ip, proto, dst_port,
                sum(bytes_ts + bytes_tc)::UBIGINT, sum(flows)::UBIGINT
         FROM ({conv_sql}) AS s WHERE bucket < ? AND dst_port IS NOT NULL
         GROUP BY bucket, dst_ip, proto, dst_port"
    ))?;
    let mut ports: HashMap<(i64, u128, String), (u64, u64)> = HashMap::new();
    for r in st.query_map(duckdb::params_from_iter(p), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, u128>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, u16>(3)?,
            r.get::<_, u64>(4)?,
            r.get::<_, u64>(5)?,
        ))
    })? {
        let (h, ip, proto, port, bytes, flows) = r?;
        // Only internal servers on non-dynamic ports have `service` keys.
        let Some(key) = port_key(&proto, port).filter(|_| nets.is_internal(ip)) else {
            continue;
        };
        // `TCP` and `tcp` rows share a key, as in the evaluator's join.
        let e = ports.entry((h, ip, key)).or_default();
        e.0 += bytes;
        e.1 += flows;
    }
    drop(st);
    volume.extend(
        ports
            .into_iter()
            .map(|((h, ip, key), (b, f))| (h, ip, key, b, f)),
    );

    // Only what changes the table: new keys and earlier first sights are
    // upserted; a known key's `last_seen` is moved when it advanced by
    // more than `refresh` (each write costs lock time: ~30 000 keys a day;
    // on the last day, `refresh` is 0: only keys that moved are written).
    let mut known: HashMap<SeenKey, (i64, i64)> = HashMap::new();
    {
        let mut st = tx.prepare(
            "SELECT host, kind, key, epoch_us(first_seen), epoch_us(last_seen) FROM baseline_seen",
        )?;
        for r in st.query_map([], |r| {
            Ok((
                r.get::<_, u128>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })? {
            let (host, kind, key, first, last) = r?;
            if let Some(kind) = ObsKind::parse(&kind) {
                known.insert((host, kind, key.unwrap_or_default()), (first, last));
            }
        }
    }
    tx.commit()?;
    let (mut new, mut refreshed) = (Vec::new(), Vec::new());
    for ((host, kind, key), (first_seen, last_seen)) in seen {
        let k = known.get(&(host, kind, key.clone())).copied();
        let row = SeenRow {
            host,
            kind,
            key,
            first_seen,
            last_seen,
            origin: Origin::Learned,
        };
        match k {
            Some((f, _)) if first_seen.timestamp_micros() < f => new.push(row),
            None => new.push(row),
            Some((_, l))
                if last_seen.timestamp_micros()
                    > l + refresh.num_microseconds().unwrap_or(i64::MAX) =>
            {
                refreshed.push(row)
            }
            Some(_) => {}
        }
    }
    Ok(Day {
        raw,
        keys: new.len() + refreshed.len(),
        seen: new,
        refreshed,
        hours,
        volume,
    })
}

/// A flow carrying what `observe_flow` reads, successful.
fn successful_flow(
    src: u128,
    dst: u128,
    proto: String,
    dst_port: Option<u16>,
    app_proto: Option<String>,
    at: DateTime<Utc>,
) -> FlowEv {
    FlowEv {
        dataset: "live".into(),
        ts: at,
        ts_start: at,
        ts_end: at,
        src_ip: src,
        dst_ip: dst,
        flow_id: None,
        src_port: None,
        dst_port,
        proto,
        app_proto,
        pkts_ts: 3,
        pkts_tc: 2,
        bytes_ts: 0,
        bytes_tc: 0,
        state: None,
        reason: None,
        alerted: false,
        community_id: None,
        src_mac: None,
        dst_mac: None,
    }
}

const SEED_TEMP: &str = "
CREATE TEMP TABLE IF NOT EXISTS seed_obs (
    host UHUGEINT, key VARCHAR, hour TIMESTAMPTZ, bytes UBIGINT, flows UBIGINT);
CREATE TEMP TABLE IF NOT EXISTS seed_hours (hour TIMESTAMPTZ, hod UTINYINT);
";

/// The day's write transaction. Returns the hours pushed into the profiles.
fn write_day(
    conn: &mut Connection,
    plan: &Plan,
    day: NaiveDate,
    data: &Day,
    now: DateTime<Utc>,
) -> Result<usize> {
    let tx = conn.transaction()?;
    // Another step got here first (never with one seeder): nothing to do.
    match read_plan(&tx)? {
        Some(p) if p.done == plan.done && !done(&tx)? => {}
        _ => return Ok(0),
    }

    // Keys and learned hours, as the collector's batch would write them.
    let known: BTreeSet<i64> = bstore::learned_hours(&tx)?
        .into_iter()
        .map(|t| t.timestamp())
        .collect();
    let room = MAX_LEARNING_HOURS.saturating_sub(known.len());
    let mut delta = BaselineDelta::default();
    delta.seen = data.seen.clone();
    delta.refreshed = data.refreshed.clone();
    delta.learned_hours = data
        .hours
        .iter()
        .copied()
        .filter(|h| !known.contains(h))
        .filter_map(|h| Utc.timestamp_opt(h, 0).single())
        .filter(|h| *h <= now + MAX_FUTURE)
        .take(room)
        .collect();
    bstore::apply_delta(&tx, &delta).context("writing the seeded keys")?;

    // The day's hours before the boundary.
    let start = midnight(day);
    let end = (start + Duration::days(1)).min(plan.until);
    let mut already = BTreeSet::new();
    {
        let mut st = tx.prepare(
            "SELECT epoch(hour)::BIGINT FROM baseline_hours_done WHERE hour >= ? AND hour < ?",
        )?;
        for h in st.query_map(params![ts(start), ts(end)], |r| r.get::<_, i64>(0))? {
            already.insert(h?);
        }
    }
    let mut missing = Vec::new();
    {
        let mut st =
            tx.prepare("SELECT epoch_us(start_ts), epoch_us(end_ts) FROM baseline_eve_missing")?;
        for r in st.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
        })? {
            missing.push(r?);
        }
    }
    let outage = |h: i64| {
        let (hs, he) = (h * 1_000_000, (h + 3600) * 1_000_000);
        missing
            .iter()
            .any(|&(s, e)| s < he && e.is_none_or(|e| e > hs))
    };
    let mut todo = Vec::new();
    let mut evaluated = Vec::new();
    let mut h = start.timestamp();
    while h < end.timestamp() {
        if !already.contains(&h) {
            todo.push(h);
            if data.hours.contains(&h) && !outage(h) {
                evaluated.push(h);
            }
        }
        h += 3600;
    }

    if !evaluated.is_empty() {
        tx.execute_batch(SEED_TEMP)?;
        let set: BTreeSet<i64> = evaluated.iter().copied().collect();
        crate::store::stage(
            &tx,
            "seed_obs",
            data.volume.iter().filter(|v| set.contains(&v.0)).map(
                |(h, host, key, bytes, flows)| {
                    [
                        DbValue::UHugeInt(*host),
                        DbValue::Text(key.clone()),
                        hour_value(*h),
                        DbValue::UBigInt(*bytes),
                        DbValue::UBigInt(*flows),
                    ]
                },
            ),
        )
        .context("staging the seeded volume")?;
        crate::store::stage(
            &tx,
            "seed_hours",
            evaluated
                .iter()
                .map(|&h| [hour_value(h), DbValue::UTinyInt(((h / 3600) % 24) as u8)]),
        )?;
        // Each evaluated hour pushes one value per key, as the evaluator
        // does: the observed value of a known host / served port (known at
        // the hour's evaluation time), 0 for a key with a profile and no
        // traffic. One hour per hour of day in a day: set-based.
        let known_by = HOUR_GRACE.num_minutes() + 60;
        tx.execute_batch(&format!(
            "CREATE OR REPLACE TEMP TABLE seed_merge AS
             WITH o AS (
               SELECT o.host, o.key, h.hod, o.bytes, o.flows
               FROM temp.seed_obs AS o
               JOIN temp.seed_hours AS h ON h.hour = o.hour
               JOIN baseline_seen AS b ON b.host = o.host AND b.key = o.key
                    AND b.kind = CASE WHEN o.key = '' THEN 'host' ELSE 'service' END
                    AND b.first_seen < o.hour + INTERVAL {known_by} MINUTE),
             s AS (SELECT * FROM baseline_seed_volume
                   WHERE hour IN (SELECT hod FROM temp.seed_hours))
             SELECT coalesce(s.host, o.host) AS host, coalesce(s.key, o.key) AS key,
                    coalesce(s.hour, o.hod) AS hour,
                    list_concat(coalesce(s.bytes, []::UBIGINT[]), [coalesce(o.bytes, 0)::UBIGINT]) AS bytes,
                    list_concat(coalesce(s.flows, []::UBIGINT[]), [coalesce(o.flows, 0)::UBIGINT]) AS flows
             FROM s FULL OUTER JOIN o ON s.host = o.host AND s.key = o.key AND s.hour = o.hod;
             DELETE FROM baseline_seed_volume WHERE hour IN (SELECT hod FROM temp.seed_hours);
             INSERT INTO baseline_seed_volume
             SELECT host, key, hour, {bytes}, {flows} FROM temp.seed_merge;
             DROP TABLE temp.seed_merge;",
            bytes = last_n("bytes"),
            flows = last_n("flows"),
        ))
        .context("pushing the seeded volume")?;
    }
    // Every hour of the day before the boundary is done (R18), with or
    // without flows: the evaluator never pushes it again.
    {
        let mut st =
            tx.prepare("INSERT INTO baseline_hours_done (hour) VALUES (?) ON CONFLICT DO NOTHING")?;
        for &h in &todo {
            st.execute([hour_value(h)])?;
        }
    }
    meta_set(&tx, SEED_DONE_DAYS, &(plan.done + 1).to_string())?;
    tx.commit().context("committing a seeded day")?;
    Ok(evaluated.len())
}

fn hour_value(h: i64) -> DbValue {
    ts(Utc.timestamp_opt(h, 0).single().unwrap_or_default())
}

/// The newest [`HISTORY`] values of list column `col`.
fn last_n(col: &str) -> String {
    format!(
        "list_slice({col}, greatest(len({col}) - {}, 1), len({col}))",
        HISTORY - 1
    )
}

/// The end of seeding (one transaction): staging profiles merged before the
/// evaluator's newer values, hours before the boundary all done,
/// `seed_state = done`.
fn finish(store: &Mutex<Store>, plan: &Plan) -> Result<SeedProgress> {
    let mut st = lock(store);
    let t0 = Instant::now();
    let conn = st.writer_mut();
    let tx = conn.transaction()?;
    if done(&tx)? {
        return Ok(SeedProgress::Done);
    }
    tx.execute_batch(&format!(
        "CREATE OR REPLACE TEMP TABLE seed_final AS
         SELECT s.host, s.key, s.hour,
                list_concat(s.bytes, coalesce(v.bytes, []::UBIGINT[])) AS bytes,
                list_concat(s.flows, coalesce(v.flows, []::UBIGINT[])) AS flows
         FROM baseline_seed_volume AS s
         LEFT JOIN baseline_volume AS v ON v.host = s.host AND v.key = s.key AND v.hour = s.hour;
         DELETE FROM baseline_volume AS v WHERE EXISTS (
           SELECT 1 FROM temp.seed_final AS f
           WHERE f.host = v.host AND f.key = v.key AND f.hour = v.hour);
         INSERT INTO baseline_volume (host, key, hour, bytes, flows)
         SELECT host, key, hour, {bytes}, {flows} FROM temp.seed_final;
         DELETE FROM baseline_seed_volume;
         DROP TABLE temp.seed_final;",
        bytes = last_n("bytes"),
        flows = last_n("flows"),
    ))
    .context("merging the seeded profiles")?;
    if let Some(first) = plan.days.first() {
        let from = midnight(*first);
        if from < plan.until {
            tx.execute(
                "INSERT INTO baseline_hours_done (hour)
                 SELECT to_timestamp(s) FROM range(?, ?, 3600) AS r(s)
                 WHERE s NOT IN (SELECT epoch(hour)::BIGINT FROM baseline_hours_done
                                 WHERE hour >= ? AND hour < ?)",
                params![
                    from.timestamp(),
                    plan.until.timestamp(),
                    ts(from),
                    ts(plan.until)
                ],
            )?;
        }
    }
    tx.execute(
        "DELETE FROM baseline_meta WHERE key IN (?, ?, ?)",
        params![SEED_UNTIL, SEED_DAYS, SEED_DONE_DAYS],
    )?;
    meta_set(&tx, SEED_STATE, "done")?;
    tx.commit().context("committing the end of seeding")?;
    info!(
        days = plan.days.len(),
        lock_ms = t0.elapsed().as_millis() as u64,
        "baseline seeded from the stored live history"
    );
    Ok(SeedProgress::Done)
}
