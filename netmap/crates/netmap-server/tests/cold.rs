//! Cold storage, store side: packing old live days (design
//! `2026-12-16-netmap-cold-storage-design.md`).
//!
//! Clock: `now` = 2026-12-09T12:00Z, so with 7 days the boundary is
//! 2026-12-02: `D9` (2026-11-30) and `D8` (2026-12-01) are packed, `D3`
//! (2026-12-06) stays warm.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use netmap_server::baseline::state::SEED_STATE;
use netmap_server::baseline::store::meta_set;
use netmap_server::eve::*;
use netmap_server::net::{Networks, parse_ip};
use netmap_server::rollup::Aggregator;
use netmap_server::store::{
    Batch, Checkpoint, Retention, Store, StoreConfig, ThawCache, is_cold_day, thaw_rel,
};
use tempfile::TempDir;

const D9: &str = "2026-11-30";
const D8: &str = "2026-12-01";
const D3: &str = "2026-12-06";
const PACKED: &[&str] = &["flows", "dns", "conv_1h", "host_1h"];

fn ip(s: &str) -> u128 {
    parse_ip(s).unwrap()
}

fn t(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().into()
}

fn now() -> DateTime<Utc> {
    t("2026-12-09T12:00:00Z")
}

fn date(d: &str) -> NaiveDate {
    NaiveDate::parse_from_str(d, "%Y-%m-%d").unwrap()
}

fn cfg(dir: &TempDir) -> StoreConfig {
    StoreConfig {
        data_dir: dir.path().to_path_buf(),
        memory_limit: "256MB".into(),
        threads: 1,
    }
}

fn open(dir: &TempDir) -> Store {
    Store::open(&cfg(dir)).unwrap()
}

/// splitmix64: varied but reproducible field values.
fn mix(n: u64) -> u64 {
    let mut z = n.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Flow number `n`: 200 internal sources, 2 000 destinations, a few common
/// services, skewed byte counts.
fn flow_n(end: DateTime<Utc>, n: u64) -> Event {
    let r = mix(n);
    let svc = (r % 6) as usize;
    let dst_port = [443, 443, 445, 53, 80, 8443][svc];
    let app = [
        Some("tls"),
        Some("tls"),
        Some("smb"),
        Some("dns"),
        Some("http"),
        None,
    ][svc];
    let bytes = |shift: u32| 60 + ((r >> shift) & 0xffff) * ((r >> (shift + 16)) & 0x3f);
    Event::Flow(FlowEv {
        dataset: "live".into(),
        ts: end,
        ts_start: end - Duration::milliseconds(((r >> 8) % 120_000) as i64),
        ts_end: end,
        src_ip: ip("10.0.2.0") + u128::from((r >> 20) % 200),
        dst_ip: ip("198.51.100.0") + u128::from((r >> 28) % 2000),
        flow_id: Some(r >> 13),
        src_port: Some(32768 + ((r >> 36) % 28232) as u16),
        dst_port: Some(dst_port),
        proto: if dst_port == 53 { "UDP" } else { "TCP" }.into(),
        app_proto: app.map(Into::into),
        pkts_ts: 1 + (r >> 40) % 300,
        pkts_tc: 1 + (r >> 44) % 400,
        bytes_ts: bytes(0),
        bytes_tc: bytes(22),
        state: Some(if r.is_multiple_of(5) { "new" } else { "closed" }.into()),
        reason: Some(
            if r.is_multiple_of(7) {
                "shutdown"
            } else {
                "timeout"
            }
            .into(),
        ),
        alerted: r.is_multiple_of(97),
        community_id: Some(format!("1:{:016x}{:012x}=", mix(r), r >> 16)),
        src_mac: None,
        dst_mac: None,
    })
}

fn dns(ts: DateTime<Utc>) -> Event {
    Event::Dns(DnsEv {
        dataset: "live".into(),
        ts,
        src_ip: ip("10.0.0.53"),
        dst_ip: ip("10.0.0.1"),
        flow_id: Some(7),
        dns_type: Some("answer".into()),
        rrname: "example.org".into(),
        rrtype: Some("A".into()),
        rcode: Some("NOERROR".into()),
        answers: vec!["192.0.2.1".into(), "192.0.2.2".into()],
    })
}

fn batch(events: Vec<Event>) -> Batch {
    let mut a = Aggregator::new(Arc::new(
        Networks::parse("10.0.0.0/8,192.168.0.0/16", "").unwrap(),
    ));
    for e in &events {
        a.add(e);
    }
    Batch {
        rollups: a.drain(),
        events,
        baseline: Default::default(),
        checkpoint: Checkpoint {
            path: "/eve.json".into(),
            inode: 1,
            offset: 1,
        },
    }
}

/// `n` flows and two DNS events on `day` (from 10:00, one per 3 s).
fn day_events(day: &str, n: u64, first: u64) -> Vec<Event> {
    let start = t(&format!("{day}T10:00:00Z"));
    let mut ev: Vec<Event> = (0..n)
        .map(|k| flow_n(start + Duration::seconds(3 * k as i64), first + k))
        .collect();
    ev.push(dns(start));
    ev.push(dns(start + Duration::minutes(90)));
    ev
}

fn count(s: &Store, sql: &str) -> i64 {
    s.reader()
        .unwrap()
        .query_row(sql, [], |r| r.get::<_, i64>(0))
        .unwrap()
}

fn seed_done(s: &Store) {
    meta_set(&s.reader().unwrap(), SEED_STATE, "done").unwrap();
}

/// Rows of D9, D8 and D3 (archived), plus a hot flow today.
fn store_with_history(dir: &TempDir, flows_per_day: u64) -> Store {
    let mut s = open(dir);
    let mut ev = Vec::new();
    for (i, d) in [D9, D8, D3].iter().enumerate() {
        ev.extend(day_events(d, flows_per_day, i as u64 * 100_000));
    }
    ev.push(flow_n(t("2026-12-09T09:00:00Z"), 7));
    s.write_batch(&batch(ev)).unwrap();
    s.roll_over(now()).unwrap();
    s
}

fn pack_all(s: &mut Store, at: DateTime<Utc>) -> usize {
    let mut steps = 0;
    while s.pack_next(at, 7).unwrap() {
        steps += 1;
        assert!(steps < 100, "pack_next does not converge");
    }
    steps
}

fn parts(s: &Store, table: &str, day: &str, cold: bool) -> Vec<String> {
    let c = s.reader().unwrap();
    let mut st = c
        .prepare(
            "SELECT file FROM archive_parts WHERE table_name = ? AND dataset = 'live' \
             AND day = ?::DATE AND cold = ? ORDER BY file",
        )
        .unwrap();
    st.query_map(duckdb::params![table, day, cold], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn is_cold(s: &Store, table: &str, day: &str) -> bool {
    is_cold_day(&s.reader().unwrap(), table, "live", date(day)).unwrap()
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(files_under(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

fn sql_list(dir: &Path, files: &[String]) -> String {
    files
        .iter()
        .map(|f| format!("'{}'", dir.join(f).display()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `count(*)` and `bit_xor(hash(row))` of the raw Parquet columns.
fn ledger(s: &Store, abs_list: &str) -> (i64, u64) {
    s.reader()
        .unwrap()
        .query_row(
            &format!(
                "SELECT count(*), coalesce(bit_xor(hash(p)), 0) FROM \
                 read_parquet([{abs_list}], hive_partitioning = false) p"
            ),
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

fn bytes(dir: &Path, files: &[String]) -> u64 {
    files
        .iter()
        .map(|f| std::fs::metadata(dir.join(f)).unwrap().len())
        .sum()
}

#[test]
fn packs_days_older_than_the_boundary_only() {
    let dir = TempDir::new().unwrap();
    let mut s = store_with_history(&dir, 20);
    seed_done(&s);
    let warm_d9 = parts(&s, "flows", D9, false);
    assert_eq!(warm_d9.len(), 1);

    // One (table, day) per call.
    assert!(s.pack_next(now(), 7).unwrap());
    let cold_rows = count(&s, "SELECT count(*) FROM archive_parts WHERE cold");
    assert_eq!(cold_rows, 1);
    pack_all(&mut s, now());

    for table in PACKED {
        for day in [D9, D8] {
            assert!(is_cold(&s, table, day), "{table} {day} not cold");
            assert!(parts(&s, table, day, false).is_empty(), "{table} {day}");
            let cold = parts(&s, table, day, true);
            assert_eq!(cold.len(), 1, "{table} {day}");
            let prefix = format!("cold/{table}/dataset=live/day={day}/cold-");
            assert!(
                cold[0].starts_with(&prefix) && cold[0].ends_with(".parquet.zst"),
                "{}",
                cold[0]
            );
            assert!(dir.path().join(&cold[0]).is_file());
        }
        assert!(!is_cold(&s, table, D3), "{table} D3 packed");
        assert_eq!(parts(&s, table, D3, false).len(), 1, "{table} D3");
    }
    for table in ["conv_1m", "host_1m"] {
        assert_eq!(
            count(
                &s,
                &format!(
                    "SELECT count(*) FROM archive_parts WHERE table_name = '{table}' AND cold"
                )
            ),
            0,
            "{table}"
        );
        assert!(!parts(&s, table, D9, false).is_empty(), "{table}");
    }
    // Row counts are kept on the cold rows.
    assert_eq!(
        count(
            &s,
            &format!(
                "SELECT sum(rows)::BIGINT FROM archive_parts WHERE table_name = 'flows' \
                 AND day = DATE '{D9}'"
            )
        ),
        20
    );
    // The warm parts of packed days are gone once the loop ended (the last
    // call flushed the deferred unlinks).
    assert!(!dir.path().join(&warm_d9[0]).exists());
    let left: Vec<_> = files_under(&dir.path().join("flows/dataset=live"))
        .into_iter()
        .filter(|p| !p.to_string_lossy().contains(D3))
        .collect();
    assert!(left.is_empty(), "warm files left: {left:?}");
    assert!(!s.pack_next(now(), 7).unwrap());
    // Reopening keeps the cold files (they are listed).
    drop(s);
    let s = open(&dir);
    assert!(is_cold(&s, "flows", D9));
    assert!(dir.path().join(&parts(&s, "flows", D9, true)[0]).is_file());
}

#[test]
fn cold_files_round_trip_identically() {
    let dir = TempDir::new().unwrap();
    let mut s = store_with_history(&dir, 5_000);
    seed_done(&s);
    let mut before = Vec::new();
    for table in PACKED {
        let warm = parts(&s, table, D9, false);
        before.push((
            table,
            ledger(&s, &sql_list(dir.path(), &warm)),
            bytes(dir.path(), &warm),
        ));
    }
    pack_all(&mut s, now());
    let cache = ThawCache::for_dir(dir.path());
    for (table, want, warm_bytes) in before {
        let cold = parts(&s, table, D9, true);
        assert_eq!(cold.len(), 1);
        let _guard = cache.pin(&cold).unwrap();
        let thawed = vec![thaw_rel(&cold[0]).unwrap()];
        let got = ledger(&s, &sql_list(dir.path(), &thawed));
        assert_eq!(got, want, "{table}");
        assert!(want.0 > 0);
        let cold_bytes = bytes(dir.path(), &cold);
        eprintln!(
            "{table} {D9}: {} rows, warm {warm_bytes} B, cold {cold_bytes} B, \
             ratio warm/cold {:.2}",
            want.0,
            warm_bytes as f64 / cold_bytes as f64
        );
    }
}

#[test]
fn nothing_packed_while_seeding() {
    let dir = TempDir::new().unwrap();
    let mut s = store_with_history(&dir, 5);
    assert!(!s.pack_next(now(), 7).unwrap());
    meta_set(&s.reader().unwrap(), SEED_STATE, "running").unwrap();
    assert!(!s.pack_next(now(), 7).unwrap());
    assert_eq!(
        count(&s, "SELECT count(*) FROM archive_parts WHERE cold"),
        0
    );
    assert!(!dir.path().join("cold").exists());
}

#[test]
fn zero_disables_packing() {
    let dir = TempDir::new().unwrap();
    let mut s = store_with_history(&dir, 5);
    seed_done(&s);
    assert!(!s.pack_next(now(), 0).unwrap());
    assert_eq!(
        count(&s, "SELECT count(*) FROM archive_parts WHERE cold"),
        0
    );
}

#[test]
fn late_rows_become_a_second_cold_file() {
    let dir = TempDir::new().unwrap();
    let mut s = store_with_history(&dir, 5);
    seed_done(&s);
    pack_all(&mut s, now());
    let flows_d9 = |s: &Store| {
        count(
            s,
            &format!(
                "SELECT sum(rows)::BIGINT FROM archive_parts WHERE table_name = 'flows' \
                 AND day = DATE '{D9}'"
            ),
        )
    };
    assert_eq!(flows_d9(&s), 5);
    s.write_batch(&batch(vec![
        flow_n(t(&format!("{D9}T22:00:00Z")), 900_001),
        flow_n(t(&format!("{D9}T22:01:00Z")), 900_002),
    ]))
    .unwrap();
    s.roll_over(now()).unwrap();
    // A warm part next to the cold file: both listed, no double counting.
    assert_eq!(parts(&s, "flows", D9, false).len(), 1);
    assert_eq!(parts(&s, "flows", D9, true).len(), 1);
    assert_eq!(flows_d9(&s), 7);
    assert!(is_cold(&s, "flows", D9));
    pack_all(&mut s, now());
    let cold = parts(&s, "flows", D9, true);
    assert_eq!(cold.len(), 2);
    assert!(parts(&s, "flows", D9, false).is_empty());
    assert_eq!(flows_d9(&s), 7);
    let cache = ThawCache::for_dir(dir.path());
    let _g = cache.pin(&cold).unwrap();
    let thawed: Vec<String> = cold.iter().map(|c| thaw_rel(c).unwrap()).collect();
    assert_eq!(ledger(&s, &sql_list(dir.path(), &thawed)).0, 7);
}

#[test]
fn crash_before_commit_leaves_day_warm() {
    let dir = TempDir::new().unwrap();
    let (warm, rows) = {
        let mut s = store_with_history(&dir, 5);
        seed_done(&s);
        let warm = parts(&s, "flows", D9, false);
        let rows = ledger(&s, &sql_list(dir.path(), &warm));
        s.fail_next_pack();
        assert!(s.pack_next(now(), 7).is_err());
        // What a crash right after the rename leaves: a complete cold file
        // that archive_parts does not list.
        let zst: Vec<_> = files_under(&dir.path().join("cold"))
            .into_iter()
            .filter(|p| p.to_string_lossy().ends_with(".parquet.zst"))
            .collect();
        assert_eq!(zst.len(), 1, "{zst:?}");
        assert!(!is_cold(&s, "flows", D9));
        // Stray temporaries are cleaned at open too.
        std::fs::write(zst[0].with_extension("zst.tmp"), b"half").unwrap();
        (warm, rows)
    };
    let s = open(&dir);
    assert!(!is_cold(&s, "flows", D9));
    assert_eq!(parts(&s, "flows", D9, false), warm);
    assert_eq!(ledger(&s, &sql_list(dir.path(), &warm)), rows);
    let left = files_under(&dir.path().join("cold"));
    assert!(left.is_empty(), "orphans left: {left:?}");
}

#[test]
fn retention_removes_cold_files() {
    let dir = TempDir::new().unwrap();
    let mut s = store_with_history(&dir, 5);
    seed_done(&s);
    pack_all(&mut s, now());
    let flows_cold = parts(&s, "flows", D9, true);
    let dns_cold = parts(&s, "dns", D9, true);
    let conv_cold = parts(&s, "conv_1h", D9, true);
    // A copy unpacked by a query, not pinned any more.
    let cache = ThawCache::for_dir(dir.path());
    drop(cache.pin(&flows_cold).unwrap());
    let thawed = dir.path().join(thaw_rel(&flows_cold[0]).unwrap());
    assert!(thawed.is_file());
    // A copy still pinned by a running query.
    let pinned = cache.pin(&dns_cold).unwrap();
    let dns_thawed = dir.path().join(thaw_rel(&dns_cold[0]).unwrap());

    let r = Retention {
        raw_days: 8,
        minute_days: 7,
        hour_days: 365,
        replay_days: 30,
    };
    s.apply_retention(now(), &r).unwrap();
    for table in ["flows", "dns"] {
        assert!(!is_cold(&s, table, D9), "{table}");
        assert!(parts(&s, table, D9, true).is_empty(), "{table}");
        assert!(is_cold(&s, table, D8), "{table} D8 kept");
    }
    assert_eq!(parts(&s, "conv_1h", D9, true), conv_cold);
    assert!(!thawed.exists(), "unpinned copy removed");
    assert!(dns_thawed.is_file(), "pinned copy kept");
    // Unlinks are deferred to the next maintenance call.
    assert!(dir.path().join(&flows_cold[0]).is_file());
    assert!(!s.pack_next(now(), 7).unwrap());
    assert!(!dir.path().join(&flows_cold[0]).exists());
    assert!(!dir.path().join(&dns_cold[0]).exists());
    assert!(dir.path().join(&conv_cold[0]).is_file());
    assert!(dns_thawed.is_file(), "still pinned");
    drop(pinned);
    assert!(!dns_thawed.exists(), "removed at the last unpin");
}

#[test]
fn views_ignore_cold_rows() {
    let dir = TempDir::new().unwrap();
    let mut s = store_with_history(&dir, 5);
    seed_done(&s);
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 3 * 5 + 1);
    pack_all(&mut s, now());
    // D3 (warm) + today (hot).
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 5 + 1);
    assert_eq!(count(&s, "SELECT count(*) FROM v_dns"), 2);
    drop(s);
    let s = open(&dir);
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 5 + 1);
}
