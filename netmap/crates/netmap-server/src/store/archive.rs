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
//! mutex). Each (table, dataset, day) part is one transaction; the lock is
//! held for the whole call: roughly the time to COPY one day of every table
//! (≈ 1–2 s per million raw rows on 2 threads), well under a second for a
//! typical day. Retention and `delete_dataset` only touch metadata and
//! delete files (milliseconds). Ingestion stalls for that long; the collector
//! keeps reading into its bounded batch meanwhile.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use duckdb::{Connection, params};

use super::{Store, ts};

/// Live data stays hot until this long after the end of its UTC day.
const GRACE: TimeDelta = TimeDelta::minutes(10);
/// A replay with no new event for this long is sealed to Parquet.
const REPLAY_IDLE: TimeDelta = TimeDelta::minutes(10);
/// `hosts` / `host_names` rows unseen for this many days are dropped.
pub const HOST_RETENTION_DAYS: i64 = 365;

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
/// literal unescaped; the mapping is injective). `""`, `.` and `..` are
/// refused. Encodings longer than 200 bytes are cut and suffixed with
/// `~<fnv64 hex>` (`~` never appears in a plain encoding). The original id is
/// kept in the files, `archive_parts` and `datasets`.
pub fn dataset_dir_name(id: &str) -> Result<String> {
    if id.is_empty() || id == "." || id == ".." {
        bail!("identifiant de jeu de données invalide pour un chemin : {id:?}");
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

/// (Re)creates `v_<table>`: hot table `UNION ALL BY NAME` the listed parts.
fn refresh_view(conn: &Connection, data_dir: &Path, t: &Table) -> Result<()> {
    let mut st =
        conn.prepare("SELECT file FROM archive_parts WHERE table_name = ? ORDER BY file")?;
    let files: Vec<String> = st
        .query_map([t.name], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let sql = if files.is_empty() {
        format!("CREATE OR REPLACE VIEW v_{0} AS SELECT * FROM {0}", t.name)
    } else {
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
        format!(
            "CREATE OR REPLACE VIEW v_{0} AS SELECT * FROM {0} UNION ALL BY NAME \
             SELECT * EXCLUDE ({excl}), {rebuilt} FROM read_parquet([{list}], \
             hive_partitioning = false, union_by_name = true)",
            t.name
        )
    };
    conn.execute_batch(&sql)
        .with_context(|| format!("refreshing view v_{}", t.name))
}

pub(super) fn refresh_all(conn: &Connection, data_dir: &Path) -> Result<()> {
    for t in TABLES {
        refresh_view(conn, data_dir, t)?;
    }
    Ok(())
}

/// At open: deletes unlisted `part-*.parquet` (their rows are still hot) and
/// every `*.tmp`, forgets listed parts whose file has vanished, then refreshes
/// the views.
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
    }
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
    for rel in files {
        let p = data_dir.join(rel);
        if let Err(e) = fs::remove_file(&p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            // Unlisted now: removed by the next open's cleanup.
            tracing::warn!(file = %p.display(), error = %e, "could not remove archive part");
        }
        prune_dirs(&p, data_dir);
    }
}

fn fsync_dir(dir: &Path) {
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
}

fn days_of(
    conn: &Connection,
    table: &str,
    dataset: &str,
    before: Option<NaiveDate>,
) -> Result<Vec<String>> {
    let cutoff = before.map(|d| d.to_string());
    let mut st = conn.prepare(&format!(
        "SELECT DISTINCT day::VARCHAR FROM {table} WHERE dataset = ? \
         AND (?::DATE IS NULL OR day < ?::DATE) ORDER BY 1"
    ))?;
    let days = st
        .query_map(params![dataset, cutoff, cutoff], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(days)
}

impl Store {
    /// Archives every live day older than `today(now - 10 min)`.
    pub fn roll_over(&mut self, now: DateTime<Utc>) -> Result<()> {
        let cutoff = (now - GRACE).date_naive();
        for t in TABLES {
            for day in days_of(&self.conn, t.name, "live", Some(cutoff))? {
                self.archive_part(t, "live", &day)?;
            }
        }
        Ok(())
    }

    /// Archives all hot days of replay datasets idle for more than 10 min
    /// (no batch since `imported_at`, which every batch refreshes) and marks
    /// them sealed. Ids that cannot name a directory (`.`, `..`) stay hot.
    pub fn seal_idle_replays(&mut self, now: DateTime<Utc>) -> Result<()> {
        let ids: Vec<String> = self
            .conn
            .prepare(
                "SELECT id FROM datasets WHERE kind = 'replay' AND imported_at <= ? ORDER BY id",
            )?
            .query_map([ts(now - REPLAY_IDLE)], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for id in ids {
            if let Err(e) = dataset_dir_name(&id) {
                tracing::warn!(dataset = %id, error = %e, "replay kept hot");
                continue;
            }
            for t in TABLES {
                for day in days_of(&self.conn, t.name, &id, None)? {
                    self.archive_part(t, &id, &day)?;
                }
            }
            self.conn.execute(
                "UPDATE datasets SET sealed_at = ? WHERE id = ? AND sealed_at IS NULL",
                params![ts(now), id],
            )?;
        }
        Ok(())
    }

    /// Deletes live days older than each table's window, replays imported
    /// more than `replay_days` ago and hosts/names unseen for 365 days.
    /// Rollups still inside their own window are kept.
    pub fn apply_retention(&mut self, now: DateTime<Utc>, r: &Retention) -> Result<()> {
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
            remove_parts(&self.data_dir, &files);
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
            self.delete_dataset(&id)?;
        }

        let unseen = ts(now - TimeDelta::days(HOST_RETENTION_DAYS));
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM hosts WHERE last_seen < ?", [&unseen])?;
        tx.execute("DELETE FROM host_names WHERE last_seen < ?", [&unseen])?;
        tx.commit().context("committing host retention")?;
        Ok(())
    }

    /// Removes a replay dataset: hot rows, parts, `archive_parts` and its
    /// `datasets` row. Refuses `live`; deleting an unknown id is a no-op.
    pub fn delete_dataset(&mut self, id: &str) -> Result<()> {
        if id == "live" {
            bail!("le jeu de données « live » (Direct) ne peut pas être supprimé");
        }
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
        remove_parts(&self.data_dir, &files);
        Ok(())
    }

    /// (Re)creates every `v_<table>` view from the hot table and the parts
    /// listed in `archive_parts` (never a glob: unlisted files are ignored).
    pub fn refresh_views(&self) -> Result<()> {
        refresh_all(&self.conn, &self.data_dir)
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
            drop(tx);
            let _ = fs::remove_file(&tmp);
            prune_dirs(&tmp, &self.data_dir);
            return Ok(());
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

#[cfg(test)]
mod tests {
    use super::*;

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
        for bad in ["", ".", ".."] {
            assert!(dataset_dir_name(bad).is_err(), "{bad:?}");
        }
        let long = "日".repeat(200);
        let a = dataset_dir_name(&long).unwrap();
        let b = dataset_dir_name(&format!("{long}x")).unwrap();
        assert!(a.len() <= MAX_DIR_NAME && a != b, "{a}");
        assert!(!a.contains('/'));
    }
}
