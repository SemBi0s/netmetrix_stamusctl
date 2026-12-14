//! Hot/cold archive, replay datasets and retention (spec §5.2, §5.3).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use netmap_server::eve::*;
use netmap_server::net::{Networks, parse_ip};
use netmap_server::rollup::Aggregator;
use netmap_server::store::{Batch, Checkpoint, Retention, Store, StoreConfig};
use tempfile::TempDir;

fn ip(s: &str) -> u128 {
    parse_ip(s).unwrap()
}

fn t(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().into()
}

/// Fixed "now" for the live tests, so they never depend on the wall clock.
fn now() -> DateTime<Utc> {
    t("2026-12-09T12:00:00Z")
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

fn flow_in(ds: &str, src: &str, dst: &str, end: DateTime<Utc>, b: u64) -> Event {
    Event::Flow(FlowEv {
        dataset: ds.into(),
        ts: end,
        ts_start: end - Duration::seconds(5),
        ts_end: end,
        src_ip: ip(src),
        dst_ip: ip(dst),
        flow_id: Some(1),
        src_port: Some(50000),
        dst_port: Some(445),
        proto: "TCP".into(),
        app_proto: Some("smb".into()),
        pkts_ts: 3,
        pkts_tc: 2,
        bytes_ts: b,
        bytes_tc: 100,
        state: Some("closed".into()),
        reason: Some("timeout".into()),
        alerted: false,
        community_id: None,
        src_mac: None,
        dst_mac: None,
    })
}

fn flow(end: DateTime<Utc>, b: u64) -> Event {
    flow_in("live", "10.0.0.1", "10.0.0.2", end, b)
}

fn dns(ds: &str, ts: DateTime<Utc>) -> Event {
    Event::Dns(DnsEv {
        dataset: ds.into(),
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

fn count(s: &Store, sql: &str) -> i64 {
    s.reader()
        .unwrap()
        .query_row(sql, [], |r| r.get::<_, i64>(0))
        .unwrap()
}

fn count_p(s: &Store, sql: &str, p: &str) -> i64 {
    s.reader()
        .unwrap()
        .query_row(sql, [p], |r| r.get::<_, i64>(0))
        .unwrap()
}

fn exec(s: &Store, sql: &str) {
    s.reader().unwrap().execute_batch(sql).unwrap();
}

/// Every file under `dir`, recursively.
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

fn parquets(dir: &Path) -> Vec<PathBuf> {
    files_under(dir)
        .into_iter()
        .filter(|p| p.extension().is_some_and(|x| x == "parquet"))
        .collect()
}

fn retention() -> Retention {
    Retention {
        raw_days: 30,
        minute_days: 7,
        hour_days: 365,
        replay_days: 30,
    }
}

#[test]
fn views_exist_on_a_fresh_store() {
    let dir = TempDir::new().unwrap();
    let s = open(&dir);
    for v in [
        "v_flows",
        "v_dns",
        "v_tls",
        "v_http",
        "v_files",
        "v_alerts",
        "v_conv_1m",
        "v_conv_1h",
        "v_host_1m",
        "v_host_1h",
    ] {
        assert_eq!(count(&s, &format!("SELECT count(*) FROM {v}")), 0, "{v}");
    }
}

#[test]
fn rollover_moves_yesterday_to_parquet() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    let y = t("2026-12-08T10:00:00Z");
    let today = t("2026-12-09T09:00:00Z");
    s.write_batch(&batch(vec![
        flow(y, 10),
        flow(y + Duration::minutes(1), 20),
        dns("live", y),
        flow(today, 30),
    ]))
    .unwrap();
    s.roll_over(now()).unwrap();

    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 1);
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM flows WHERE day = DATE '2026-12-09'"
        ),
        1
    );
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 3);
    assert_eq!(count(&s, "SELECT count(*) FROM dns"), 0);
    assert_eq!(count(&s, "SELECT count(*) FROM v_dns"), 1);
    assert_eq!(
        count(
            &s,
            "SELECT len(answers) FROM v_dns WHERE rrname = 'example.org'"
        ),
        2
    );
    let ydir = dir.path().join("flows/dataset=live/day=2026-12-08");
    let files = parquets(&ydir);
    assert_eq!(files.len(), 1, "{files:?}");
    let name = files[0].file_name().unwrap().to_str().unwrap();
    assert!(
        name.starts_with("part-") && name.ends_with(".parquet"),
        "{name}"
    );
    // Rollups are archived too, and today's hot buckets stay.
    assert!(!parquets(&dir.path().join("conv_1m/dataset=live/day=2026-12-08")).is_empty());
    assert!(!parquets(&dir.path().join("host_1h/dataset=live/day=2026-12-08")).is_empty());
    assert_eq!(
        count(
            &s,
            "SELECT sum(bytes_ts)::BIGINT FROM v_conv_1h WHERE dataset = 'live'"
        ),
        60
    );
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM conv_1h WHERE day = DATE '2026-12-08'"
        ),
        0
    );
    // No temporary file is left behind.
    assert!(
        files_under(dir.path())
            .iter()
            .all(|p| p.extension().is_none_or(|x| x != "tmp"))
    );

    // Idempotent: nothing more to move.
    s.roll_over(now()).unwrap();
    assert_eq!(parquets(&ydir).len(), 1);
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 3);
}

#[test]
fn rollover_keeps_yesterday_during_grace() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    s.write_batch(&batch(vec![flow(t("2026-12-08T23:59:00Z"), 10)]))
        .unwrap();
    // 5 minutes after midnight: still in the 10-minute grace.
    s.roll_over(t("2026-12-09T00:05:00Z")).unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 1);
    s.roll_over(t("2026-12-09T00:11:00Z")).unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 0);
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 1);
}

#[test]
fn late_live_rows_are_archived_as_an_extra_part() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    let y = t("2026-12-08T10:00:00Z");
    s.write_batch(&batch(vec![flow(y, 10)])).unwrap();
    s.roll_over(now()).unwrap();
    // A late event for yesterday arrives after the rollover.
    s.write_batch(&batch(vec![flow(y + Duration::hours(1), 20)]))
        .unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 2);
    s.roll_over(now()).unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 0);
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 2);
    assert_eq!(
        parquets(&dir.path().join("flows/dataset=live/day=2026-12-08")).len(),
        2
    );
    assert_eq!(count(&s, "SELECT sum(bytes_ts)::BIGINT FROM v_conv_1m"), 30);
}

#[test]
fn rollup_compaction_preserves_sums() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    let m = t("2026-12-08T10:00:00Z");
    // 100 batches → 100 delta rows for the same minute bucket.
    for i in 0..100u64 {
        s.write_batch(&batch(vec![flow(
            m + Duration::seconds((i % 50) as i64),
            i + 1,
        )]))
        .unwrap();
    }
    assert_eq!(count(&s, "SELECT count(*) FROM conv_1m"), 100);
    s.roll_over(now()).unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM conv_1m"), 0);
    assert_eq!(count(&s, "SELECT count(*) FROM v_conv_1m"), 1);
    assert_eq!(count(&s, "SELECT count(*) FROM v_conv_1h"), 1);
    assert_eq!(count(&s, "SELECT count(*) FROM v_host_1m"), 2);
    let c = s.reader().unwrap();
    let (bts, btc, pk, fl): (i64, i64, i64, i64) = c
        .query_row(
            "SELECT bytes_ts::BIGINT, bytes_tc::BIGINT, pkts::BIGINT, flows::BIGINT FROM v_conv_1m",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!((bts, btc, pk, fl), (5050, 100 * 100, 100 * 5, 100));
    let (out, fout): (i64, i64) = c
        .query_row(
            "SELECT bytes_out::BIGINT, flows_out::BIGINT FROM v_host_1m WHERE ip = ?",
            [duckdb::types::Value::UHugeInt(ip("10.0.0.1"))],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((out, fout), (5050, 100));
}

#[test]
fn ips_and_timestamps_round_trip_through_parquet() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    let end = t("2026-12-08T10:00:00.123456Z");
    let pairs = [
        ("10.1.2.3", "255.255.255.255"),
        ("fe80::1", "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
        ("::", "2001:db8::1"),
    ];
    let evs = pairs
        .iter()
        .map(|(a, b)| flow_in("live", a, b, end, 1))
        .collect();
    s.write_batch(&batch(evs)).unwrap();
    s.roll_over(now()).unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 0);
    let c = s.reader().unwrap();
    let kinds: Vec<String> = c
        .prepare("SELECT data_type FROM duckdb_columns() WHERE table_name = 'v_flows' AND column_name IN ('src_ip', 'dst_ip', 'ts_end')")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(kinds.len(), 3);
    assert!(
        kinds
            .iter()
            .all(|k| k == "UHUGEINT" || k == "TIMESTAMP WITH TIME ZONE"),
        "{kinds:?}"
    );
    for (a, b) in pairs {
        let (src, dst, us): (u128, u128, i64) = c
            .query_row(
                "SELECT src_ip, dst_ip, epoch_us(ts_end) FROM v_flows WHERE src_ip = ?",
                [duckdb::types::Value::UHugeInt(ip(a))],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((src, dst), (ip(a), ip(b)), "{a} {b}");
        assert_eq!(us, end.timestamp_micros());
    }
    // IPv4-mapped and high-bit IPv6 survive in rollups too.
    for (a, b) in pairs {
        let n: i64 = c
            .query_row(
                "SELECT count(*) FROM v_conv_1h WHERE src_ip = ? AND dst_ip = ?",
                [
                    duckdb::types::Value::UHugeInt(ip(a)),
                    duckdb::types::Value::UHugeInt(ip(b)),
                ],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "{a} {b}");
    }
    assert!(ip("fe80::1") > 1u128 << 127);
    assert_eq!(ip("10.1.2.3") >> 32, 0xffff);
}

#[test]
fn old_replay_lands_in_its_day() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    let ds = "eternalblue.pcap";
    let ev = t("2025-03-01T14:00:00Z");
    s.write_batch(&batch(vec![
        flow_in(ds, "10.0.0.5", "10.0.0.6", ev, 7),
        dns(ds, ev),
    ]))
    .unwrap();
    // The replay's old day is never touched by the live rollover.
    s.roll_over(Utc::now()).unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 1);
    // Not idle yet.
    s.seal_idle_replays(Utc::now()).unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 1);

    s.seal_idle_replays(Utc::now() + Duration::minutes(11))
        .unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 0);
    assert_eq!(count(&s, "SELECT count(*) FROM conv_1m"), 0);
    let d = dir
        .path()
        .join("flows/dataset=eternalblue.pcap/day=2025-03-01");
    assert_eq!(parquets(&d).len(), 1);
    assert_eq!(
        count_p(
            &s,
            "SELECT count(*) FROM v_flows WHERE dataset = ? AND day = DATE '2025-03-01'",
            ds
        ),
        1
    );
    assert_eq!(
        count_p(
            &s,
            "SELECT count(*) FROM datasets WHERE id = ? AND sealed_at IS NOT NULL",
            ds
        ),
        1
    );
}

#[test]
fn reimport_of_a_sealed_replay_adds_a_part_and_refreshes_import_time() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    let ds = "capture.pcap";
    let ev = t("2025-03-01T14:00:00Z");
    s.write_batch(&batch(vec![flow_in(ds, "10.0.0.5", "10.0.0.6", ev, 7)]))
        .unwrap();
    s.seal_idle_replays(Utc::now() + Duration::minutes(11))
        .unwrap();
    // Pretend the first import was 20 days ago.
    exec(
        &s,
        "UPDATE datasets SET imported_at = now() - INTERVAL 20 DAY WHERE id = 'capture.pcap'",
    );
    // Same file replayed again.
    s.write_batch(&batch(vec![flow_in(ds, "10.0.0.5", "10.0.0.6", ev, 7)]))
        .unwrap();
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM datasets WHERE id = 'capture.pcap'
             AND imported_at > now() - INTERVAL 1 MINUTE AND sealed_at IS NULL"
        ),
        1
    );
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 1);
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 2);
    s.seal_idle_replays(Utc::now() + Duration::minutes(11))
        .unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 0);
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 2);
    assert_eq!(
        parquets(&dir.path().join("flows/dataset=capture.pcap/day=2025-03-01")).len(),
        2
    );
    // Retention counts from the last import: still kept.
    s.apply_retention(Utc::now(), &retention()).unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 2);
}

#[test]
fn live_last_event_is_clamped_to_now_plus_5_min() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    let far = Utc::now() + Duration::days(3);
    s.write_batch(&batch(vec![
        flow(far, 1),
        flow_in("r.pcap", "10.0.0.1", "10.0.0.2", far, 1),
    ]))
    .unwrap();
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM datasets WHERE id = 'live' AND last_event <= now() + INTERVAL 5 MINUTE"
        ),
        1
    );
    // Replays keep their own timestamps.
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM datasets WHERE id = 'r.pcap' AND last_event > now() + INTERVAL 1 DAY"
        ),
        1
    );
    // The event itself is stored at its timestamp.
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM flows WHERE dataset = 'live' AND ts_end > now() + INTERVAL 1 DAY"
        ),
        1
    );
}

#[test]
fn retention_respects_windows() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    let n = now();
    let old = n - Duration::days(31);
    let week = n - Duration::days(8);
    let recent = n - Duration::days(6);
    s.write_batch(&batch(vec![flow(old, 1), flow(week, 2), flow(recent, 4)]))
        .unwrap();
    s.roll_over(n).unwrap();
    // Replays: one imported 31 days ago, one yesterday with traffic from 2025.
    let traffic = t("2025-01-15T08:00:00Z");
    s.write_batch(&batch(vec![
        flow_in("old.pcap", "10.0.0.7", "10.0.0.8", traffic, 1),
        flow_in("new.pcap", "10.0.0.7", "10.0.0.8", traffic, 1),
        dns("new.pcap", traffic),
    ]))
    .unwrap();
    s.seal_idle_replays(Utc::now() + Duration::minutes(11))
        .unwrap();
    exec(
        &s,
        &format!(
            "UPDATE datasets SET imported_at = TIMESTAMPTZ '{}' WHERE id = 'old.pcap';
             UPDATE datasets SET imported_at = TIMESTAMPTZ '{}' WHERE id = 'new.pcap';",
            (n - Duration::days(31)).to_rfc3339(),
            (n - Duration::days(1)).to_rfc3339()
        ),
    );
    let old_dir = dir
        .path()
        .join(format!("flows/dataset=live/day={}", old.date_naive()));
    assert!(!parquets(&old_dir).is_empty());
    s.apply_retention(n, &retention()).unwrap();
    // Unlinks are deferred: the files stay (unlisted, not counted) until the
    // next maintenance call.
    assert!(!parquets(&old_dir).is_empty());
    assert!(!parquets(&dir.path().join("flows/dataset=old.pcap")).is_empty());
    assert!(!s.archive_next(n).unwrap());

    let live = |sql: &str| count(&s, &format!("{sql} AND dataset = 'live'"));
    // Raw: 31-day-old day deleted, 8- and 6-day-old kept.
    assert_eq!(live("SELECT count(*) FROM v_flows WHERE true"), 2);
    assert_eq!(
        live(&format!(
            "SELECT count(*) FROM v_flows WHERE day = DATE '{}'",
            old.date_naive()
        )),
        0
    );
    assert!(
        !dir.path()
            .join(format!("flows/dataset=live/day={}", old.date_naive()))
            .exists()
    );
    // Hourly rollup of the 31-day-old day kept.
    assert_eq!(
        live(&format!(
            "SELECT count(*) FROM v_conv_1h WHERE day = DATE '{}'",
            old.date_naive()
        )),
        1
    );
    assert_eq!(live("SELECT count(*) FROM v_host_1h WHERE true"), 6);
    // Minute rollups: only the 6-day-old one is left.
    assert_eq!(
        live("SELECT sum(bytes_ts)::BIGINT FROM v_conv_1m WHERE true"),
        4
    );
    assert_eq!(live("SELECT count(*) FROM v_host_1m WHERE true"), 2);

    // Replays.
    assert_eq!(
        count(&s, "SELECT count(*) FROM datasets WHERE id = 'old.pcap'"),
        0
    );
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM v_flows WHERE dataset = 'old.pcap'"
        ),
        0
    );
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM v_conv_1h WHERE dataset = 'old.pcap'"
        ),
        0
    );
    assert!(parquets(&dir.path().join("flows/dataset=old.pcap")).is_empty());
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM v_flows WHERE dataset = 'new.pcap'"
        ),
        1
    );
    assert_eq!(
        count(&s, "SELECT count(*) FROM datasets WHERE id = 'new.pcap'"),
        1
    );
    // Replay hosts and names are kept although their traffic is > 365 days
    // old: they go with their dataset, not with host retention.
    assert_eq!(
        count(&s, "SELECT count(*) FROM hosts WHERE dataset = 'new.pcap'"),
        4
    );
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM host_names WHERE dataset = 'new.pcap'"
        ),
        2
    );
    assert_eq!(
        count(&s, "SELECT count(*) FROM hosts WHERE dataset = 'old.pcap'"),
        0
    );
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM archive_parts WHERE dataset = 'old.pcap'"
        ),
        0
    );
}

#[test]
fn hosts_unseen_for_365_days_are_dropped() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    s.write_batch(&batch(vec![dns("live", now() - Duration::days(1))]))
        .unwrap();
    let hosts = count(&s, "SELECT count(*) FROM hosts");
    assert!(hosts >= 2, "{hosts}");
    exec(
        &s,
        "UPDATE hosts SET first_seen = TIMESTAMPTZ '2025-01-01 00:00:00+00', last_seen = TIMESTAMPTZ '2025-12-08 00:00:00+00' WHERE ip = 340282366920938463463374607431768211455::UHUGEINT OR ip = (281470681743360 + 167772213)::UHUGEINT;
         INSERT INTO host_names VALUES ('live', 1::UHUGEINT, 'old.example', 'dns', TIMESTAMPTZ '2025-01-01 00:00:00+00', TIMESTAMPTZ '2025-12-08 00:00:00+00', 1);",
    );
    let names = count(&s, "SELECT count(*) FROM host_names");
    s.apply_retention(now(), &retention()).unwrap();
    // 10.0.0.53 (281470681743360 + 167772213) was last seen 366 days ago.
    assert_eq!(count(&s, "SELECT count(*) FROM hosts"), hosts - 1);
    assert_eq!(count(&s, "SELECT count(*) FROM host_names"), names - 1);
}

#[test]
fn delete_dataset_refuses_live() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    s.write_batch(&batch(vec![flow(t("2026-12-08T10:00:00Z"), 1)]))
        .unwrap();
    assert!(s.delete_dataset("live").is_err());
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 1);
    assert_eq!(
        count(&s, "SELECT count(*) FROM datasets WHERE id = 'live'"),
        1
    );
}

#[test]
fn delete_dataset_removes_replay() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    let ds = "eternalblue.pcap";
    let d1 = t("2025-03-01T14:00:00Z");
    s.write_batch(&batch(vec![
        flow_in(ds, "10.0.0.5", "10.0.0.6", d1, 7),
        flow(t("2026-12-09T10:00:00Z"), 1),
    ]))
    .unwrap();
    s.seal_idle_replays(Utc::now() + Duration::minutes(11))
        .unwrap();
    // A second, unsealed part: hot rows for the same replay.
    s.write_batch(&batch(vec![flow_in(
        ds,
        "10.0.0.5",
        "10.0.0.6",
        d1 + Duration::days(1),
        7,
    )]))
    .unwrap();
    assert!(!parquets(&dir.path().join("flows/dataset=eternalblue.pcap")).is_empty());

    s.delete_dataset(ds).unwrap();
    for tbl in [
        "flows",
        "dns",
        "conv_1m",
        "conv_1h",
        "host_1m",
        "host_1h",
        "hosts",
        "host_names",
    ] {
        assert_eq!(
            count_p(
                &s,
                &format!("SELECT count(*) FROM {tbl} WHERE dataset = ?"),
                ds
            ),
            0,
            "{tbl}"
        );
    }
    for v in [
        "v_flows",
        "v_conv_1m",
        "v_conv_1h",
        "v_host_1m",
        "v_host_1h",
    ] {
        assert_eq!(
            count_p(
                &s,
                &format!("SELECT count(*) FROM {v} WHERE dataset = ?"),
                ds
            ),
            0,
            "{v}"
        );
    }
    assert_eq!(
        count_p(&s, "SELECT count(*) FROM datasets WHERE id = ?", ds),
        0
    );
    assert_eq!(
        count_p(
            &s,
            "SELECT count(*) FROM archive_parts WHERE dataset = ?",
            ds
        ),
        0
    );
    let left = || -> Vec<_> {
        files_under(dir.path())
            .into_iter()
            .filter(|p| p.to_string_lossy().contains("eternalblue"))
            .collect()
    };
    // Files are unlinked at the next maintenance call, not under readers.
    assert!(!left().is_empty());
    assert!(!s.archive_next(now()).unwrap());
    assert!(left().is_empty(), "{:?}", left());
    // Live untouched.
    assert_eq!(
        count(&s, "SELECT count(*) FROM v_flows WHERE dataset = 'live'"),
        1
    );
    // Idempotent.
    s.delete_dataset(ds).unwrap();
    s.delete_dataset("never-existed.pcap").unwrap();
}

#[test]
fn crash_between_rename_and_delete_does_not_duplicate() {
    let dir = TempDir::new().unwrap();
    let y = t("2026-12-08T10:00:00Z");
    {
        let mut s = open(&dir);
        s.write_batch(&batch(vec![flow(y, 10), flow(y, 20)]))
            .unwrap();
        // What a crash right after the rename leaves on disk: a complete part
        // whose rows are still hot and which archive_parts does not list.
        let d = dir.path().join("flows/dataset=live/day=2026-12-08");
        std::fs::create_dir_all(&d).unwrap();
        let part = d.join("part-1.parquet");
        exec(
            &s,
            &format!(
                "COPY (SELECT * EXCLUDE (src_ip, dst_ip), (src_ip >> 64)::UBIGINT AS src_ip_hi,
                   (src_ip & 18446744073709551615::UHUGEINT)::UBIGINT AS src_ip_lo,
                   (dst_ip >> 64)::UBIGINT AS dst_ip_hi,
                   (dst_ip & 18446744073709551615::UHUGEINT)::UBIGINT AS dst_ip_lo FROM flows)
                 TO '{}' (FORMAT parquet)",
                part.display()
            ),
        );
        assert!(part.is_file(), "simulated part not written");
        std::fs::write(d.join("part-2.parquet.tmp"), b"half a file").unwrap();
        // An unlisted orphan is never counted, even before cleanup.
        s.refresh_views().unwrap();
        assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 2);
    }
    let mut s = open(&dir);
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 2);
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 2);
    let left = files_under(&dir.path().join("flows"));
    assert!(left.is_empty(), "orphans not cleaned: {left:?}");
    // The next rollover archives them exactly once.
    s.roll_over(now()).unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 0);
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 2);
    drop(s);
    let s = open(&dir);
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 2);
}

#[test]
fn dataset_ids_are_path_and_sql_safe() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    let ids = [
        "../etc",
        "a/b.pcap",
        "x'; DROP TABLE flows;--.pcap",
        "capture été 日本.pcap",
        "a%2Fb.pcap",
        "..",
        ".",
    ];
    let ev = t("2025-03-01T14:00:00Z");
    let evs = ids
        .iter()
        .map(|id| flow_in(id, "10.0.0.5", "10.0.0.6", ev, 1))
        .collect();
    s.write_batch(&batch(evs)).unwrap();
    s.seal_idle_replays(Utc::now() + Duration::minutes(11))
        .unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), ids.len() as i64);
    // Every file stays under data_dir/<table>/dataset=…/day=…/.
    let root = dir.path().canonicalize().unwrap();
    for f in files_under(&root) {
        let rel = f.strip_prefix(&root).unwrap();
        if rel == Path::new("netmap.duckdb") || rel == Path::new("netmap.duckdb.wal") {
            continue;
        }
        let parts: Vec<_> = rel.components().collect();
        assert_eq!(parts.len(), 4, "{rel:?}");
        let ds = parts[1].as_os_str().to_str().unwrap();
        assert!(ds.starts_with("dataset="), "{rel:?}");
        let enc = &ds["dataset=".len()..];
        assert!(
            enc.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-%".contains(&b)),
            "{rel:?}"
        );
        assert!(enc != "." && enc != ".." && !enc.is_empty(), "{rel:?}");
    }
    assert!(!dir.path().join("etc").exists());
    // "a/b.pcap" and "a%2Fb.pcap" do not share a directory.
    assert!(dir.path().join("flows/dataset=a%2Fb.pcap").is_dir());
    assert!(dir.path().join("flows/dataset=a%252Fb.pcap").is_dir());
    // The original id is kept.
    for id in ids {
        assert_eq!(
            count_p(&s, "SELECT count(*) FROM datasets WHERE id = ?", id),
            1,
            "{id}"
        );
        assert_eq!(
            count_p(&s, "SELECT count(*) FROM v_flows WHERE dataset = ?", id),
            1,
            "{id}"
        );
    }
    // "." and ".." are archived under %2E and %2E%2E.
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 0);
    assert!(dir.path().join("flows/dataset=%2E/day=2025-03-01").is_dir());
    assert!(
        dir.path()
            .join("flows/dataset=%2E%2E/day=2025-03-01")
            .is_dir()
    );
    for id in ids {
        s.delete_dataset(id).unwrap();
    }
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 0);
    s.roll_over(now()).unwrap();
    assert!(parquets(dir.path()).is_empty());
    // The injection attempt did not drop anything.
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 0);
}

#[test]
fn archive_next_converges_one_part_per_call() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    let y = t("2026-12-08T10:00:00Z");
    // One clock for the whole test. Replays go idle relative to the wall
    // clock (`imported_at` is the batch time), hence `Utc::now()`.
    let later = Utc::now().max(now()) + Duration::minutes(11);
    s.write_batch(&batch(vec![
        flow(y, 1),
        flow(y - Duration::days(1), 2),
        dns("live", y),
        // Stays hot at any time of day: archiving at `later` only takes
        // days before `(later - 10 min).date()`, never `later`'s own day.
        flow(later, 3),
        flow_in(
            "r.pcap",
            "10.0.0.5",
            "10.0.0.6",
            t("2025-03-01T14:00:00Z"),
            4,
        ),
    ]))
    .unwrap();
    let parts = |s: &Store| count(s, "SELECT count(*) FROM archive_parts");
    let mut steps = 0;
    loop {
        let before = parts(&s);
        let more = s.archive_next(later).unwrap();
        let after = parts(&s);
        assert!(after - before <= 1, "one part per call at most");
        if !more {
            break;
        }
        steps += 1;
        assert!(steps < 100, "archive_next does not converge");
    }
    // Live: 2 days × (flows + 4 rollups) + dns; replay: flows + 4 rollups,
    // plus one step marking it sealed.
    assert_eq!(parts(&s), 2 * 5 + 1 + 5);
    assert_eq!(steps, 2 * 5 + 1 + 5 + 1);
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 1);
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 4);
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM datasets WHERE id = 'r.pcap' AND sealed_at IS NOT NULL"
        ),
        1
    );
    assert!(!s.archive_next(later).unwrap());
}

/// Sorted (ts_end µs, src_ip, dst_ip, bytes_ts) rows of a query.
fn flow_rows(
    c: &duckdb::Connection,
    sql: &str,
    p: &[duckdb::types::Value],
) -> Vec<(i64, u128, u128, i64)> {
    let mut st = c.prepare(sql).unwrap();
    let mut v: Vec<(i64, u128, u128, i64)> = st
        .query_map(duckdb::params_from_iter(p.iter()), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    v.sort();
    v
}

#[test]
fn scan_sql_matches_views_and_reads_only_matching_parts() {
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    let day = |d: &str| t(&format!("{d}T10:00:00Z"));
    s.write_batch(&batch(vec![
        flow(day("2026-12-01"), 1), // outside the range
        flow(day("2026-12-06"), 2),
        flow_in("live", "fe80::1", "10.0.0.9", day("2026-12-07"), 3),
        flow(day("2026-12-08"), 4),
        flow_in("r.pcap", "10.0.0.5", "10.0.0.6", day("2026-12-07"), 5),
    ]))
    .unwrap();
    s.roll_over(now()).unwrap();
    s.seal_idle_replays(Utc::now() + Duration::minutes(11))
        .unwrap();
    // Today stays hot; a late event for an archived day is hot too.
    s.write_batch(&batch(vec![
        flow(day("2026-12-09"), 6),
        flow(day("2026-12-07"), 7),
    ]))
    .unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 2);

    let from = chrono::NaiveDate::from_ymd_opt(2026, 12, 6).unwrap();
    let to = chrono::NaiveDate::from_ymd_opt(2026, 12, 9).unwrap();
    let (sql, p) = s.scan_sql("flows", "live", from, to).unwrap();
    let c = s.reader().unwrap();
    let got = flow_rows(
        &c,
        &format!("SELECT epoch_us(ts_end), src_ip, dst_ip, bytes_ts::BIGINT FROM ({sql}) AS s"),
        &p,
    );
    let want = flow_rows(
        &c,
        "SELECT epoch_us(ts_end), src_ip, dst_ip, bytes_ts::BIGINT FROM v_flows \
         WHERE dataset = 'live' AND day BETWEEN DATE '2026-12-06' AND DATE '2026-12-09'",
        &[],
    );
    assert_eq!(got.len(), 5);
    assert_eq!(got, want);
    assert!(got.iter().any(|r| r.1 == ip("fe80::1")));
    // Only the parts of live 2026-12-06..08 are referenced.
    assert!(sql.contains("dataset=live/day=2026-12-06/"), "{sql}");
    assert!(sql.contains("dataset=live/day=2026-12-08/"), "{sql}");
    assert!(!sql.contains("day=2026-12-01"), "{sql}");
    assert!(!sql.contains("r.pcap"), "{sql}");
    assert!(!sql.contains("union_by_name"), "{sql}");

    // Rollups too, and a range with no part is hot-only.
    let (sql, p) = s.scan_sql("conv_1h", "live", from, to).unwrap();
    let n: i64 = c
        .query_row(
            &format!("SELECT sum(bytes_ts)::BIGINT FROM ({sql}) AS s"),
            duckdb::params_from_iter(p.iter()),
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 2 + 3 + 4 + 6 + 7);
    let (sql, _) = s.scan_sql("flows", "live", to, to).unwrap();
    assert!(!sql.contains("read_parquet"), "{sql}");
    let (sql, p) = s.scan_sql("flows", "r.pcap", from, to).unwrap();
    assert!(!sql.contains("dataset=live"), "{sql}");
    let n: i64 = c
        .query_row(
            &format!("SELECT count(*) FROM ({sql}) AS s"),
            duckdb::params_from_iter(p.iter()),
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
    assert!(s.scan_sql("hosts", "live", from, to).is_err());
}

#[test]
fn listed_part_missing_at_open_is_forgotten() {
    let dir = TempDir::new().unwrap();
    {
        let mut s = open(&dir);
        s.write_batch(&batch(vec![
            flow(t("2026-12-07T10:00:00Z"), 1),
            flow(t("2026-12-08T10:00:00Z"), 2),
        ]))
        .unwrap();
        s.roll_over(now()).unwrap();
    }
    let lost = parquets(&dir.path().join("flows/dataset=live/day=2026-12-07"));
    assert_eq!(lost.len(), 1);
    std::fs::remove_file(&lost[0]).unwrap();
    let s = open(&dir);
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 1);
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM archive_parts WHERE table_name = 'flows'"
        ),
        1
    );
}

#[test]
fn a_failing_part_is_skipped_then_retried() {
    // One part that cannot be exported must not block the parts after it,
    // and is tried again later (review M8c).
    let dir = TempDir::new().unwrap();
    let mut s = open(&dir);
    let y = t("2026-12-08T10:00:00Z");
    s.write_batch(&batch(vec![flow(y - Duration::days(1), 1), flow(y, 2)]))
        .unwrap();
    // A file where the 2026-12-07 flows part directory must go.
    let blocker = dir.path().join("flows/dataset=live/day=2026-12-07");
    std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
    std::fs::write(&blocker, b"").unwrap();
    let drain = |s: &mut Store, at: DateTime<Utc>| {
        for _ in 0..100 {
            if !s.archive_next(at).unwrap() {
                return;
            }
        }
        panic!("archive_next does not converge");
    };
    let flows_day = |s: &Store, day: &str| {
        count_p(
            s,
            "SELECT count(*) FROM archive_parts WHERE table_name = 'flows' AND day = ?::DATE",
            day,
        )
    };
    drain(&mut s, now());
    assert_eq!(flows_day(&s, "2026-12-07"), 0, "the bad part stays hot");
    assert_eq!(flows_day(&s, "2026-12-08"), 1, "the next day is archived");
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 1);
    // The cause goes away: not retried before its delay, then archived.
    std::fs::remove_file(&blocker).unwrap();
    drain(&mut s, now() + Duration::minutes(5));
    assert_eq!(flows_day(&s, "2026-12-07"), 0);
    drain(&mut s, now() + Duration::minutes(11));
    assert_eq!(flows_day(&s, "2026-12-07"), 1);
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 0);
    assert_eq!(count(&s, "SELECT count(*) FROM v_flows"), 2);
}
