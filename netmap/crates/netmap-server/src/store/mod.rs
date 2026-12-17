//! Embedded DuckDB store (spec §5.2). Each [`Batch`] — raw rows, rollup
//! deltas, host/name/dataset upserts and the `eve.json` checkpoint — is
//! written in **one transaction**: either all of it lands or none of it does,
//! which makes ingestion exactly-once across crashes.

use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use duckdb::types::{TimeUnit, Value};
use duckdb::{Appender, Config, Connection, OptionalExt, appender_params_from_iter, params};

mod archive;
mod cold;
pub use archive::{
    ColdMissing, HOST_RETENTION_DAYS, PACK_UNLINK_GRACE, PART_RETRY, PackPlan, PackStopped,
    PackedFile, Retention, dataset_dir_name, is_cold_day, prepare_pack, scan_sql, scan_sql_warm,
    with_cold_pins,
};
pub use cold::{
    COLD_LEVEL, THAW_KEEP, ThawCache, ThawGuard, compress_file, compress_file_until,
    decompress_file, thaw_rel,
};

pub use crate::baseline::state::BaselineDelta;
use crate::eve::Event;
pub use crate::rollup::{ConvRow, DatasetUpsert, HostRow, HostUpsert, NameUpsert, RollupDelta};

const SCHEMA: &str = include_str!("schema.sql");

/// `last_seen` values further ahead than this are clamped to the batch time.
const MAX_FUTURE: TimeDelta = TimeDelta::minutes(5);

#[derive(Debug, Clone)]
pub struct StoreConfig {
    pub data_dir: PathBuf,
    pub memory_limit: String,
    pub threads: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub path: String,
    pub inode: u64,
    pub offset: u64,
}

#[derive(Debug, Clone)]
pub struct Batch {
    pub events: Vec<Event>,
    pub rollups: RollupDelta,
    pub checkpoint: Checkpoint,
    /// Novelty keys, learned hours and alerts found in this batch.
    pub baseline: BaselineDelta,
}

pub struct Store {
    conn: Connection,
    /// Holds `netmap.duckdb` and the Parquet archive (see [`archive`]).
    data_dir: PathBuf,
    /// Parts unlisted by retention/`delete_dataset`, unlinked at the next
    /// maintenance call (lost on exit: the open-time cleanup removes them).
    /// With a not-before time for those unlisted by packing (`None`: at the
    /// next maintenance call).
    pending_unlink: Vec<(String, Option<DateTime<Utc>>)>,
    /// Archive parts `(table, dataset, day)` whose export failed, with the
    /// time they may be tried again; skipped until then so one bad part
    /// never blocks the others (see `archive`).
    failed_parts:
        std::collections::HashMap<(String, String, String), chrono::DateTime<chrono::Utc>>,
    /// Test hook: the next `write_batch` fails just before its commit.
    fail_next_commit: bool,
    /// Test hook: the next pack stops before its commit (see `archive`).
    fail_next_pack: bool,
    /// Test hook: the next pack's verification finds a mismatch.
    corrupt_next_pack: bool,
    /// The unpacked copies of cold files ([`ThawCache::for_dir`] of
    /// `data_dir`), kept for the life of the process.
    thaw: std::sync::Arc<ThawCache>,
}

impl Store {
    /// Opens (or creates) `data_dir/netmap.duckdb` and applies the schema.
    pub fn open(cfg: &StoreConfig) -> Result<Store> {
        std::fs::create_dir_all(&cfg.data_dir)
            .with_context(|| format!("creating {}", cfg.data_dir.display()))?;
        let path = cfg.data_dir.join("netmap.duckdb");
        // No network, ever: extensions (parquet, icu) are linked statically,
        // so DuckDB must never install or load one from extensions.duckdb.org.
        let config = Config::default()
            .with("autoinstall_known_extensions", "false")?
            .enable_autoload_extension(false)?
            .max_memory(&cfg.memory_limit)?
            .threads(i64::from(cfg.threads.max(1)))?;
        let conn = Connection::open_with_flags(&path, config)
            .with_context(|| format!("opening {}", path.display()))?;
        // Timestamps are bound as UTC instants; the session zone must never
        // reinterpret them (ICU is linked in, so this cannot fetch anything).
        // Parquet footers are cached across queries (many small daily parts).
        conn.execute_batch(
            "SET GLOBAL TimeZone = 'UTC'; SET GLOBAL parquet_metadata_cache = true;",
        )
        .context("setting TimeZone")?;
        conn.execute_batch(SCHEMA).context("applying schema")?;
        conn.execute_batch(STAGING)
            .context("creating staging tables")?;
        // Drop parts a crash left unlisted, then point the views at the rest.
        archive::startup(&conn, &cfg.data_dir).context("checking the Parquet archive")?;
        Ok(Store {
            conn,
            data_dir: cfg.data_dir.clone(),
            pending_unlink: Vec::new(),
            failed_parts: std::collections::HashMap::new(),
            fail_next_commit: false,
            fail_next_pack: false,
            corrupt_next_pack: false,
            thaw: ThawCache::for_dir(&cfg.data_dir),
        })
    }

    /// The thaw cache of this data directory: the reader pool pins cold
    /// files through it, the maintenance loop sweeps it.
    pub fn thaw_cache(&self) -> std::sync::Arc<ThawCache> {
        std::sync::Arc::clone(&self.thaw)
    }

    /// A new connection to the same database, for queries.
    pub fn reader(&self) -> Result<Connection> {
        Ok(self.conn.try_clone()?)
    }

    /// The writer connection (reads that must see the collector's own
    /// commits, between batches).
    pub(crate) fn writer(&self) -> &Connection {
        &self.conn
    }

    /// The writer connection, for maintenance work that opens its own
    /// transactions (the hourly volume evaluation, the baseline retention).
    pub(crate) fn writer_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Test hook: makes the next [`write_batch`](Self::write_batch) fail
    /// after writing everything but before committing (rolled back).
    #[doc(hidden)]
    pub fn fail_next_commit(&mut self) {
        self.fail_next_commit = true;
    }

    /// The last committed checkpoint for `path`.
    pub fn checkpoint(&self, path: &str) -> Result<Option<Checkpoint>> {
        let row = self
            .conn
            .query_row(
                r#"SELECT inode, "offset" FROM ingest_state WHERE path = ?"#,
                [path],
                |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?)),
            )
            .optional()?;
        Ok(row.map(|(inode, offset)| Checkpoint {
            path: path.to_owned(),
            inode,
            offset,
        }))
    }

    /// Writes the whole batch and its checkpoint atomically. On error the
    /// transaction is rolled back and the store is unchanged.
    pub fn write_batch(&mut self, batch: &Batch) -> Result<()> {
        let now = Utc::now();
        let tx = self.conn.transaction()?;
        write_rows(&tx, batch, now)?;
        finish(
            tx,
            &batch.baseline,
            &batch.checkpoint,
            now,
            &mut self.fail_next_commit,
        )
    }

    /// [`write_batch`](Self::write_batch) with the baseline delta produced
    /// while the rest of the batch is written: `late` (called exactly once,
    /// whatever happens) is awaited just before the delta is applied, so
    /// the novelty check runs on another thread, overlapped with DuckDB's
    /// work, and still commits in the batch transaction. `batch.baseline`
    /// is ignored. Returns the outcome and the delta (kept by the caller
    /// to retry the batch as is).
    pub fn write_batch_with(
        &mut self,
        batch: &Batch,
        late: impl FnOnce() -> BaselineDelta,
    ) -> (Result<()>, BaselineDelta) {
        let now = Utc::now();
        let tx = match self.conn.transaction() {
            Ok(tx) => tx,
            Err(e) => return (Err(e.into()), late()),
        };
        if let Err(e) = write_rows(&tx, batch, now) {
            return (Err(e), late());
        }
        let delta = late();
        let r = finish(
            tx,
            &delta,
            &batch.checkpoint,
            now,
            &mut self.fail_next_commit,
        );
        (r, delta)
    }
}

/// Everything of a batch but the baseline delta and the checkpoint.
fn write_rows(tx: &Connection, batch: &Batch, now: DateTime<Utc>) -> Result<()> {
    append_events(tx, &batch.events)?;
    let r = &batch.rollups;
    append_conv(tx, "conv_1m", &r.conv_1m)?;
    append_conv(tx, "conv_1h", &r.conv_1h)?;
    append_host(tx, "host_1m", &r.host_1m)?;
    append_host(tx, "host_1h", &r.host_1h)?;
    upsert_hosts(tx, &r.hosts, now)?;
    upsert_names(tx, &r.names, now)?;
    upsert_datasets(tx, &r.datasets, now)?;
    Ok(())
}

/// The baseline delta, then the checkpoint (last statement), then commit.
fn finish(
    tx: duckdb::Transaction<'_>,
    delta: &BaselineDelta,
    cp: &Checkpoint,
    now: DateTime<Utc>,
    fail_next_commit: &mut bool,
) -> Result<()> {
    crate::baseline::store::apply_delta(&tx, delta).context("applying the baseline delta")?;
    tx.execute(
        r#"INSERT INTO ingest_state (path, inode, "offset", updated_at) VALUES (?, ?, ?, ?)
           ON CONFLICT (path) DO UPDATE SET inode = EXCLUDED.inode,
             "offset" = EXCLUDED."offset", updated_at = EXCLUDED.updated_at"#,
        params![cp.path, cp.inode, cp.offset, ts(now)],
    )
    .context("writing checkpoint")?;
    if std::mem::take(fail_next_commit) {
        anyhow::bail!("test hook: commit refused");
    }
    tx.commit().context("committing batch")?;
    Ok(())
}

pub(crate) fn ts(t: DateTime<Utc>) -> Value {
    Value::Timestamp(TimeUnit::Microsecond, t.timestamp_micros())
}

/// UTC date of `t` as a DuckDB DATE.
fn day(t: DateTime<Utc>) -> Value {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).expect("epoch");
    Value::Date32(t.date_naive().signed_duration_since(epoch).num_days() as i32)
}

fn ip(v: u128) -> Value {
    Value::UHugeInt(v)
}

fn text(s: &Option<String>) -> Value {
    s.as_ref().map_or(Value::Null, |s| Value::Text(s.clone()))
}

fn port(p: Option<u16>) -> Value {
    p.map_or(Value::Null, Value::USmallInt)
}

fn u64v(v: Option<u64>) -> Value {
    v.map_or(Value::Null, Value::UBigInt)
}

/// Clamps a `last_seen` more than [`MAX_FUTURE`] ahead of `now` to `now`.
fn clamp(t: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
    if t > now + MAX_FUTURE { now } else { t }
}

struct Appenders<'a> {
    flows: Appender<'a>,
    dns: Appender<'a>,
    tls: Appender<'a>,
    http: Appender<'a>,
    files: Appender<'a>,
    alerts: Appender<'a>,
}

fn append_events(conn: &Connection, events: &[Event]) -> Result<()> {
    let mut a = Appenders {
        flows: conn.appender("flows")?,
        dns: conn.appender("dns")?,
        tls: conn.appender("tls")?,
        http: conn.appender("http")?,
        files: conn.appender("files")?,
        alerts: conn.appender("alerts")?,
    };
    for ev in events {
        match ev {
            Event::Flow(f) => a.flows.append_row(appender_params_from_iter([
                Value::Text(f.dataset.clone()),
                day(f.ts_end),
                ts(f.ts_start),
                ts(f.ts_end),
                ip(f.src_ip),
                port(f.src_port),
                ip(f.dst_ip),
                port(f.dst_port),
                Value::Text(f.proto.clone()),
                text(&f.app_proto),
                Value::UBigInt(f.pkts_ts),
                Value::UBigInt(f.pkts_tc),
                Value::UBigInt(f.bytes_ts),
                Value::UBigInt(f.bytes_tc),
                text(&f.state),
                text(&f.reason),
                Value::Boolean(f.alerted),
                u64v(f.flow_id),
                text(&f.community_id),
            ]))?,
            Event::Dns(e) => a.dns.append_row(appender_params_from_iter([
                Value::Text(e.dataset.clone()),
                day(e.ts),
                ts(e.ts),
                ip(e.src_ip),
                ip(e.dst_ip),
                u64v(e.flow_id),
                text(&e.dns_type),
                Value::Text(e.rrname.clone()),
                text(&e.rrtype),
                text(&e.rcode),
                Value::List(e.answers.iter().cloned().map(Value::Text).collect()),
            ]))?,
            Event::Tls(e) => a.tls.append_row(appender_params_from_iter([
                Value::Text(e.dataset.clone()),
                day(e.ts),
                ts(e.ts),
                ip(e.src_ip),
                ip(e.dst_ip),
                port(e.dst_port),
                u64v(e.flow_id),
                text(&e.sni),
                text(&e.version),
                text(&e.ja3),
                text(&e.ja3s),
                text(&e.ja4),
                text(&e.subject),
                text(&e.issuer),
            ]))?,
            Event::Http(e) => a.http.append_row(appender_params_from_iter([
                Value::Text(e.dataset.clone()),
                day(e.ts),
                ts(e.ts),
                ip(e.src_ip),
                ip(e.dst_ip),
                port(e.dst_port),
                u64v(e.flow_id),
                text(&e.hostname),
                text(&e.method),
                text(&e.url),
                port(e.status),
                u64v(e.length),
                text(&e.user_agent),
            ]))?,
            Event::File(e) => a.files.append_row(appender_params_from_iter([
                Value::Text(e.dataset.clone()),
                day(e.ts),
                ts(e.ts),
                ip(e.src_ip),
                ip(e.dst_ip),
                u64v(e.flow_id),
                text(&e.app_proto),
                text(&e.filename),
                u64v(e.size),
                text(&e.magic),
                text(&e.sha256),
            ]))?,
            Event::Alert(e) => a.alerts.append_row(appender_params_from_iter([
                Value::Text(e.dataset.clone()),
                day(e.ts),
                ts(e.ts),
                ip(e.src_ip),
                ip(e.dst_ip),
                port(e.src_port),
                port(e.dst_port),
                text(&e.proto),
                u64v(e.flow_id),
                Value::UBigInt(e.signature_id),
                Value::Text(e.signature.clone()),
                text(&e.category),
                Value::UTinyInt(e.severity),
                text(&e.action),
            ]))?,
            // ARP only feeds `hosts` (through the rollup aggregator).
            Event::Arp(_) => {}
        }
    }
    // Flush explicitly: errors on drop would be silently lost.
    for app in [
        &mut a.flows,
        &mut a.dns,
        &mut a.tls,
        &mut a.http,
        &mut a.files,
        &mut a.alerts,
    ] {
        app.flush()?;
    }
    Ok(())
}

fn append_conv(conn: &Connection, table: &str, rows: &[ConvRow]) -> Result<()> {
    let mut app = conn.appender(table)?;
    for r in rows {
        app.append_row(appender_params_from_iter([
            Value::Text(r.dataset.clone()),
            ts(r.bucket),
            day(r.bucket),
            ip(r.src_ip),
            ip(r.dst_ip),
            Value::Text(r.proto.clone()),
            port(r.src_port),
            port(r.dst_port),
            text(&r.app_proto),
            Value::UBigInt(r.bytes_ts),
            Value::UBigInt(r.bytes_tc),
            Value::UBigInt(r.pkts),
            Value::UBigInt(r.flows),
        ]))?;
    }
    app.flush()?;
    Ok(())
}

fn append_host(conn: &Connection, table: &str, rows: &[HostRow]) -> Result<()> {
    let mut app = conn.appender(table)?;
    for r in rows {
        app.append_row(appender_params_from_iter([
            Value::Text(r.dataset.clone()),
            ts(r.bucket),
            day(r.bucket),
            ip(r.ip),
            Value::UBigInt(r.bytes_out),
            Value::UBigInt(r.bytes_in),
            Value::UBigInt(r.flows_out),
            Value::UBigInt(r.flows_in),
        ]))?;
    }
    app.flush()?;
    Ok(())
}

/// Per-connection staging tables for the bulk `hosts` / `host_names` upserts
/// (TEMP: they live only on the writer connection, never on disk). Each upsert clears its
/// table inside the batch transaction, appends the rows, then merges them
/// with ONE `INSERT … SELECT … GROUP BY <key> ON CONFLICT DO UPDATE` (DuckDB
/// needs the `GROUP BY`: a conflict key may not repeat within one INSERT).
/// A scanner burst brings thousands of new hosts in one batch; one statement
/// per row cost ~50 ms each in a debug build. `datasets` keeps its per-row
/// statement: a batch has one or two datasets, and the bulk statement's
/// fixed cost (~200 ms in debug) is higher than two prepared executes.
const STAGING: &str = "
CREATE TEMP TABLE IF NOT EXISTS stage_hosts (
    dataset VARCHAR, ip UHUGEINT, first_seen TIMESTAMPTZ, last_seen TIMESTAMPTZ,
    mac VARCHAR, mac_vendor VARCHAR, internal BOOLEAN);
CREATE TEMP TABLE IF NOT EXISTS stage_names (
    dataset VARCHAR, ip UHUGEINT, name VARCHAR, source VARCHAR,
    first_seen TIMESTAMPTZ, last_seen TIMESTAMPTZ, count UBIGINT);
CREATE TEMP TABLE IF NOT EXISTS stage_seen (
    host UHUGEINT, kind VARCHAR, key VARCHAR, first_seen TIMESTAMPTZ,
    last_seen TIMESTAMPTZ, origin VARCHAR);
";

/// Clears `temp.<table>` and appends `rows` to it.
pub(crate) fn stage<I>(conn: &Connection, table: &str, rows: I) -> Result<()>
where
    I: IntoIterator,
    I::Item: IntoIterator<Item = Value>,
{
    conn.execute_batch(&format!("DELETE FROM temp.{table}"))?;
    // TEMP tables live in catalog `temp`, schema `main`.
    let mut app = conn.appender_to_catalog_and_db(table, "temp", "main")?;
    for r in rows {
        app.append_row(appender_params_from_iter(r))?;
    }
    app.flush()?;
    Ok(())
}

fn upsert_hosts(conn: &Connection, rows: &[HostUpsert], now: DateTime<Utc>) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    stage(
        conn,
        "stage_hosts",
        rows.iter().map(|h| {
            let last = clamp(h.last_seen, now);
            let first = h.first_seen.min(last);
            [
                Value::Text(h.dataset.clone()),
                ip(h.ip),
                ts(first),
                ts(last),
                text(&h.mac),
                text(&h.mac_vendor),
                Value::Boolean(h.internal),
            ]
        }),
    )
    .context("staging hosts")?;
    // MAC and vendor come from ONE row (the latest with a MAC): two
    // `arg_max` would skip a NULL vendor and pair one row's MAC with
    // another's vendor.
    conn.execute_batch(
        "INSERT INTO hosts (dataset, ip, first_seen, last_seen, mac, mac_vendor, internal)
         SELECT dataset, ip, first_seen, last_seen, m.m, m.v, internal
         FROM (SELECT dataset, ip, min(first_seen) AS first_seen,
                      max(last_seen) AS last_seen,
                      arg_max({'m': mac, 'v': mac_vendor}, last_seen)
                        FILTER (WHERE mac IS NOT NULL) AS m,
                      arg_max(internal, last_seen) AS internal
               FROM temp.stage_hosts GROUP BY dataset, ip)
         ON CONFLICT (dataset, ip) DO UPDATE SET
           first_seen = least(first_seen, EXCLUDED.first_seen),
           last_seen  = greatest(last_seen, EXCLUDED.last_seen),
           mac        = COALESCE(EXCLUDED.mac, mac),
           mac_vendor = CASE WHEN EXCLUDED.mac IS NULL THEN mac_vendor
                             ELSE EXCLUDED.mac_vendor END,
           internal   = EXCLUDED.internal",
    )
    .context("upserting hosts")
}

fn upsert_names(conn: &Connection, rows: &[NameUpsert], now: DateTime<Utc>) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    stage(
        conn,
        "stage_names",
        rows.iter().map(|n| {
            let last = clamp(n.last_seen, now);
            let first = n.first_seen.min(last);
            [
                Value::Text(n.dataset.clone()),
                ip(n.ip),
                Value::Text(n.name.clone()),
                Value::Text(n.source.clone()),
                ts(first),
                ts(last),
                Value::UBigInt(n.count),
            ]
        }),
    )
    .context("staging host names")?;
    conn.execute_batch(
        "INSERT INTO host_names (dataset, ip, name, source, first_seen, last_seen, count)
         SELECT dataset, ip, name, source, min(first_seen), max(last_seen),
                SUM(count)::UBIGINT
         FROM temp.stage_names GROUP BY dataset, ip, name, source
         ON CONFLICT (dataset, ip, name, source) DO UPDATE SET
           first_seen = least(first_seen, EXCLUDED.first_seen),
           last_seen  = greatest(last_seen, EXCLUDED.last_seen),
           count      = count + EXCLUDED.count",
    )
    .context("upserting host names")
}

fn upsert_datasets(conn: &Connection, rows: &[DatasetUpsert], now: DateTime<Utc>) -> Result<()> {
    let mut st = conn.prepare(
        "INSERT INTO datasets (id, kind, first_event, last_event, imported_at, flows, events)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (id) DO UPDATE SET
           kind        = EXCLUDED.kind,
           first_event = least(first_event, EXCLUDED.first_event),
           last_event  = greatest(last_event, EXCLUDED.last_event),
           flows       = flows + EXCLUDED.flows,
           events      = events + EXCLUDED.events,
           imported_at = CASE WHEN EXCLUDED.kind = 'live' THEN datasets.imported_at
                              ELSE EXCLUDED.imported_at END,
           sealed_at   = NULL",
    )?;
    for d in rows {
        // `imported_at` is the time of the latest batch for a replay: a
        // re-import (same file name) restarts its retention and reopens it
        // (`sealed_at = NULL`) until `seal_idle_replays` archives the new rows.
        // Live `last_event` is capped at now + 5 min (clock skew); replays
        // keep their own (possibly future) timestamps.
        let mut last = d.last_event;
        if d.kind.as_deref() == Some("live") {
            last = last.min(now + MAX_FUTURE);
        }
        let first = d.first_event.min(last);
        st.execute(params![
            d.id,
            text(&d.kind),
            ts(first),
            ts(last),
            ts(now),
            d.flows,
            d.events
        ])
        .context("upserting datasets")?;
    }
    Ok(())
}
