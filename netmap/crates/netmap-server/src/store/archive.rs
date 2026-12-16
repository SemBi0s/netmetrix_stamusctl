//! Hot/cold archive, replay datasets and retention (spec §5.2, §5.3).
//!
//! Layout: `data_dir/<table>/dataset=<dir>/day=YYYY-MM-DD/part-<unix_ms>.parquet`
//! where `<dir>` is [`dataset_dir_name`] of the dataset id. Several parts per
//! day are allowed (late live events, re-imported replays).
//!
//! **Crash safety.** A part is written to `*.tmp`, fsynced and renamed inside
//! the transaction that then deletes the exported hot rows, records the part
//! in `archive_parts` and re-creates the view; the commit is the only point
//! where the part starts to count. A crash before the commit leaves an
//! unlisted `part-*.parquet` (its rows are still hot): views never read it,
//! because they list `archive_parts` explicitly instead of globbing, and
//! [`cleanup_orphans`] deletes it at the next open, with any `*.tmp`.
//!
//! **Consistent snapshot.** COPY and DELETE use the same `(dataset, day)`
//! predicate in one transaction while `&mut self` is held, so no batch can
//! slip in between. Rows arriving later for an archived day go to the hot
//! table and become an extra part at the next run.
//!
//! **IP encoding in Parquet.** DuckDB's Parquet writer stores `UHUGEINT` as
//! DOUBLE (lossy), so each IP column `x` is written as two `UBIGINT` columns
//! `x_hi` (high 64 bits) and `x_lo` (low 64 bits); the `v_<table>` views
//! rebuild `x` as `(x_hi::UHUGEINT << 64) | x_lo`. `TIMESTAMPTZ`, `DATE`,
//! `VARCHAR[]` and the unsigned types round-trip natively.
//!
//! **Partitioning.** `dataset` and `day` are kept as ordinary columns in each
//! file (the directory names are encoded and only for humans/retention), so
//! views read with `hive_partitioning = false`; row-group min/max stats on
//! `day` and `dataset` still let DuckDB skip non-matching files.
//!
//! **Lock time.** Every method takes `&mut self` (the collector's store
//! mutex). [`Store::archive_next`] archives one (table, dataset, day) part
//! per call, so a caller looping on it holds the lock for at most one
//! table-day COPY (≈ 1–2 s per million raw rows on 2 threads, well under a
//! second for a typical day). `roll_over`/`seal_idle_replays` loop the same
//! steps while holding the lock for the whole call. Retention and
//! `delete_dataset` only touch metadata (milliseconds); their file unlinks
//! are deferred to the next maintenance call so in-flight readers never
//! lose a file they listed.
//!
//! **Queries** (Tasks 7–8) use [`scan_sql`], which reads only the parts of
//! one dataset and day range; the `v_<table>` views list every part and are
//! for ad-hoc/health use.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use duckdb::types::Value;
use duckdb::{Connection, params};
use tracing::{error, info};

use super::cold::{ThawCache, compress_file_until, decompress_file, thaw_rel};
use super::{Store, ts};

/// Live data stays hot until this long after the end of its UTC day.
const GRACE: TimeDelta = TimeDelta::minutes(10);
/// A replay with no new event for this long is sealed to Parquet.
const REPLAY_IDLE: TimeDelta = TimeDelta::minutes(10);
/// A part whose export failed is skipped for this long, then tried again.
pub const PART_RETRY: TimeDelta = TimeDelta::minutes(10);
/// `hosts` / `host_names` rows unseen for this many days are dropped.
pub const HOST_RETENTION_DAYS: i64 = 365;

/// Cold files live under `data_dir/cold/` (see [`Store::pack_next`]).
const COLD_DIR: &str = "cold";
const COLD_PREFIX: &str = "cold/";
/// `failed_parts` key prefix of a failed pack (distinct from the archive
/// step's `(table, dataset, day)` keys).
const PACK_KEY: &str = "pack:";

/// Longest encoded directory name before it is shortened with a hash.
const MAX_DIR_NAME: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    pub raw_days: u32,
    pub minute_days: u32,
    pub hour_days: u32,
    pub replay_days: u32,
}

impl Default for Retention {
    fn default() -> Self {
        Retention {
            raw_days: 30,
            minute_days: 7,
            hour_days: 365,
            replay_days: 30,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Raw,
    Minute,
    Hour,
}

struct Table {
    name: &'static str,
    kind: Kind,
    /// UHUGEINT columns, split into `_hi`/`_lo` in Parquet.
    ips: &'static [&'static str],
    /// Sort order of the exported rows (time, then source).
    order: &'static str,
    /// Rollups: `GROUP BY` key columns and summed columns, for compaction.
    compact: Option<(&'static str, &'static [&'static str])>,
}

const CONV_KEYS: &str =
    "dataset, bucket, day, src_ip, dst_ip, proto, src_port, dst_port, app_proto";
const CONV_SUMS: &[&str] = &["bytes_ts", "bytes_tc", "pkts", "flows"];
const HOST_KEYS: &str = "dataset, bucket, day, ip";
const HOST_SUMS: &[&str] = &["bytes_out", "bytes_in", "flows_out", "flows_in"];
const SRC_DST: &[&str] = &["src_ip", "dst_ip"];
const TS_SRC: &str = "ts, src_ip_hi, src_ip_lo";
const BUCKET_SRC: &str = "bucket, src_ip_hi, src_ip_lo";

const TABLES: &[Table] = &[
    Table {
        name: "flows",
        kind: Kind::Raw,
        ips: SRC_DST,
        order: "ts_end, src_ip_hi, src_ip_lo",
        compact: None,
    },
    Table {
        name: "dns",
        kind: Kind::Raw,
        ips: SRC_DST,
        order: TS_SRC,
        compact: None,
    },
    Table {
        name: "tls",
        kind: Kind::Raw,
        ips: SRC_DST,
        order: TS_SRC,
        compact: None,
    },
    Table {
        name: "http",
        kind: Kind::Raw,
        ips: SRC_DST,
        order: TS_SRC,
        compact: None,
    },
    Table {
        name: "files",
        kind: Kind::Raw,
        ips: SRC_DST,
        order: TS_SRC,
        compact: None,
    },
    Table {
        name: "alerts",
        kind: Kind::Raw,
        ips: SRC_DST,
        order: TS_SRC,
        compact: None,
    },
    Table {
        name: "conv_1m",
        kind: Kind::Minute,
        ips: SRC_DST,
        order: BUCKET_SRC,
        compact: Some((CONV_KEYS, CONV_SUMS)),
    },
    Table {
        name: "conv_1h",
        kind: Kind::Hour,
        ips: SRC_DST,
        order: BUCKET_SRC,
        compact: Some((CONV_KEYS, CONV_SUMS)),
    },
    Table {
        name: "host_1m",
        kind: Kind::Minute,
        ips: &["ip"],
        order: "bucket, ip_hi, ip_lo",
        compact: Some((HOST_KEYS, HOST_SUMS)),
    },
    Table {
        name: "host_1h",
        kind: Kind::Hour,
        ips: &["ip"],
        order: "bucket, ip_hi, ip_lo",
        compact: Some((HOST_KEYS, HOST_SUMS)),
    },
];

/// Other tables carrying `dataset` (not archived, cleared by `delete_dataset`).
const DATASET_TABLES: &[&str] = &["hosts", "host_names"];

/// Directory name for a dataset id: bytes outside `[A-Za-z0-9._-]` are
/// percent-encoded (so `/`, `'`, `%` and non-ASCII never reach a path or SQL
/// literal unescaped; the mapping is injective). The whole ids `.` and `..`
/// become `%2E` and `%2E%2E` (a plain encoding never contains `%2E`); `""`
/// is refused (the collector never produces it). Encodings longer than 200 bytes are cut and suffixed with
/// `~<fnv64 hex>` (`~` never appears in a plain encoding). The original id is
/// kept in the files, `archive_parts` and `datasets`.
pub fn dataset_dir_name(id: &str) -> Result<String> {
    match id {
        "" => bail!("identifiant de jeu de données vide"),
        "." => return Ok("%2E".to_owned()),
        ".." => return Ok("%2E%2E".to_owned()),
        _ => {}
    }
    let mut out = String::with_capacity(id.len());
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    if out.len() > MAX_DIR_NAME {
        let mut cut = 150;
        // Never split a %XX escape.
        while out.as_bytes()[cut - 1] == b'%' || out.as_bytes()[cut - 2] == b'%' {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str(&format!("~{:016x}", fnv1a(id.as_bytes())));
    }
    Ok(out)
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// SQL string literal (for paths only; ids are always bound as parameters).
fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn path_str(p: &Path) -> Result<&str> {
    p.to_str()
        .with_context(|| format!("non UTF-8 path {}", p.display()))
}

/// `SELECT` for one table's parquet side: IPs split into `_hi`/`_lo`.
fn split_ips(t: &Table, from: &str) -> String {
    let mut cols = Vec::new();
    for c in t.ips {
        cols.push(format!("({c} >> 64)::UBIGINT AS {c}_hi"));
        cols.push(format!(
            "({c} & 18446744073709551615::UHUGEINT)::UBIGINT AS {c}_lo"
        ));
    }
    format!(
        "SELECT * EXCLUDE ({}), {} FROM ({from}) ORDER BY {}",
        t.ips.join(", "),
        cols.join(", "),
        t.order
    )
}

fn export_query(t: &Table) -> String {
    let src = match t.compact {
        None => format!("SELECT * FROM {} WHERE dataset = ? AND day = ?", t.name),
        Some((keys, sums)) => {
            let sums = sums
                .iter()
                .map(|c| format!("sum({c})::UBIGINT AS {c}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "SELECT {keys}, {sums} FROM {} WHERE dataset = ? AND day = ? GROUP BY {keys}",
                t.name
            )
        }
    };
    split_ips(t, &src)
}

/// `SELECT` over the given parts (paths relative to `data_dir`), IPs rebuilt
/// as `UHUGEINT`. `union_by_name` tolerates parts written by an older schema
/// (views); the query helper omits it because the schema is fixed.
fn parquet_select(
    t: &Table,
    data_dir: &Path,
    files: &[String],
    union_by_name: bool,
) -> Result<String> {
    let list = files
        .iter()
        .map(|f| Ok(lit(path_str(&data_dir.join(f))?)))
        .collect::<Result<Vec<_>>>()?
        .join(", ");
    let excl = t
        .ips
        .iter()
        .flat_map(|c| [format!("{c}_hi"), format!("{c}_lo")])
        .collect::<Vec<_>>()
        .join(", ");
    let rebuilt = t
        .ips
        .iter()
        .map(|c| format!("(({c}_hi::UHUGEINT << 64) | {c}_lo::UHUGEINT) AS {c}"))
        .collect::<Vec<_>>()
        .join(", ");
    let ubn = if union_by_name {
        ", union_by_name = true"
    } else {
        ""
    };
    Ok(format!(
        "SELECT * EXCLUDE ({excl}), {rebuilt} FROM read_parquet([{list}], \
         hive_partitioning = false{ubn})"
    ))
}

fn table(name: &str) -> Result<&'static Table> {
    TABLES
        .iter()
        .find(|t| t.name == name)
        .with_context(|| format!("unknown archived table {name:?}"))
}

/// (Re)creates `v_<table>`: hot table `UNION ALL BY NAME` the listed parts.
/// For ad-hoc and health use: it lists every part, so API queries use
/// [`scan_sql`] instead.
fn refresh_view(conn: &Connection, data_dir: &Path, t: &Table) -> Result<()> {
    let mut st = conn.prepare(
        "SELECT file FROM archive_parts WHERE table_name = ? AND NOT cold ORDER BY file",
    )?;
    let files: Vec<String> = st
        .query_map([t.name], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let sql = if files.is_empty() {
        format!("CREATE OR REPLACE VIEW v_{0} AS SELECT * FROM {0}", t.name)
    } else {
        format!(
            "CREATE OR REPLACE VIEW v_{0} AS SELECT * FROM {0} UNION ALL BY NAME {1}",
            t.name,
            parquet_select(t, data_dir, &files, true)?
        )
    };
    conn.execute_batch(&sql)
        .with_context(|| format!("refreshing view v_{}", t.name))
}

/// Cold archive files an API query needs unpacked first ([`scan_sql`]):
/// the reader pool pins (unpacks) `files` and runs the query again.
#[derive(Debug, thiserror::Error)]
#[error("cold archive files must be unpacked first")]
pub struct ColdMissing {
    /// Cold file paths, relative to the data directory.
    pub files: Vec<String>,
}

thread_local! {
    /// Cold files the query running on this thread holds pinned
    /// ([`with_cold_pins`]).
    static HELD_COLD: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs `f` with `held` as the cold files the calling query holds pinned
/// (its own [`ThawGuard`](super::ThawGuard)s, alive for the whole of `f`):
/// [`scan_sql`] resolves only those. A copy pinned by another query is never
/// read without a pin of this one (its last unpin may delete a doomed copy
/// mid-read). The previous set is restored afterwards, even on a panic.
pub fn with_cold_pins<R>(held: &[String], f: impl FnOnce() -> R) -> R {
    struct Restore(Vec<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let prev = std::mem::take(&mut self.0);
            HELD_COLD.with(|h| *h.borrow_mut() = prev);
        }
    }
    let prev = HELD_COLD.with(|h| std::mem::replace(&mut *h.borrow_mut(), held.to_vec()));
    let _restore = Restore(prev);
    f()
}

fn holds_cold(rel: &str) -> bool {
    HELD_COLD.with(|h| h.borrow().iter().any(|f| f == rel))
}

/// Query source for one archived table, restricted to `dataset` and the
/// inclusive UTC day range `[from, to]`: the hot table filtered on both,
/// `UNION ALL BY NAME` a `read_parquet` of **only** the parts of that dataset
/// and range (from `archive_parts`). Returns a `SELECT` to use as
/// `FROM (<sql>) AS s` and its parameters (bind them first, in order).
///
/// - Run the `archive_parts` read and the query in **one read transaction**
///   on the same connection: a part committed in between would otherwise
///   leave its rows neither hot (deleted) nor listed (not yet read).
/// - Cold rows (packed days, see [`Store::pack_next`]) are read through
///   their unpacked copy when the calling query holds it pinned
///   ([`with_cold_pins`]). Otherwise the call fails with [`ColdMissing`]
///   listing every such cold file of the range (it never unpacks: that runs
///   outside any transaction, see `ReaderPool::run_blocking`). For API
///   queries; the baseline uses [`scan_sql_warm`].
/// - Always also bound `ts`/`bucket` in the outer query; IP filters cannot
///   use Parquet statistics (IPs are stored as `_hi`/`_lo` and rebuilt), so
///   a query on a host must carry a day/time bound to stay cheap.
pub fn scan_sql(
    conn: &Connection,
    data_dir: &Path,
    table_name: &str,
    dataset: &str,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<(String, Vec<Value>)> {
    scan_sql_mode(conn, data_dir, table_name, dataset, from, to, true)
}

/// [`scan_sql`] ignoring cold rows (as if packed days held no archived
/// rows): never needs an unpack. For the baseline (`baseline/*`) only.
pub fn scan_sql_warm(
    conn: &Connection,
    data_dir: &Path,
    table_name: &str,
    dataset: &str,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<(String, Vec<Value>)> {
    scan_sql_mode(conn, data_dir, table_name, dataset, from, to, false)
}

fn scan_sql_mode(
    conn: &Connection,
    data_dir: &Path,
    table_name: &str,
    dataset: &str,
    from: NaiveDate,
    to: NaiveDate,
    with_cold: bool,
) -> Result<(String, Vec<Value>)> {
    let t = table(table_name)?;
    let (from, to) = (from.to_string(), to.to_string());
    let rows: Vec<(String, bool)> = conn
        .prepare(
            "SELECT file, cold FROM archive_parts WHERE table_name = ? AND dataset = ? \
             AND day BETWEEN ?::DATE AND ?::DATE ORDER BY file",
        )?
        .query_map(params![t.name, dataset, from, to], |r| {
            Ok((r.get(0)?, r.get::<_, Option<bool>>(1)?.unwrap_or(false)))
        })?
        .collect::<Result<_, _>>()?;
    let mut files = Vec::with_capacity(rows.len());
    let mut missing = Vec::new();
    for (file, cold) in rows {
        if !cold {
            files.push(file);
        } else if with_cold {
            if holds_cold(&file) {
                files.push(thaw_rel(&file)?);
            } else {
                missing.push(file);
            }
        }
    }
    if !missing.is_empty() {
        return Err(anyhow::Error::new(ColdMissing { files: missing }));
    }
    let hot = format!(
        "SELECT * FROM {} WHERE dataset = ? AND day BETWEEN ?::DATE AND ?::DATE",
        t.name
    );
    let sql = if files.is_empty() {
        hot
    } else {
        format!(
            "{hot} UNION ALL BY NAME {}",
            parquet_select(t, data_dir, &files, false)?
        )
    };
    let params = vec![
        Value::Text(dataset.to_owned()),
        Value::Text(from),
        Value::Text(to),
    ];
    Ok((sql, params))
}

pub(super) fn refresh_all(conn: &Connection, data_dir: &Path) -> Result<()> {
    for t in TABLES {
        refresh_view(conn, data_dir, t)?;
    }
    Ok(())
}

/// At open: deletes unlisted `part-*.parquet` (unfinished exports whose rows
/// are still hot, or parts unlisted by retention/`delete_dataset` whose
/// deferred unlink did not happen) and every `*.tmp`, forgets listed parts
/// whose file has vanished, then refreshes the views.
///
/// Limitation: a listed part removed from disk **while the server runs** is
/// only noticed here; until the next restart, queries reading it fail with an
/// I/O error (views and [`scan_sql`] still list it).
pub(super) fn startup(conn: &Connection, data_dir: &Path) -> Result<()> {
    let listed: HashSet<String> = conn
        .prepare("SELECT file FROM archive_parts")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for t in TABLES {
        let root = data_dir.join(t.name);
        for f in files_under(&root) {
            let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let rel = f
                .strip_prefix(data_dir)
                .ok()
                .and_then(|r| r.to_str())
                .map(str::to_owned);
            let orphan = name.ends_with(".tmp")
                || (name.starts_with("part-")
                    && name.ends_with(".parquet")
                    && !rel.is_some_and(|r| listed.contains(&r)));
            if orphan {
                tracing::warn!(file = %f.display(), "removing unfinished archive part");
                fs::remove_file(&f).with_context(|| format!("removing {}", f.display()))?;
                prune_dirs(&f, data_dir);
            }
        }
        // Cold files: an unlisted one is a pack that never committed (the
        // day is still warm).
        for f in files_under(&data_dir.join(COLD_DIR).join(t.name)) {
            let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let rel = f
                .strip_prefix(data_dir)
                .ok()
                .and_then(|r| r.to_str())
                .map(str::to_owned);
            let orphan = name.ends_with(".tmp")
                || (name.starts_with("cold-")
                    && name.ends_with(".parquet.zst")
                    && !rel.is_some_and(|r| listed.contains(&r)));
            if orphan {
                tracing::warn!(file = %f.display(), "removing unfinished cold file");
                fs::remove_file(&f).with_context(|| format!("removing {}", f.display()))?;
                prune_dirs(&f, data_dir);
            }
        }
    }
    ThawCache::for_dir(data_dir)
        .clear_all()
        .context("emptying the unpacked copies")?;
    for rel in &listed {
        if !data_dir.join(rel).is_file() {
            tracing::warn!(file = %rel, "archived part missing on disk; forgetting it");
            conn.execute("DELETE FROM archive_parts WHERE file = ?", [rel])?;
        }
    }
    refresh_all(conn, data_dir)
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            match e.file_type() {
                Ok(ft) if ft.is_dir() => out.extend(files_under(&p)),
                Ok(ft) if ft.is_file() => out.push(p),
                _ => {}
            }
        }
    }
    out
}

/// Removes the now-empty `day=` and `dataset=` directories above `file`.
fn prune_dirs(file: &Path, data_dir: &Path) {
    let mut dir = file.parent();
    for _ in 0..2 {
        match dir {
            Some(d) if d != data_dir && fs::remove_dir(d).is_ok() => dir = d.parent(),
            _ => break,
        }
    }
}

fn remove_parts(data_dir: &Path, files: &[String]) {
    forget_thawed(data_dir, files);
    for rel in files {
        let p = data_dir.join(rel);
        if let Err(e) = fs::remove_file(&p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            // Unlisted: removed by the next open's cleanup.
            tracing::warn!(file = %p.display(), error = %e, "could not remove archive part");
        }
        prune_dirs(&p, data_dir);
    }
}

/// The cold files among `files` are going away: drops their unpacked copies
/// now if unpinned, else at their last unpin.
fn forget_thawed(data_dir: &Path, files: &[String]) {
    let mut cold = files
        .iter()
        .filter(|f| f.starts_with(COLD_PREFIX))
        .peekable();
    if cold.peek().is_some() {
        let cache = ThawCache::for_dir(data_dir);
        for rel in cold {
            cache.forget(rel);
        }
    }
}

fn fsync_dir(dir: &Path) {
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
}

/// Hot days of `dataset` in `table`, oldest first, optionally only days
/// `< before`.
fn hot_days(
    conn: &Connection,
    table: &str,
    dataset: &str,
    before: Option<&str>,
) -> Result<Vec<String>> {
    let days = conn
        .prepare(&format!(
            "SELECT DISTINCT day::VARCHAR AS d FROM {table} WHERE dataset = ? \
             AND (?::DATE IS NULL OR day < ?::DATE) ORDER BY d"
        ))?
        .query_map(params![dataset, before, before], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(days)
}

/// What [`Store::next_part`] did.
enum Step {
    /// A part was archived, or its failure recorded.
    Did,
    /// Nothing to archive, but parts that failed are waiting for a retry.
    Waiting,
    Nothing,
}

impl Store {
    /// One maintenance step for Task 9: archives at most **one**
    /// (table, dataset, day) part — a live day past the grace first, else a
    /// day of an idle unsealed replay — or marks a fully archived idle replay
    /// sealed. Returns `false` when there is nothing left to do. The store
    /// lock is thus held for at most one table-day COPY per call; call it in
    /// a loop (releasing the lock in between) until it returns `false`.
    /// Also performs the unlinks deferred by earlier calls.
    pub fn archive_next(&mut self, now: DateTime<Utc>) -> Result<bool> {
        self.flush_unlinks(now);
        if self.next_live(now)? {
            return Ok(true);
        }
        self.next_replay(now)
    }

    /// Archives every live day older than `today(now - 10 min)`.
    /// Equivalent to looping [`Store::archive_next`] over live days.
    pub fn roll_over(&mut self, now: DateTime<Utc>) -> Result<()> {
        self.flush_unlinks(now);
        while self.next_live(now)? {}
        Ok(())
    }

    /// Archives all hot days of unsealed replay datasets idle for more than
    /// 10 min (no batch since `imported_at`, which every batch refreshes) and
    /// marks them sealed. A batch for a sealed replay reopens it
    /// (`sealed_at = NULL`), so its new rows become extra parts here.
    pub fn seal_idle_replays(&mut self, now: DateTime<Utc>) -> Result<()> {
        self.flush_unlinks(now);
        while self.next_replay(now)? {}
        Ok(())
    }

    fn next_live(&mut self, now: DateTime<Utc>) -> Result<bool> {
        let cutoff = (now - GRACE).date_naive().to_string();
        Ok(matches!(
            self.next_part("live", Some(&cutoff), now)?,
            Step::Did
        ))
    }

    fn next_replay(&mut self, now: DateTime<Utc>) -> Result<bool> {
        let ids: Vec<String> = self
            .conn
            .prepare(
                "SELECT id FROM datasets WHERE kind = 'replay' AND sealed_at IS NULL \
                 AND imported_at <= ? AND id <> '' ORDER BY id",
            )?
            .query_map([ts(now - REPLAY_IDLE)], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for id in ids {
            match self.next_part(&id, None, now)? {
                Step::Did => return Ok(true),
                // Not sealed while a part is still hot: the next replay.
                Step::Waiting => continue,
                Step::Nothing => {
                    self.conn.execute(
                        "UPDATE datasets SET sealed_at = ? WHERE id = ? AND sealed_at IS NULL",
                        params![ts(now), id],
                    )?;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Archives the oldest hot part of `dataset` (days `< before`), skipping
    /// parts that failed less than [`PART_RETRY`] ago. A failing part is
    /// logged and skipped, so it never blocks the parts after it (nor the
    /// hot file's size); it is tried again once its delay has passed.
    fn next_part(
        &mut self,
        dataset: &str,
        before: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Step> {
        let mut waiting = false;
        for t in TABLES {
            for day in hot_days(&self.conn, t.name, dataset, before)? {
                let k = (t.name.to_owned(), dataset.to_owned(), day.clone());
                if self.failed_parts.get(&k).is_some_and(|at| now < *at) {
                    waiting = true;
                    continue;
                }
                match self.archive_part(t, dataset, &day) {
                    Ok(()) => {
                        if self.failed_parts.remove(&k).is_some() {
                            info!(
                                table = t.name,
                                dataset, day, "archive part retried successfully"
                            );
                        }
                    }
                    Err(e) => {
                        error!(
                            table = t.name,
                            dataset,
                            day,
                            "archiving a part failed: {e:#}; skipped, retried in {} min",
                            PART_RETRY.num_minutes()
                        );
                        self.failed_parts.insert(k, now + PART_RETRY);
                    }
                }
                return Ok(Step::Did);
            }
        }
        Ok(if waiting {
            Step::Waiting
        } else {
            Step::Nothing
        })
    }

    /// Deletes live days older than each table's window, replays imported
    /// more than `replay_days` ago and **live** hosts/names unseen for 365
    /// days (replay hosts go with their dataset). Rollups still inside their
    /// own window are kept. Unlisted files are unlinked by the next
    /// maintenance call (or the next open), so in-flight readers that listed
    /// them never hit a missing file.
    pub fn apply_retention(&mut self, now: DateTime<Utc>, r: &Retention) -> Result<()> {
        self.flush_unlinks(now);
        let today = now.date_naive();
        for t in TABLES {
            let days = match t.kind {
                Kind::Raw => r.raw_days,
                Kind::Minute => r.minute_days,
                Kind::Hour => r.hour_days,
            };
            let cutoff = (today - TimeDelta::days(i64::from(days))).to_string();
            let tx = self.conn.transaction()?;
            let files: Vec<String> = tx
                .prepare(
                    "SELECT file FROM archive_parts WHERE table_name = ? AND dataset = 'live' \
                     AND day < ?::DATE",
                )?
                .query_map(params![t.name, cutoff], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            tx.execute(
                "DELETE FROM archive_parts WHERE table_name = ? AND dataset = 'live' AND day < ?::DATE",
                params![t.name, cutoff],
            )?;
            tx.execute(
                &format!(
                    "DELETE FROM {} WHERE dataset = 'live' AND day < ?::DATE",
                    t.name
                ),
                [&cutoff],
            )?;
            refresh_view(&tx, &self.data_dir, t)?;
            tx.commit().context("committing retention")?;
            forget_thawed(&self.data_dir, &files);
            self.pending_unlink
                .extend(files.into_iter().map(|f| (f, None)));
        }

        let old: Vec<String> = self
            .conn
            .prepare(
                "SELECT id FROM datasets WHERE kind = 'replay' AND imported_at < ? ORDER BY id",
            )?
            .query_map([ts(now - TimeDelta::days(i64::from(r.replay_days)))], |r| {
                r.get(0)
            })?
            .collect::<Result<_, _>>()?;
        for id in old {
            self.unlist_dataset(&id)?;
        }

        let unseen = ts(now - TimeDelta::days(HOST_RETENTION_DAYS));
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM hosts WHERE dataset = 'live' AND last_seen < ?",
            [&unseen],
        )?;
        tx.execute(
            "DELETE FROM host_names WHERE dataset = 'live' AND last_seen < ?",
            [&unseen],
        )?;
        tx.commit().context("committing host retention")?;
        Ok(())
    }

    /// Removes a replay dataset: hot rows, `archive_parts` and its `datasets`
    /// row now; its files at the next maintenance call (or open). Refuses
    /// `live`; deleting an unknown id is a no-op.
    pub fn delete_dataset(&mut self, id: &str) -> Result<()> {
        if id == "live" {
            bail!("le jeu de données « live » (Direct) ne peut pas être supprimé");
        }
        self.flush_unlinks(Utc::now());
        self.unlist_dataset(id)
    }

    fn unlist_dataset(&mut self, id: &str) -> Result<()> {
        self.failed_parts.retain(|(_, ds, _), _| ds != id);
        let tx = self.conn.transaction()?;
        let files: Vec<String> = tx
            .prepare("SELECT file FROM archive_parts WHERE dataset = ?")?
            .query_map([id], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for t in TABLES
            .iter()
            .map(|t| t.name)
            .chain(DATASET_TABLES.iter().copied())
        {
            tx.execute(&format!("DELETE FROM {t} WHERE dataset = ?"), [id])?;
        }
        tx.execute("DELETE FROM archive_parts WHERE dataset = ?", [id])?;
        tx.execute("DELETE FROM datasets WHERE id = ?", [id])?;
        refresh_all(&tx, &self.data_dir)?;
        tx.commit().context("committing dataset deletion")?;
        forget_thawed(&self.data_dir, &files);
        self.pending_unlink
            .extend(files.into_iter().map(|f| (f, None)));
        Ok(())
    }

    /// Unlinks the files unlisted by earlier calls whose not-before time
    /// (if any: packing sets one, see [`PACK_UNLINK_GRACE`]) is reached.
    fn flush_unlinks(&mut self, now: DateTime<Utc>) {
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending_unlink)
            .into_iter()
            .partition(|(_, at)| at.is_none_or(|at| at <= now));
        self.pending_unlink = later;
        let files: Vec<String> = due.into_iter().map(|(f, _)| f).collect();
        remove_parts(&self.data_dir, &files);
    }

    /// (Re)creates every `v_<table>` view from the hot table and the parts
    /// listed in `archive_parts` (never a glob: unlisted files are ignored).
    pub fn refresh_views(&self) -> Result<()> {
        refresh_all(&self.conn, &self.data_dir)
    }

    /// [`scan_sql`] on the store's own connection.
    pub fn scan_sql(
        &self,
        table: &str,
        dataset: &str,
        from: NaiveDate,
        to: NaiveDate,
    ) -> Result<(String, Vec<Value>)> {
        scan_sql(&self.conn, &self.data_dir, table, dataset, from, to)
    }

    /// Directory holding `netmap.duckdb` and the archive.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Exports the hot rows of one (table, dataset, day) to a new part and
    /// deletes them, atomically (see the module docs).
    fn archive_part(&mut self, t: &Table, dataset: &str, day: &str) -> Result<()> {
        let rel_dir = format!(
            "{}/dataset={}/day={day}",
            t.name,
            dataset_dir_name(dataset)?
        );
        let dir = self.data_dir.join(&rel_dir);
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let mut ms = Utc::now().timestamp_millis();
        let (rel, path, tmp) = loop {
            let rel = format!("{rel_dir}/part-{ms}.parquet");
            let path = self.data_dir.join(&rel);
            let tmp = path.with_extension("parquet.tmp");
            if !path.exists() && !tmp.exists() {
                break (rel, path, tmp);
            }
            ms += 1;
        };

        let tx = self.conn.transaction()?;
        let copy = format!(
            "COPY ({}) TO {} (FORMAT parquet, COMPRESSION zstd)",
            export_query(t),
            lit(path_str(&tmp)?)
        );
        let exported = tx
            .execute(&copy, params![dataset, day])
            .with_context(|| format!("exporting {rel}"))?;
        if exported == 0 {
            // Callers only ask for days that have hot rows: never loop on this.
            drop(tx);
            let _ = fs::remove_file(&tmp);
            prune_dirs(&tmp, &self.data_dir);
            bail!("no row exported for {rel}");
        }
        let result = (|| -> Result<()> {
            fs::File::open(&tmp)?.sync_all()?;
            fs::rename(&tmp, &path).with_context(|| format!("renaming {}", tmp.display()))?;
            fsync_dir(&dir);
            tx.execute(
                &format!("DELETE FROM {} WHERE dataset = ? AND day = ?::DATE", t.name),
                params![dataset, day],
            )?;
            tx.execute(
                "INSERT INTO archive_parts (table_name, dataset, day, file, rows, created_at) \
                 VALUES (?, ?, ?::DATE, ?, ?, ?)",
                params![t.name, dataset, day, rel, exported as u64, ts(Utc::now())],
            )?;
            refresh_view(&tx, &self.data_dir, t)?;
            tx.commit().context("committing archive part")?;
            Ok(())
        })();
        if let Err(e) = result {
            // Not committed: the rows are still hot, the file must not stay.
            let _ = fs::remove_file(&tmp);
            let _ = fs::remove_file(&path);
            return Err(e);
        }
        Ok(())
    }
}

/// True if `(table, dataset, day)` has a cold file in `archive_parts` (it may
/// also have warm parts: late rows archived after the day was packed).
pub fn is_cold_day(conn: &Connection, table: &str, dataset: &str, day: NaiveDate) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT count(*) > 0 FROM archive_parts WHERE table_name = ? AND dataset = ? \
         AND day = ?::DATE AND cold",
        params![table, dataset, day.to_string()],
        |r| r.get(0),
    )?)
}

/// `count(*)` and order-independent content hash of Parquet files: the sum
/// of the row hashes (a XOR would let identical pairs cancel out).
fn ledger(conn: &Connection, files: &[&Path]) -> Result<(u64, i128)> {
    let list = files
        .iter()
        .map(|f| Ok(lit(path_str(f)?)))
        .collect::<Result<Vec<_>>>()?
        .join(", ");
    Ok(conn.query_row(
        &format!(
            "SELECT count(*)::UBIGINT, coalesce(sum(hash(p)::HUGEINT), 0)::HUGEINT FROM \
             read_parquet([{list}], hive_partitioning = false, union_by_name = true) p"
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

/// Packing (design `2026-12-16-netmap-cold-storage`): the warm parts of one
/// live (table, day) older than the cold boundary become one cold file,
/// `cold/<table>/dataset=live/day=D/cold-<ms>.parquet.zst` (the parts merged
/// as one uncompressed Parquet, wrapped in zstd, see `store/cold.rs`).
///
/// **Lock time.** The heavy work (merge, zstd-19, verification) runs in
/// [`prepare_pack`], which needs no [`Store`]; only the two short steps
/// around it take the store lock. The maintenance loop calls, per step:
///
/// ```text
/// let plan = lock(store).pack_plan(now, cold_after_days)?;   // short
/// let Some(plan) = plan else { break };                    // nothing to do
/// let conn = lock(store).reader()?;                        // or one kept
/// let packed = prepare_pack(&conn, &plan);                 // NO lock: slow
/// let more = lock(store).finish_pack(plan, packed, now)?;  // short
/// ```
///
/// [`Store::pack_next`] does the three in one call (tests, tools).
///
/// **Crash safety.** Every intermediate file is a `*.tmp`; the cold file is
/// renamed into place and fsynced, and only then one transaction swaps the
/// warm rows of `archive_parts` for the cold row. A crash before the commit
/// leaves an unlisted cold file (removed at the next open) and a fully warm
/// day; after it, warm parts left on disk are unlisted (removed likewise).
/// If the day's warm parts changed while the file was prepared (a late part,
/// retention), [`Store::finish_pack`] discards it; the day is planned again.
///
/// **Readers.** Warm parts unlisted by a pack are unlinked only
/// [`PACK_UNLINK_GRACE`] after the commit, so a query that listed them just
/// before still finds them.
#[derive(Debug)]
pub struct PackPlan {
    table: &'static Table,
    day: String,
    /// The warm parts to merge (relative to `data_dir`), as listed.
    warm: Vec<String>,
    data_dir: PathBuf,
    /// Test hook ([`Store::corrupt_next_pack`]): the verification fails.
    corrupt: bool,
}

impl PackPlan {
    pub fn table(&self) -> &'static str {
        self.table.name
    }
    pub fn day(&self) -> &str {
        &self.day
    }
    fn failure_key(&self) -> (String, String, String) {
        (
            format!("{PACK_KEY}{}", self.table.name),
            "live".to_owned(),
            self.day.clone(),
        )
    }
}

impl std::fmt::Debug for Table {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

/// A verified cold file renamed into place but not listed yet (made by
/// [`prepare_pack`], committed or discarded by [`Store::finish_pack`]).
#[derive(Debug)]
pub struct PackedFile {
    rel: String,
    path: PathBuf,
    rows: u64,
}

/// Grace before the warm parts unlisted by a pack are unlinked: longer than
/// the longest read that may have listed them (a CSV export,
/// `Limits::export_deadline` = 10 min; JSON routes 30 s).
pub const PACK_UNLINK_GRACE: TimeDelta = TimeDelta::minutes(15);

/// [`prepare_pack`] gave up because its `stop` said so (shutdown): not a
/// failure, the day is simply planned again later.
#[derive(Debug)]
pub struct PackStopped;

impl std::fmt::Display for PackStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("packing stopped (shutdown)")
    }
}

impl std::error::Error for PackStopped {}

/// Period at which a running merge checks `stop`.
const STOP_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Runs `f` (statements on `conn`), interrupting them once `stop()` holds.
fn interruptible<R>(
    conn: &Connection,
    stop: &(dyn Fn() -> bool + Sync),
    f: impl FnOnce() -> R,
) -> R {
    let handle = conn.interrupt_handle();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|sc| {
        sc.spawn(|| {
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                if stop() {
                    handle.interrupt();
                    return;
                }
                std::thread::sleep(STOP_POLL);
            }
        });
        let r = f();
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        r
    })
}

/// Merges, compresses and verifies the cold file of `plan`, then renames it
/// into place (unlisted). Slow (a whole day through zstd-19): call it
/// **without** the store lock, on a reader connection (it only reads the
/// plan's Parquet files, never a table). Every `*.tmp` is removed whatever
/// happens; on error no cold file is left.
///
/// `stop` is checked between the steps and during the compression, and
/// interrupts the merge: once it holds, this returns a [`PackStopped`]
/// error within a fraction of a second (nothing switched, all removed).
pub fn prepare_pack(
    conn: &Connection,
    plan: &PackPlan,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<PackedFile> {
    if stop() {
        return Err(PackStopped.into());
    }
    let t = plan.table;
    let day = &plan.day;
    let rel_dir = format!(
        "{COLD_DIR}/{}/dataset={}/day={day}",
        t.name,
        dataset_dir_name("live")?
    );
    let dir = plan.data_dir.join(&rel_dir);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut ms = Utc::now().timestamp_millis();
    let (rel, path) = loop {
        let rel = format!("{rel_dir}/cold-{ms}.parquet.zst");
        let path = plan.data_dir.join(&rel);
        if !path.exists() {
            break (rel, path);
        }
        ms += 1;
    };
    let stem = dir.join(format!("cold-{ms}"));
    let plain = stem.with_extension("parquet.tmp");
    let packed = stem.with_extension("parquet.zst.tmp");
    let verify = stem.with_extension("verify.parquet.tmp");
    let warm_paths: Vec<PathBuf> = plan.warm.iter().map(|f| plan.data_dir.join(f)).collect();
    let warm_refs: Vec<&Path> = warm_paths.iter().map(PathBuf::as_path).collect();

    let check = || -> Result<()> {
        if stop() {
            Err(PackStopped.into())
        } else {
            Ok(())
        }
    };
    let written = (|| -> Result<u64> {
        let list = warm_refs
            .iter()
            .map(|f| Ok(lit(path_str(f)?)))
            .collect::<Result<Vec<_>>>()?
            .join(", ");
        let merge = format!(
            "COPY (SELECT * FROM read_parquet([{list}], hive_partitioning = false, \
             union_by_name = true) ORDER BY {}) TO {} \
             (FORMAT parquet, COMPRESSION uncompressed)",
            t.order,
            lit(path_str(&plain)?)
        );
        let rows = interruptible(conn, stop, || conn.execute(&merge, []))
            .with_context(|| format!("merging the warm parts of {rel}"))?;
        check()?;
        compress_file_until(&plain, &packed, stop)?;
        check()?;
        decompress_file(&packed, &verify)?;
        check()?;
        let want = ledger(conn, &warm_refs)?;
        let mut got = ledger(conn, &[verify.as_path()])?;
        if plan.corrupt {
            got.1 = got.1.wrapping_add(1);
        }
        check()?;
        if want != got || want.0 != rows as u64 {
            bail!(
                "cold file {rel} does not match its warm parts \
                 (rows/hash {got:?} vs {want:?}, {rows} written)"
            );
        }
        fs::rename(&packed, &path).with_context(|| format!("renaming {}", packed.display()))?;
        fsync_dir(&dir);
        Ok(want.0)
    })();
    for f in [&plain, &packed, &verify] {
        let _ = fs::remove_file(f);
    }
    match written {
        Ok(rows) => Ok(PackedFile { rel, path, rows }),
        Err(e) => {
            prune_dirs(&plain, &plan.data_dir);
            // An interrupted merge fails with DuckDB's own error.
            if stop() && e.downcast_ref::<PackStopped>().is_none() {
                return Err(e.context(PackStopped));
            }
            Err(e)
        }
    }
}

impl Store {
    /// Packs at most one (table, `live`, day), all three steps under `&mut
    /// self`: [`pack_plan`](Self::pack_plan), [`prepare_pack`] on the
    /// writer connection, [`finish_pack`](Self::finish_pack). The server's
    /// maintenance loop runs the middle step without the lock instead.
    pub fn pack_next(&mut self, now: DateTime<Utc>, cold_after_days: u32) -> Result<bool> {
        let Some(plan) = self.pack_plan(now, cold_after_days)? else {
            return Ok(false);
        };
        let packed = prepare_pack(&self.conn, &plan, &|| false);
        self.finish_pack(plan, packed, now)
    }

    /// Short, under the lock. Performs the due deferred unlinks, then picks
    /// the next (table, `live`, day) to pack: a Raw or Hour table, a day
    /// older than `today(now) - cold_after_days` with warm parts, not waiting
    /// for the retry of an earlier failure. `None` when nothing is eligible,
    /// when `cold_after_days == 0` or while the baseline seed is not `done`.
    pub fn pack_plan(
        &mut self,
        now: DateTime<Utc>,
        cold_after_days: u32,
    ) -> Result<Option<PackPlan>> {
        self.flush_unlinks(now);
        if cold_after_days == 0 {
            return Ok(None);
        }
        let seeded =
            crate::baseline::store::meta_get(&self.conn, crate::baseline::state::SEED_STATE)?
                .as_deref()
                == Some("done");
        if !seeded {
            return Ok(None);
        }
        let boundary = (now.date_naive() - TimeDelta::days(i64::from(cold_after_days))).to_string();
        for t in TABLES
            .iter()
            .filter(|t| matches!(t.kind, Kind::Raw | Kind::Hour))
        {
            let days: Vec<String> = self
                .conn
                .prepare(
                    "SELECT DISTINCT day::VARCHAR AS d FROM archive_parts \
                     WHERE table_name = ? AND dataset = 'live' AND NOT cold \
                     AND day < ?::DATE ORDER BY d",
                )?
                .query_map(params![t.name, boundary], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            for day in days {
                let k = (
                    format!("{PACK_KEY}{}", t.name),
                    "live".to_owned(),
                    day.clone(),
                );
                if self.failed_parts.get(&k).is_some_and(|at| now < *at) {
                    continue;
                }
                let warm = warm_parts(&self.conn, t, &day)?;
                return Ok(Some(PackPlan {
                    table: t,
                    day,
                    warm,
                    data_dir: self.data_dir.clone(),
                    corrupt: std::mem::take(&mut self.corrupt_next_pack),
                }));
            }
        }
        Ok(None)
    }

    /// Short, under the lock. Commits the cold file made by
    /// [`prepare_pack`] if the day's warm parts are still exactly the
    /// planned ones (else the file is discarded and the day planned again
    /// later). A failure (of the preparation or of the commit) is logged and
    /// recorded, the day is retried after [`PART_RETRY`]. A preparation
    /// stopped by its `stop` ([`PackStopped`]) is no failure: nothing is
    /// recorded and this returns `false` (stop stepping). Otherwise returns
    /// `true` (work was done: keep stepping) unless the error is the test
    /// hook's.
    pub fn finish_pack(
        &mut self,
        plan: PackPlan,
        packed: Result<PackedFile>,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let k = plan.failure_key();
        if let Err(e) = &packed
            && e.downcast_ref::<PackStopped>().is_some()
        {
            info!(
                table = plan.table.name,
                day = plan.day,
                "packing interrupted by the shutdown; planned again at the next start"
            );
            return Ok(false);
        }
        let res = packed.and_then(|f| {
            if std::mem::take(&mut self.fail_next_pack) {
                // Leaves the renamed file on disk, as a crash would.
                return Err(anyhow::anyhow!("test hook: pack commit refused").context(HookFailure));
            }
            self.commit_pack(&plan, f, now)
        });
        match res {
            Ok(()) => {
                if self.failed_parts.remove(&k).is_some() {
                    info!(
                        table = plan.table.name,
                        day = plan.day,
                        "packing retried successfully"
                    );
                }
            }
            Err(e) if e.downcast_ref::<HookFailure>().is_some() => return Err(e),
            Err(e) => {
                error!(
                    table = plan.table.name,
                    day = plan.day,
                    "packing a day failed: {e:#}; skipped, retried in {} min",
                    PART_RETRY.num_minutes()
                );
                self.failed_parts.insert(k, now + PART_RETRY);
            }
        }
        Ok(true)
    }

    fn commit_pack(&mut self, plan: &PackPlan, f: PackedFile, now: DateTime<Utc>) -> Result<()> {
        let t = plan.table;
        let switched = (|| -> Result<bool> {
            let tx = self.conn.transaction()?;
            if warm_parts(&tx, t, &plan.day)? != plan.warm {
                return Ok(false);
            }
            {
                let mut del = tx.prepare("DELETE FROM archive_parts WHERE file = ?")?;
                for w in &plan.warm {
                    del.execute([w])?;
                }
            }
            tx.execute(
                "INSERT INTO archive_parts (table_name, dataset, day, file, rows, created_at, cold) \
                 VALUES (?, 'live', ?::DATE, ?, ?, ?, true)",
                params![t.name, plan.day, f.rel, f.rows, ts(now)],
            )?;
            refresh_view(&tx, &self.data_dir, t)?;
            tx.commit().context("committing the cold file")?;
            Ok(true)
        })();
        match switched {
            Ok(true) => {
                info!(
                    table = t.name,
                    day = plan.day,
                    parts = plan.warm.len(),
                    rows = f.rows,
                    "day packed into a cold file"
                );
                let at = now + PACK_UNLINK_GRACE;
                self.pending_unlink
                    .extend(plan.warm.iter().map(|w| (w.clone(), Some(at))));
                Ok(())
            }
            Ok(false) | Err(_) => {
                // Not committed: the day is still warm, the cold file must go.
                let _ = fs::remove_file(&f.path);
                prune_dirs(&f.path, &self.data_dir);
                match switched {
                    Err(e) => Err(e),
                    _ => {
                        info!(
                            table = t.name,
                            day = plan.day,
                            "warm parts changed while packing; planned again"
                        );
                        Ok(())
                    }
                }
            }
        }
    }

    /// Test hook: the next [`finish_pack`](Self::finish_pack) stops before
    /// its commit and leaves the prepared cold file on disk (what a crash
    /// after the rename leaves); it returns the error.
    #[doc(hidden)]
    pub fn fail_next_pack(&mut self) {
        self.fail_next_pack = true;
    }

    /// Test hook: the next planned pack's verification finds a mismatch
    /// (as a corrupted cold file would).
    #[doc(hidden)]
    pub fn corrupt_next_pack(&mut self) {
        self.corrupt_next_pack = true;
    }
}

/// Marks the test hook's error (returned, not recorded as a failure).
#[derive(Debug)]
struct HookFailure;

impl std::fmt::Display for HookFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("test hook")
    }
}

/// The warm parts of live (t, day), ordered.
fn warm_parts(conn: &Connection, t: &Table, day: &str) -> Result<Vec<String>> {
    Ok(conn
        .prepare(
            "SELECT file FROM archive_parts WHERE table_name = ? AND dataset = 'live' \
             AND day = ?::DATE AND NOT cold ORDER BY file",
        )?
        .query_map(params![t.name, day], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The verification hash is a sum: identical rows do not cancel out
    /// (`bit_xor` made {1, 2, 2} and {1, 3, 3} look the same).
    #[test]
    fn ledger_tells_duplicate_pairs_apart() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open_in_memory().unwrap();
        let (x, y) = (dir.path().join("x.parquet"), dir.path().join("y.parquet"));
        for (f, rows) in [(&x, "(1), (2), (2)"), (&y, "(1), (3), (3)")] {
            conn.execute_batch(&format!(
                "COPY (SELECT * FROM (VALUES {rows}) t(v)) TO {} (FORMAT parquet)",
                lit(path_str(f).unwrap())
            ))
            .unwrap();
        }
        let (lx, ly) = (
            ledger(&conn, &[x.as_path()]).unwrap(),
            ledger(&conn, &[y.as_path()]).unwrap(),
        );
        assert_eq!(lx.0, 3);
        assert_ne!(lx, ly);
    }

    #[test]
    fn dir_names_are_safe_and_distinct() {
        assert_eq!(dataset_dir_name("live").unwrap(), "live");
        assert_eq!(
            dataset_dir_name("eternalblue.pcap").unwrap(),
            "eternalblue.pcap"
        );
        assert_eq!(dataset_dir_name("../etc").unwrap(), "..%2Fetc");
        assert_eq!(dataset_dir_name("a/b.pcap").unwrap(), "a%2Fb.pcap");
        assert_eq!(dataset_dir_name("a%2Fb.pcap").unwrap(), "a%252Fb.pcap");
        assert_eq!(
            dataset_dir_name("x'; DROP TABLE flows;--.pcap").unwrap(),
            "x%27%3B%20DROP%20TABLE%20flows%3B--.pcap"
        );
        assert_eq!(dataset_dir_name("é").unwrap(), "%C3%A9");
        assert!(dataset_dir_name("").is_err());
        assert_eq!(dataset_dir_name(".").unwrap(), "%2E");
        assert_eq!(dataset_dir_name("..").unwrap(), "%2E%2E");
        assert_eq!(dataset_dir_name("...").unwrap(), "...");
        assert_eq!(dataset_dir_name("%2E").unwrap(), "%252E");
        let long = "日".repeat(200);
        let a = dataset_dir_name(&long).unwrap();
        let b = dataset_dir_name(&format!("{long}x")).unwrap();
        assert!(a.len() <= MAX_DIR_NAME && a != b, "{a}");
        assert!(!a.contains('/'));
    }
}
