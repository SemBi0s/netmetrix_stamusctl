//! Ports and protocols queries (Task 21), over the fixture store of `common`.

mod common;

use common::bench::{Profile, bench_store, p95};
use common::*;
use netmap_server::query::Params;
use netmap_server::query::ports::{
    PortSide, port_heatmap, port_talkers, ports, ports_kpis, protocols,
};

/// Today 00:00 to the fixture's now: yesterday's 445 traffic (20:00) falls
/// in the previous window, 4444 only in this one.
fn today() -> Params {
    params_in("live", t("2026-12-09T00:00:00Z"), now())
}

/// One SQL sum over the minute rollups of `p`'s dataset and range,
/// independent of the query code.
fn conv_sum(f: &Fixture, p: &Params, expr: &str, pred: &str) -> u64 {
    f.conn()
        .query_row(
            &format!(
                "SELECT COALESCE(SUM({expr}), 0)::UBIGINT FROM v_conv_1m \
                 WHERE dataset = ? AND bucket >= ? AND bucket < ? AND ({pred})"
            ),
            duckdb::params![p.dataset, us(p.from), us(p.to)],
            |r| r.get::<_, u64>(0),
        )
        .unwrap()
}

fn conv_count_distinct(f: &Fixture, p: &Params, col: &str, pred: &str) -> u64 {
    f.conn()
        .query_row(
            &format!(
                "SELECT count(DISTINCT {col})::UBIGINT FROM v_conv_1m \
                 WHERE dataset = ? AND bucket >= ? AND bucket < ? AND ({pred})"
            ),
            duckdb::params![p.dataset, us(p.from), us(p.to)],
            |r| r.get::<_, u64>(0),
        )
        .unwrap()
}

fn us(t: chrono::DateTime<chrono::Utc>) -> duckdb::types::Value {
    duckdb::types::Value::Timestamp(duckdb::types::TimeUnit::Microsecond, t.timestamp_micros())
}

#[test]
fn top_dst_ports_sorted_with_counts() {
    let f = fixture_store();
    let p = today();
    let r = ports(&f.conn(), f.dir.path(), &p, PortSide::Dst, 50).unwrap();
    let first = &r[0];
    assert_eq!((first.port, first.proto.as_str()), (Some(445), "TCP"));
    assert_eq!(first.service, "SMB");
    // 10.0.1.42 (10 flows) and 10.0.2.1..=40, all to 10.0.1.10.
    assert_eq!(first.flows, 50);
    assert_eq!(first.clients, 41);
    assert_eq!(first.servers, 1);
    assert_eq!(first.bytes, 10 * 4_100_000 + 40 * 1_000_000);
    for w in r.windows(2) {
        assert!(w[0].bytes >= w[1].bytes, "{w:?}");
    }
    // Port-less flows (ICMP) are no port.
    assert!(r.iter().all(|s| s.port.is_some()));
    let ssh = r.iter().find(|s| s.port == Some(22)).unwrap();
    assert_eq!((ssh.flows, ssh.clients, ssh.servers), (5_000, 1, 5_000));
    let dns = r.iter().filter(|s| s.port == Some(53)).count();
    assert_eq!(dns, 2, "TCP/53 and UDP/53 are two rows");
    let unnamed = r.iter().find(|s| s.port == Some(8443)).unwrap();
    assert_eq!(unnamed.service, "");
    // Limit applies and is clamped.
    assert_eq!(
        ports(&f.conn(), f.dir.path(), &p, PortSide::Dst, 2)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        ports(&f.conn(), f.dir.path(), &p, PortSide::Dst, 0)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn src_side_keeps_well_known_groups_ephemeral() {
    let f = fixture_store();
    let p = today();
    let r = ports(&f.conn(), f.dir.path(), &p, PortSide::Src, 50).unwrap();
    let dns = r
        .iter()
        .find(|s| s.port == Some(53) && s.proto == "UDP")
        .unwrap();
    assert_eq!(dns.service, "DNS");
    // The port's owner (the source using it) is the server: 10.0.1.53
    // answering 10.0.2.11..=13 and querying 9.9.9.9.
    assert_eq!((dns.flows, dns.clients, dns.servers), (4, 4, 1));
    assert!(r.iter().any(|s| s.port == Some(123)));
    let eph: Vec<_> = r.iter().filter(|s| s.port.is_none()).collect();
    assert_eq!(eph.len(), 1, "{r:?}");
    assert_eq!(eph[0].proto, "TCP/UDP");
    assert!(!eph[0].is_new);
    // The éphémère row keeps the flow's orientation: sources are clients.
    let dst = ports(&f.conn(), f.dir.path(), &p, PortSide::Dst, 200).unwrap();
    let dst_clients: u64 = conv_count_distinct(
        &f,
        &p,
        "src_ip",
        "src_port IS NULL AND dst_port IS NOT NULL",
    );
    assert_eq!(eph[0].clients, dst_clients);
    assert!(!dst.is_empty());
    // Every flow with ports is in exactly one row.
    let total: u64 = r.iter().map(|s| s.flows).sum();
    assert_eq!(total, conv_sum(&f, &p, "flows", "dst_port IS NOT NULL"));
}

#[test]
fn new_port_flagged() {
    let f = fixture_store();
    let p = today();
    let r = ports(&f.conn(), f.dir.path(), &p, PortSide::Dst, 200).unwrap();
    let get = |n: u16| r.iter().find(|s| s.port == Some(n)).unwrap();
    assert!(get(4444).is_new);
    assert!(!get(445).is_new);
    // Over -24h the previous window (12:00 two days ago to 12:00 yesterday)
    // holds no 445 traffic: it is new there.
    let d = ports(&f.conn(), f.dir.path(), &params(), PortSide::Dst, 200).unwrap();
    assert!(d.iter().find(|s| s.port == Some(445)).unwrap().is_new);
    let k = ports_kpis(&f.conn(), f.dir.path(), &p).unwrap();
    assert_eq!(k.new_ports, r.iter().filter(|s| s.is_new).count() as u64);
}

#[test]
fn protocols_both_layers() {
    let f = fixture_store();
    let p = today();
    let r = protocols(&f.conn(), f.dir.path(), &p).unwrap();
    let names = |layer: &str| -> Vec<&str> {
        r.iter()
            .filter(|s| s.layer == layer)
            .map(|s| s.name.as_str())
            .collect()
    };
    for n in ["TCP", "UDP", "ICMP"] {
        assert!(names("transport").contains(&n), "{r:?}");
    }
    for n in ["smb", "dns", "tls"] {
        assert!(names("application").contains(&n), "{r:?}");
    }
    assert!(!names("transport").contains(&"IPV6-ICMP"));
    let icmp = r.iter().find(|s| s.name == "ICMP").unwrap();
    assert_eq!(icmp.flows, 5, "ICMP and IPv6-ICMP folded");
    assert_eq!(icmp.hosts, 4);
    let sum = |layer: &str| -> u64 { r.iter().filter(|s| s.layer == layer).map(|s| s.flows).sum() };
    assert_eq!(sum("transport"), conv_sum(&f, &p, "flows", "true"));
    assert_eq!(
        sum("application"),
        conv_sum(
            &f,
            &p,
            "flows",
            "app_proto IS NOT NULL AND app_proto <> '' AND lower(app_proto) <> 'failed'"
        )
    );
}

#[test]
fn port_talkers_for_445() {
    let f = fixture_store();
    let p = today();
    let r = port_talkers(&f.conn(), f.dir.path(), &p, "tcp", 445, 20).unwrap();
    assert_eq!(r.len(), 20);
    assert_eq!(
        (r[0].client.as_str(), r[0].server.as_str()),
        ("10.0.1.42", "10.0.1.10")
    );
    assert_eq!(r[0].server_label, "fileserver.corp.lan");
    assert_eq!(r[0].client_label, "poste42.corp.lan");
    assert_eq!((r[0].flows, r[0].bytes), (10, 41_000_000));
    assert!(r[0].first <= r[0].last);
    // Upper-case proto works; another proto or port finds nothing.
    let up = port_talkers(&f.conn(), f.dir.path(), &p, "TCP", 445, 100).unwrap();
    assert_eq!(up.len(), 41);
    assert!(
        port_talkers(&f.conn(), f.dir.path(), &p, "udp", 445, 20)
            .unwrap()
            .is_empty()
    );
    assert!(
        port_talkers(&f.conn(), f.dir.path(), &p, "ipv6-icmp", 0, 20)
            .unwrap()
            .is_empty()
    );
    assert!(port_talkers(&f.conn(), f.dir.path(), &p, "tc'p", 445, 20).is_err());
    // Keyed by the destination port: 53 from 10.0.1.53 lists its clients,
    // plus its own query to 9.9.9.9 (dst 53 too).
    let dns = port_talkers(&f.conn(), f.dir.path(), &p, "udp", 53, 100).unwrap();
    assert_eq!(dns.len(), 41);
}

#[test]
fn heatmap_shape() {
    let f = fixture_store();
    let p = params_in("live", t("2026-12-09T10:00:00Z"), t("2026-12-09T11:00:00Z"));
    let h = port_heatmap(&f.conn(), f.dir.path(), &p, 12).unwrap();
    assert_eq!(h.step_secs, 60);
    assert_eq!(h.buckets.len(), 60);
    assert_eq!(h.buckets[0], p.from);
    assert_eq!(h.flows.len(), h.ports.len());
    assert!(!h.ports.is_empty());
    assert!(h.flows.iter().all(|row| row.len() == h.buckets.len()));
    // Rows by flows: at 10:xx, ICMP is port-less and excluded.
    assert!(h.ports.contains(&"TCP/4444".to_string()), "{:?}", h.ports);
    let i = h.ports.iter().position(|s| s == "TCP/4444").unwrap();
    assert_eq!(h.flows[i][35], 1);
    assert_eq!(h.flows[i].iter().sum::<u64>(), 1);
    // Limit clamps to 1..=24.
    let one = port_heatmap(&f.conn(), f.dir.path(), &p, 0).unwrap();
    assert_eq!(one.ports.len(), 1);
    // 24 h: 5 min steps.
    let day = port_heatmap(&f.conn(), f.dir.path(), &params(), 12).unwrap();
    assert_eq!(day.step_secs, 300);
    assert_eq!(day.buckets.len(), 288);
    assert_eq!(day.ports[0], "SSH/22");
}

#[test]
fn kpis_values() {
    let f = fixture_store();
    let p = today();
    let k = ports_kpis(&f.conn(), f.dir.path(), &p).unwrap();
    let tls = conv_sum(&f, &p, "bytes_ts + bytes_tc", "lower(app_proto) = 'tls'") as f64;
    let total = conv_sum(&f, &p, "bytes_ts + bytes_tc", "true") as f64;
    assert!(
        (k.tls_share_pct - tls / total * 100.0).abs() < 0.01,
        "{k:?}"
    );
    let dst = ports(&f.conn(), f.dir.path(), &p, PortSide::Dst, 200).unwrap();
    assert_eq!(k.dst_ports, dst.len() as u64);
    // smb dns tls krb5 ldap ntp http quic
    assert_eq!(k.app_protocols, 8);
    assert!(k.new_ports >= 1);
}

#[test]
fn empty_window_is_empty_not_nan() {
    let f = fixture_store();
    let p = params_in("live", t("2026-11-01T00:00:00Z"), t("2026-11-02T00:00:00Z"));
    let c = f.conn();
    let d = f.dir.path();
    assert!(ports(&c, d, &p, PortSide::Dst, 50).unwrap().is_empty());
    assert!(ports(&c, d, &p, PortSide::Src, 50).unwrap().is_empty());
    assert!(protocols(&c, d, &p).unwrap().is_empty());
    let k = ports_kpis(&c, d, &p).unwrap();
    assert_eq!(k.tls_share_pct, 0.0);
    assert_eq!((k.dst_ports, k.app_protocols, k.new_ports), (0, 0, 0));
    let h = port_heatmap(&c, d, &p, 12).unwrap();
    assert!(h.ports.is_empty() && h.flows.is_empty());
}

#[test]
fn shared_filters_apply() {
    let f = fixture_store();
    let mut p = today();
    p.proto = Some("udp".into());
    let r = ports(&f.conn(), f.dir.path(), &p, PortSide::Dst, 50).unwrap();
    assert!(r.iter().all(|s| s.proto == "UDP"), "{r:?}");
    p.proto = None;
    p.port = Some(445);
    let r = ports(&f.conn(), f.dir.path(), &p, PortSide::Dst, 50).unwrap();
    assert_eq!(r.len(), 1);
    p.port = None;
    p.proto = Some("x'; DROP".into());
    assert!(protocols(&f.conn(), f.dir.path(), &p).is_err());
}

/// Spec §6: the ports dashboard over 24 h at ~1 M flows answers in < 300 ms
/// p95 (realistic profile). Run with
/// `cargo test --release -p netmap-server --test query_ports -- --ignored --nocapture`.
fn run_bench(profile: Profile) -> std::time::Duration {
    let (dir, store) = bench_store(profile, false);
    let c = store.reader().unwrap();
    let p = params();
    let d = dir.path();
    let mut worst = std::time::Duration::ZERO;
    let mut report = |name: &str, f: &mut dyn FnMut()| {
        let (min, med, p95) = p95(20, f);
        println!("{profile:?} {name}: min {min:?} median {med:?} p95 {p95:?}");
        worst = worst.max(p95);
    };
    report("ports dst", &mut || {
        ports(&c, d, &p, PortSide::Dst, 50).unwrap();
    });
    report("ports src", &mut || {
        ports(&c, d, &p, PortSide::Src, 50).unwrap();
    });
    report("protocols", &mut || {
        protocols(&c, d, &p).unwrap();
    });
    report("ports/kpis", &mut || {
        ports_kpis(&c, d, &p).unwrap();
    });
    report("ports/heatmap", &mut || {
        port_heatmap(&c, d, &p, 12).unwrap();
    });
    report("ports/tcp/443/talkers", &mut || {
        port_talkers(&c, d, &p, "tcp", 443, 20).unwrap();
    });
    // The bench store holds the last 24 h only: over -12h the previous
    // window (the 12 h before) is full, so the `is_new` scan is measured.
    let half = params_in("live", now() - chrono::Duration::hours(12), now());
    report("ports dst -12h (previous window full)", &mut || {
        ports(&c, d, &half, PortSide::Dst, 50).unwrap();
    });
    report("ports/kpis -12h (previous window full)", &mut || {
        ports_kpis(&c, d, &half).unwrap();
    });
    worst
}

#[test]
#[ignore]
fn ports_24h_worst_case_bench() {
    let worst = run_bench(Profile::WorstCase);
    println!("WorstCase worst p95 {worst:?}");
}

#[test]
#[ignore]
fn ports_24h_realistic_under_300ms() {
    let worst = run_bench(Profile::Realistic);
    assert!(worst < std::time::Duration::from_millis(300), "{worst:?}");
}
