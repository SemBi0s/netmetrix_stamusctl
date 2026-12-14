use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use netmap_server::eve::*;
use netmap_server::net::{Networks, parse_ip};
use netmap_server::oui::{OuiTable, vendor_for};
use netmap_server::rollup::Aggregator;
use netmap_server::store::{Batch, Checkpoint, DatasetUpsert, Store, StoreConfig};
use tempfile::TempDir;

fn ip(s: &str) -> u128 {
    parse_ip(s).unwrap()
}

fn t(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().into()
}

fn cfg(dir: &TempDir) -> StoreConfig {
    StoreConfig {
        data_dir: dir.path().to_path_buf(),
        memory_limit: "256MB".into(),
        threads: 1,
    }
}

fn agg() -> Aggregator {
    Aggregator::new(Arc::new(
        Networks::parse("10.0.0.0/8,192.168.0.0/16", "").unwrap(),
    ))
}

fn flow(src: &str, sport: u16, dst: &str, dport: u16, start: &str, end: &str, b: u64) -> Event {
    Event::Flow(FlowEv {
        dataset: "live".into(),
        ts: t(end),
        ts_start: t(start),
        ts_end: t(end),
        src_ip: ip(src),
        dst_ip: ip(dst),
        flow_id: Some(1),
        src_port: Some(sport),
        dst_port: Some(dport),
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

fn dns_answer(ts: &str, name: &str, addr: &str) -> Event {
    Event::Dns(DnsEv {
        dataset: "live".into(),
        ts: t(ts),
        src_ip: ip("10.0.0.53"),
        dst_ip: ip("10.0.0.1"),
        flow_id: Some(7),
        dns_type: Some("answer".into()),
        rrname: name.into(),
        rrtype: Some("A".into()),
        rcode: Some("NOERROR".into()),
        answers: vec![addr.into()],
    })
}

fn arp(ts: DateTime<Utc>, addr: &str, mac: &str) -> Event {
    Event::Arp(ArpEv {
        dataset: "live".into(),
        ts,
        ip: ip(addr),
        mac: mac.into(),
    })
}

fn batch(events: Vec<Event>, offset: u64) -> Batch {
    let mut a = agg();
    for e in &events {
        a.add(e);
    }
    Batch {
        rollups: a.drain(),
        events,
        baseline: Default::default(),
        checkpoint: Checkpoint {
            path: "/eve.json".into(),
            inode: 42,
            offset,
        },
    }
}

fn count(store: &Store, sql: &str) -> i64 {
    store
        .reader()
        .unwrap()
        .query_row(sql, [], |r| r.get::<_, i64>(0))
        .unwrap()
}

fn text(store: &Store, sql: &str) -> Option<String> {
    store
        .reader()
        .unwrap()
        .query_row(sql, [], |r| r.get::<_, Option<String>>(0))
        .unwrap()
}

#[test]
fn batch_and_checkpoint_are_atomic() {
    let dir = TempDir::new().unwrap();
    {
        let mut s = Store::open(&cfg(&dir)).unwrap();
        let evs = (0..3)
            .map(|i| {
                flow(
                    "10.0.0.1",
                    50000 + i,
                    "10.0.0.2",
                    445,
                    "2026-12-08T10:00:00Z",
                    "2026-12-08T10:00:10Z",
                    1000,
                )
            })
            .collect();
        s.write_batch(&batch(evs, 300)).unwrap();
    }
    let mut s = Store::open(&cfg(&dir)).unwrap();
    let cp = s.checkpoint("/eve.json").unwrap().unwrap();
    assert_eq!(
        (cp.path.as_str(), cp.inode, cp.offset),
        ("/eve.json", 42, 300)
    );
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 3);
    let rollup_rows = count(&s, "SELECT count(*) FROM conv_1m");

    // A batch whose dataset upsert violates `datasets.kind NOT NULL`.
    let mut bad = batch(
        vec![flow(
            "10.0.0.1",
            50010,
            "10.0.0.2",
            445,
            "2026-12-08T10:01:00Z",
            "2026-12-08T10:01:10Z",
            5,
        )],
        600,
    );
    bad.rollups.datasets.push(DatasetUpsert {
        id: "live".into(),
        kind: None,
        first_event: t("2026-12-08T10:01:10Z"),
        last_event: t("2026-12-08T10:01:10Z"),
        flows: 1,
        events: 1,
    });
    // Fails on the last upsert, after the raw rows and rollups were appended.
    let err = format!("{:#}", s.write_batch(&bad).unwrap_err());
    assert!(err.contains("upserting datasets"), "{err}");
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 3);
    assert_eq!(count(&s, "SELECT count(*) FROM conv_1m"), rollup_rows);
    assert_eq!(s.checkpoint("/eve.json").unwrap().unwrap().offset, 300);

    // The store stays usable after the failed batch.
    let ok = batch(
        vec![flow(
            "10.0.0.1",
            50011,
            "10.0.0.2",
            445,
            "2026-12-08T10:02:00Z",
            "2026-12-08T10:02:10Z",
            5,
        )],
        700,
    );
    s.write_batch(&ok).unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM flows"), 4);
    assert_eq!(s.checkpoint("/eve.json").unwrap().unwrap().offset, 700);
    assert!(s.checkpoint("/other.json").unwrap().is_none());
}

#[test]
fn rollups_sum_per_minute_and_hour() {
    let dir = TempDir::new().unwrap();
    let mut s = Store::open(&cfg(&dir)).unwrap();
    let a = flow(
        "10.0.0.1",
        50000,
        "10.0.0.2",
        445,
        "2026-12-08T10:00:01Z",
        "2026-12-08T10:00:10Z",
        1000,
    );
    let b = flow(
        "10.0.0.1",
        50001,
        "10.0.0.2",
        445,
        "2026-12-08T10:00:20Z",
        "2026-12-08T10:00:50Z",
        2000,
    );
    // Two batches: rollup rows are deltas that queries sum.
    s.write_batch(&batch(vec![a], 1)).unwrap();
    s.write_batch(&batch(vec![b], 2)).unwrap();
    let q = |table: &str, bucket: &str, col: &str| {
        count(
            &s,
            &format!(
                "SELECT sum({col})::BIGINT FROM {table} WHERE bucket = TIMESTAMPTZ '{bucket}' \
                 AND dataset = 'live'"
            ),
        )
    };
    assert_eq!(q("conv_1m", "2026-12-08 10:00:00+00", "bytes_ts"), 3000);
    assert_eq!(q("conv_1m", "2026-12-08 10:00:00+00", "flows"), 2);
    assert_eq!(q("conv_1m", "2026-12-08 10:00:00+00", "pkts"), 10);
    assert_eq!(q("conv_1h", "2026-12-08 10:00:00+00", "bytes_ts"), 3000);
    assert_eq!(q("conv_1h", "2026-12-08 10:00:00+00", "bytes_tc"), 200);
    let h = |table: &str, addr: &str, col: &str| {
        count(
            &s,
            &format!(
                "SELECT sum({col})::BIGINT FROM {table} WHERE ip = {} \
                 AND bucket = TIMESTAMPTZ '2026-12-08 10:00:00+00'",
                ip(addr)
            ),
        )
    };
    assert_eq!(h("host_1m", "10.0.0.1", "bytes_out"), 3000);
    assert_eq!(h("host_1m", "10.0.0.1", "bytes_in"), 200);
    assert_eq!(h("host_1m", "10.0.0.1", "flows_out"), 2);
    assert_eq!(h("host_1h", "10.0.0.2", "bytes_in"), 3000);
    assert_eq!(h("host_1h", "10.0.0.2", "flows_in"), 2);
    assert_eq!(
        count(&s, "SELECT flows::BIGINT FROM datasets WHERE id = 'live'"),
        2
    );
    assert_eq!(
        text(&s, "SELECT kind FROM datasets WHERE id = 'live'").as_deref(),
        Some("live")
    );
}

#[test]
fn rollup_src_port_well_known_only() {
    let dir = TempDir::new().unwrap();
    let mut s = Store::open(&cfg(&dir)).unwrap();
    let from53 = flow(
        "10.0.0.53",
        53,
        "10.0.0.9",
        40000,
        "2026-12-08T10:00:01Z",
        "2026-12-08T10:00:02Z",
        10,
    );
    let eph1 = flow(
        "10.0.0.1",
        51522,
        "10.0.0.2",
        445,
        "2026-12-08T10:00:01Z",
        "2026-12-08T10:00:02Z",
        10,
    );
    let eph2 = flow(
        "10.0.0.1",
        51523,
        "10.0.0.2",
        445,
        "2026-12-08T10:00:03Z",
        "2026-12-08T10:00:04Z",
        10,
    );
    s.write_batch(&batch(vec![from53, eph1, eph2], 1)).unwrap();
    for table in ["conv_1m", "conv_1h"] {
        assert_eq!(
            count(
                &s,
                &format!(
                    "SELECT src_port::BIGINT FROM {table} WHERE src_ip = {}",
                    ip("10.0.0.53")
                )
            ),
            53
        );
        // Ephemeral source ports fold into one NULL row.
        assert_eq!(
            count(
                &s,
                &format!(
                    "SELECT count(*) FROM {table} WHERE src_ip = {} AND src_port IS NULL",
                    ip("10.0.0.1")
                )
            ),
            1
        );
        assert_eq!(
            count(
                &s,
                &format!(
                    "SELECT flows::BIGINT FROM {table} WHERE src_ip = {}",
                    ip("10.0.0.1")
                )
            ),
            2
        );
    }
    // Raw flows keep the real source port.
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM flows WHERE src_port IN (51522, 51523)"
        ),
        2
    );
}

/// Source ports above 1023 that have a service name (`service_label`'s
/// table: mDNS 5353, RDP 3389, …) are kept too; other high ports fold into
/// the NULL ("éphémère") row, so the dimension stays bounded.
#[test]
fn rollup_src_port_keeps_named_services() {
    let dir = TempDir::new().unwrap();
    let mut s = Store::open(&cfg(&dir)).unwrap();
    let at = ("2026-12-08T10:00:01Z", "2026-12-08T10:00:02Z");
    let events = vec![
        flow("10.0.0.20", 5353, "10.0.0.21", 5353, at.0, at.1, 10),
        flow("10.0.0.30", 3389, "10.0.0.31", 50000, at.0, at.1, 10),
        flow("10.0.0.40", 8080, "10.0.0.41", 80, at.0, at.1, 10),
        flow("10.0.0.50", 1023, "10.0.0.51", 80, at.0, at.1, 10),
    ];
    s.write_batch(&batch(events, 1)).unwrap();
    for table in ["conv_1m", "conv_1h"] {
        let sport = |src: &str| {
            count(
                &s,
                &format!(
                    "SELECT COALESCE(src_port::BIGINT, -1) FROM {table} WHERE src_ip = {}",
                    ip(src)
                ),
            )
        };
        assert_eq!(sport("10.0.0.20"), 5353, "{table}");
        assert_eq!(sport("10.0.0.30"), 3389, "{table}");
        assert_eq!(sport("10.0.0.40"), -1, "{table}");
        assert_eq!(sport("10.0.0.50"), 1023, "{table}");
    }
}

#[test]
fn ipv6_and_high_bit_ips_round_trip() {
    let dir = TempDir::new().unwrap();
    let mut s = Store::open(&cfg(&dir)).unwrap();
    // fe80::1 has the top bit of the u128 set.
    let f = flow(
        "fe80::1",
        546,
        "2001:db8::1",
        547,
        "2026-12-08T10:00:00Z",
        "2026-12-08T10:00:01Z",
        10,
    );
    s.write_batch(&batch(vec![f], 1)).unwrap();
    let c = s.reader().unwrap();
    for sql in [
        "SELECT src_ip, dst_ip FROM flows",
        "SELECT src_ip, dst_ip FROM conv_1m",
        "SELECT src_ip, dst_ip FROM conv_1h",
    ] {
        let (a, b): (u128, u128) = c
            .query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!((a, b), (ip("fe80::1"), ip("2001:db8::1")), "{sql}");
    }
    let mut st = c.prepare("SELECT ip FROM hosts ORDER BY ip").unwrap();
    let hosts: Vec<u128> = st
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(hosts, vec![ip("2001:db8::1"), ip("fe80::1")]);
    assert!(ip("fe80::1") > 1u128 << 127);
}

#[test]
fn flow_crossing_midnight_lands_in_end_day() {
    let dir = TempDir::new().unwrap();
    let mut s = Store::open(&cfg(&dir)).unwrap();
    let f = flow(
        "10.0.0.1",
        50000,
        "10.0.0.2",
        445,
        "2026-12-07T23:59:50Z",
        "2026-12-08T00:00:20Z",
        10,
    );
    s.write_batch(&batch(vec![f], 1)).unwrap();
    for sql in [
        "SELECT day::VARCHAR FROM flows",
        "SELECT day::VARCHAR FROM conv_1m",
        "SELECT day::VARCHAR FROM conv_1h",
        "SELECT DISTINCT day::VARCHAR FROM host_1m",
    ] {
        assert_eq!(text(&s, sql).as_deref(), Some("2026-12-08"), "{sql}");
    }
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM conv_1m WHERE bucket = TIMESTAMPTZ '2026-12-08 00:00:00+00'"
        ),
        1
    );
}

/// `HH:MM` (UTC) of `col` in `table` for `addr`.
fn seen(s: &Store, col: &str, table: &str, addr: &str) -> Option<String> {
    text(
        s,
        &format!(
            "SELECT strftime({col}::TIMESTAMP, '%H:%M') FROM {table} WHERE ip = {}",
            ip(addr)
        ),
    )
}

#[test]
fn hosts_first_last_seen_and_names() {
    let dir = TempDir::new().unwrap();
    let mut s = Store::open(&cfg(&dir)).unwrap();
    s.write_batch(&batch(
        vec![dns_answer(
            "2026-12-08T10:00:00Z",
            "example.org",
            "192.0.2.10",
        )],
        1,
    ))
    .unwrap();
    let name_q = format!(
        "SELECT count::BIGINT FROM host_names WHERE ip = {} AND name = 'example.org' \
         AND source = 'dns'",
        ip("192.0.2.10")
    );
    assert_eq!(count(&s, &name_q), 1);
    s.write_batch(&batch(
        vec![dns_answer(
            "2026-12-08T11:00:00Z",
            "example.org",
            "192.0.2.10",
        )],
        2,
    ))
    .unwrap();
    assert_eq!(count(&s, &name_q), 2);
    assert_eq!(
        seen(&s, "first_seen", "host_names", "192.0.2.10").unwrap(),
        "10:00"
    );
    assert_eq!(
        seen(&s, "last_seen", "host_names", "192.0.2.10").unwrap(),
        "11:00"
    );
    // Both DNS endpoints are known hosts.
    assert_eq!(
        seen(&s, "first_seen", "hosts", "10.0.0.53").unwrap(),
        "10:00"
    );
    assert_eq!(
        seen(&s, "last_seen", "hosts", "10.0.0.53").unwrap(),
        "11:00"
    );
    // An older event lowers first_seen without touching last_seen.
    s.write_batch(&batch(
        vec![dns_answer(
            "2026-12-08T09:00:00Z",
            "example.org",
            "192.0.2.10",
        )],
        3,
    ))
    .unwrap();
    assert_eq!(
        seen(&s, "first_seen", "hosts", "10.0.0.53").unwrap(),
        "09:00"
    );
    assert_eq!(
        seen(&s, "last_seen", "hosts", "10.0.0.53").unwrap(),
        "11:00"
    );

    s.write_batch(&batch(
        vec![arp(
            t("2026-12-08T12:00:00Z"),
            "10.0.0.53",
            "02:00:5e:00:53:14",
        )],
        4,
    ))
    .unwrap();
    assert_eq!(
        text(
            &s,
            &format!("SELECT mac FROM hosts WHERE ip = {}", ip("10.0.0.53"))
        )
        .as_deref(),
        Some("02:00:5e:00:53:14")
    );
    // A later batch without MAC information keeps the known MAC.
    s.write_batch(&batch(
        vec![dns_answer(
            "2026-12-08T13:00:00Z",
            "example.org",
            "192.0.2.10",
        )],
        5,
    ))
    .unwrap();
    assert_eq!(
        text(
            &s,
            &format!("SELECT mac FROM hosts WHERE ip = {}", ip("10.0.0.53"))
        )
        .as_deref(),
        Some("02:00:5e:00:53:14")
    );
}

#[test]
fn tls_sni_and_http_hostname_name_the_server() {
    let dir = TempDir::new().unwrap();
    let mut s = Store::open(&cfg(&dir)).unwrap();
    let tls = Event::Tls(TlsEv {
        dataset: "live".into(),
        ts: t("2026-12-08T10:00:00Z"),
        src_ip: ip("10.0.0.1"),
        dst_ip: ip("198.51.100.7"),
        flow_id: None,
        src_port: Some(50000),
        dst_port: Some(443),
        sni: Some("www.example.org".into()),
        subject: None,
        issuer: None,
        version: Some("TLS 1.3".into()),
        ja3: None,
        ja3s: None,
        ja4: None,
        fingerprint: None,
    });
    let http = Event::Http(HttpEv {
        dataset: "live".into(),
        ts: t("2026-12-08T10:00:00Z"),
        src_ip: ip("10.0.0.1"),
        dst_ip: ip("198.51.100.8"),
        flow_id: None,
        src_port: Some(50001),
        dst_port: Some(80),
        hostname: Some("plain.example.org".into()),
        url: Some("/".into()),
        method: Some("GET".into()),
        status: Some(200),
        content_type: None,
        user_agent: None,
        length: Some(12),
    });
    s.write_batch(&batch(vec![tls, http], 1)).unwrap();
    let name = |addr: &str| {
        text(
            &s,
            &format!(
                "SELECT name || '/' || source FROM host_names WHERE ip = {}",
                ip(addr)
            ),
        )
    };
    assert_eq!(name("198.51.100.7").unwrap(), "www.example.org/tls");
    assert_eq!(name("198.51.100.8").unwrap(), "plain.example.org/http");
    assert_eq!(count(&s, "SELECT count(*) FROM tls"), 1);
    assert_eq!(count(&s, "SELECT count(*) FROM http"), 1);
}

#[test]
fn every_raw_event_type_is_stored() {
    let dir = TempDir::new().unwrap();
    let mut s = Store::open(&cfg(&dir)).unwrap();
    let mut events = Vec::new();
    for name in [
        "flow",
        "flow_icmp",
        "dns",
        "tls",
        "http",
        "fileinfo",
        "alert",
        "arp",
        "replay_flow",
    ] {
        let p = format!("{}/tests/fixtures/{name}.jsonl", env!("CARGO_MANIFEST_DIR"));
        for line in std::fs::read(p).unwrap().split(|b| *b == b'\n') {
            if let Ok(Some(ev)) = parse_line(line, "suricata") {
                events.push(ev);
            }
        }
    }
    s.write_batch(&batch(events, 1)).unwrap();
    for table in ["flows", "dns", "tls", "http", "files", "alerts"] {
        assert!(
            count(&s, &format!("SELECT count(*) FROM {table}")) > 0,
            "{table} empty"
        );
    }
    assert!(
        text(
            &s,
            "SELECT answers[1] FROM dns WHERE len(answers) > 0 LIMIT 1"
        )
        .is_some()
    );
    // ICMP flows have no ports.
    assert!(count(&s, "SELECT count(*) FROM flows WHERE dst_port IS NULL") > 0);
    // Replays are their own dataset.
    assert_eq!(
        text(&s, "SELECT kind FROM datasets WHERE id <> 'live' LIMIT 1").as_deref(),
        Some("replay")
    );
}

const OUI_FIXTURE: &str = "Registry,Assignment,Organization Name,Organization Address\r
MA-L,525400,QEMU virtual NIC,\r
MA-L,00000C,\"Cisco Systems, Inc\",\"170 West Tasman Drive San Jose CA US 95134 \"\r
MA-L,080027,PCS Systemtechnik GmbH,Truderinger Str. 13 Muenchen  DE 81677 \r
MA-L,FCFBFB,\"Cisco Systems, Inc\",\"80 West Tasman Drive San Jose CA US 94568 \"\r
";

#[test]
fn mac_vendor_lookup() {
    let table = OuiTable::from_csv(OUI_FIXTURE);
    assert_eq!(table.len(), 4);
    let qemu = table.lookup("52:54:00:3a:91:0c").expect("QEMU prefix");
    assert!(qemu.contains("QEMU"), "{qemu}");
    assert_eq!(
        table.lookup("00-00-0C-12-34-56"),
        Some("Cisco Systems, Inc")
    );
    assert_eq!(
        table.lookup("0800.2712.3456"),
        Some("PCS Systemtechnik GmbH")
    );
    assert_eq!(
        table.lookup("fc:fb:fb:00:00:01"),
        Some("Cisco Systems, Inc")
    );
    assert_eq!(table.lookup("00:11:22:33:44:55"), None);
    assert_eq!(table.lookup("zz"), None);
    assert_eq!(table.lookup(""), None);
    assert_eq!(table.lookup("52:54"), None);
    // The embedded registry is optional; malformed input never matches.
    assert_eq!(vendor_for("zz"), None);

    let dir = TempDir::new().unwrap();
    let mut s = Store::open(&cfg(&dir)).unwrap();
    let ev = arp(t("2026-12-08T12:00:00Z"), "10.0.0.7", "52:54:00:3A:91:0C");
    let mut a = agg().with_oui(Arc::new(table));
    a.add(&ev);
    let b = Batch {
        rollups: a.drain(),
        events: vec![ev],
        baseline: Default::default(),
        checkpoint: Checkpoint {
            path: "/eve.json".into(),
            inode: 1,
            offset: 1,
        },
    };
    s.write_batch(&b).unwrap();
    let v = text(
        &s,
        &format!("SELECT mac_vendor FROM hosts WHERE ip = {}", ip("10.0.0.7")),
    );
    assert_eq!(v.as_deref(), Some("QEMU virtual NIC"));
    assert_eq!(
        text(
            &s,
            &format!("SELECT mac FROM hosts WHERE ip = {}", ip("10.0.0.7"))
        )
        .as_deref(),
        Some("52:54:00:3a:91:0c")
    );
}

#[test]
fn future_last_seen_clamped() {
    let dir = TempDir::new().unwrap();
    let mut s = Store::open(&cfg(&dir)).unwrap();
    let future = Utc::now() + Duration::days(1);
    s.write_batch(&batch(
        vec![arp(future, "10.0.0.8", "02:00:5e:00:53:08")],
        1,
    ))
    .unwrap();
    let limit = Utc::now() + Duration::minutes(5);
    let last: i64 = count(
        &s,
        &format!(
            "SELECT epoch_us(last_seen) FROM hosts WHERE ip = {}",
            ip("10.0.0.8")
        ),
    );
    assert!(last <= limit.timestamp_micros(), "last_seen not clamped");
    let first: i64 = count(
        &s,
        &format!(
            "SELECT epoch_us(first_seen) FROM hosts WHERE ip = {}",
            ip("10.0.0.8")
        ),
    );
    assert!(first <= last);
}

/// A scanner burst: 5 000 new hosts and names in one batch must not cost one
/// statement per row (spec §6 ingest lag < 5 s). Only the hosts/names upsert
/// is timed (no events, no dataset row): 5 s in a debug build, 1 s in release.
#[test]
fn bulk_upsert_5000_hosts_is_fast() {
    use netmap_server::store::{HostUpsert, NameUpsert, RollupDelta};
    let dir = TempDir::new().unwrap();
    let mut s = Store::open(&cfg(&dir)).unwrap();
    let ts0 = t("2026-12-09T10:00:00Z");
    let n = 5_000u32;
    let hosts: Vec<HostUpsert> = (0..n)
        .map(|i| HostUpsert {
            dataset: "live".into(),
            ip: ip(&format!("45.33.{}.{}", i / 256, i % 256)),
            first_seen: ts0,
            last_seen: ts0 + Duration::seconds(i as i64),
            mac: None,
            mac_vendor: None,
            internal: false,
        })
        .collect();
    let names: Vec<NameUpsert> = (0..n)
        .map(|i| NameUpsert {
            dataset: "live".into(),
            ip: ip(&format!("45.33.{}.{}", i / 256, i % 256)),
            name: format!("h{i}.example"),
            source: "dns".into(),
            first_seen: ts0,
            last_seen: ts0,
            count: 2,
        })
        .collect();
    let mk = |offset, datasets: bool| Batch {
        events: Vec::new(),
        rollups: RollupDelta {
            hosts: if datasets { Vec::new() } else { hosts.clone() },
            names: if datasets { Vec::new() } else { names.clone() },
            datasets: if datasets {
                vec![DatasetUpsert {
                    id: "live".into(),
                    kind: Some("live".into()),
                    first_event: ts0,
                    last_event: ts0,
                    flows: 5,
                    events: 7,
                }]
            } else {
                Vec::new()
            },
            ..Default::default()
        },
        baseline: Default::default(),
        checkpoint: Checkpoint {
            path: "/eve.json".into(),
            inode: 1,
            offset,
        },
    };
    let budget = std::time::Duration::from_secs(if cfg!(debug_assertions) { 5 } else { 1 });
    let t0 = std::time::Instant::now();
    s.write_batch(&mk(1, false)).unwrap();
    let first = t0.elapsed();
    // Second batch: every row conflicts and merges.
    let t1 = std::time::Instant::now();
    s.write_batch(&mk(2, false)).unwrap();
    let second = t1.elapsed();
    println!("5000 new hosts+names: {first:?}; 5000 merges: {second:?}");
    assert!(first < budget, "{first:?}");
    assert!(second < budget, "{second:?}");
    // Dataset rows, untimed (their per-row statement has its own test).
    s.write_batch(&mk(3, true)).unwrap();
    s.write_batch(&mk(4, true)).unwrap();
    assert_eq!(count(&s, "SELECT count(*) FROM hosts"), n as i64);
    assert_eq!(
        count(&s, "SELECT sum(count)::BIGINT FROM host_names"),
        4 * n as i64
    );
    assert_eq!(
        count(&s, "SELECT flows::BIGINT * 100 + events FROM datasets"),
        10 * 100 + 14
    );
}

/// Two rows for one host in one batch: MAC and vendor come from the same row
/// (the latest with a MAC), never the MAC of one and the vendor of another.
#[test]
fn upsert_hosts_mac_and_vendor_from_one_row() {
    use netmap_server::store::{HostUpsert, RollupDelta};
    let dir = TempDir::new().unwrap();
    let mut s = Store::open(&cfg(&dir)).unwrap();
    let ts0 = t("2026-12-09T10:00:00Z");
    let row = |secs, mac: &str, vendor: Option<&str>| HostUpsert {
        dataset: "live".into(),
        ip: ip("10.0.0.9"),
        first_seen: ts0,
        last_seen: ts0 + Duration::seconds(secs),
        mac: Some(mac.into()),
        mac_vendor: vendor.map(Into::into),
        internal: true,
    };
    let batch = Batch {
        events: Vec::new(),
        rollups: RollupDelta {
            // Older row has a vendor; the newer one's MAC has no known vendor.
            hosts: vec![
                row(1, "00:50:56:aa:bb:cc", Some("VMware")),
                row(2, "02:00:00:00:00:01", None),
            ],
            ..Default::default()
        },
        baseline: Default::default(),
        checkpoint: Checkpoint {
            path: "/eve.json".into(),
            inode: 1,
            offset: 1,
        },
    };
    s.write_batch(&batch).unwrap();
    let q = |col: &str| text(&s, &format!("SELECT {col} FROM hosts"));
    assert_eq!(q("mac").as_deref(), Some("02:00:00:00:00:01"));
    assert_eq!(q("mac_vendor"), None);
}
