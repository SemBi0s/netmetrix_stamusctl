//! Dashboard queries (spec §5.4–§5.5): graph, networks, paths, top talkers,
//! search, over the fixture store of `common`.

mod common;

use std::collections::HashSet;
use std::time::Instant;

use chrono::{Duration, DurationRound, TimeZone, Utc};
use common::*;
use netmap_server::query::dashboards::{graph, networks, paths, search, top_talkers};
use netmap_server::query::{
    FOLDED_EXTERNAL, FOLDED_INTERNAL, Grain, QueryError, grain_for, parse_range, service_label,
};

/// Total bytes (in + out) of every host in the range, read independently of
/// the query code from the host rollups.
fn host_total(f: &Fixture, p: &netmap_server::query::Params) -> u64 {
    let c = f.conn();
    c.query_row(
        "SELECT COALESCE(SUM(bytes_in + bytes_out), 0)::UBIGINT FROM v_host_1m \
         WHERE dataset = ? AND bucket >= ? AND bucket < ?",
        duckdb::params![p.dataset, us(p.from), us(p.to)],
        |r| r.get::<_, u64>(0),
    )
    .unwrap()
}

fn us(t: chrono::DateTime<Utc>) -> duckdb::types::Value {
    duckdb::types::Value::Timestamp(duckdb::types::TimeUnit::Microsecond, t.timestamp_micros())
}

#[test]
fn graph_ranks_top_talkers() {
    let f = fixture_store();
    let g = graph(&f.conn(), f.dir.path(), &params(), &f.nets, 300).unwrap();
    let by_rank = |r: u32| g.nodes.iter().find(|n| n.rank == Some(r)).unwrap();
    assert_eq!(by_rank(1).id, "10.0.1.10");
    assert_eq!(by_rank(1).bytes, 91_000_000);
    assert_eq!(by_rank(1).label, "fileserver.corp.lan");
    assert_eq!(by_rank(2).id, "10.0.1.42");
    assert_eq!(by_rank(2).bytes, 42_000_000);
    assert_eq!(by_rank(3).id, "198.51.100.7");
    assert_eq!(by_rank(3).label, "www.example.com");
    assert!(!by_rank(3).internal);
    let n42 = g.nodes.iter().find(|n| n.id == "10.0.1.42").unwrap();
    assert!(n42.alerted);
    assert!(n42.internal);
    // Only the top 10 are ranked; the alert has no other endpoint than .42/.10.
    assert_eq!(g.nodes.iter().filter(|n| n.rank.is_some()).count(), 10);
    let alerted: HashSet<_> = g
        .nodes
        .iter()
        .filter(|n| n.alerted)
        .map(|n| &n.id)
        .collect();
    assert_eq!(alerted.len(), 2, "{alerted:?}");
    // The SMB edge carries the SMB/445 service.
    let e = g
        .edges
        .iter()
        .find(|e| e.src == "10.0.1.42" && e.dst == "10.0.1.10")
        .unwrap();
    assert_eq!(e.bytes, 41_000_000);
    assert_eq!(e.flows, 10);
    assert_eq!(e.services, vec!["SMB/445".to_string()]);
    // All 51 internal hosts fit in 300: only scanned externals are folded.
    assert!(!g.nodes.iter().any(|n| n.id == FOLDED_INTERNAL));
    assert!(g.nodes.iter().any(|n| n.id == FOLDED_EXTERNAL));
    assert_eq!(g.nodes.len(), 301);
}

#[test]
fn graph_caps_nodes_and_folds_rest() {
    let f = fixture_store();
    let p = params();
    let g = graph(&f.conn(), f.dir.path(), &p, &f.nets, 30).unwrap();
    assert!(g.nodes.len() <= 32, "{}", g.nodes.len());
    let int = g.nodes.iter().find(|n| n.id == FOLDED_INTERNAL).unwrap();
    let ext = g.nodes.iter().find(|n| n.id == FOLDED_EXTERNAL).unwrap();
    assert_eq!(int.label, "Autres (internes)");
    assert_eq!(ext.label, "Autres (externes)");
    assert!(int.internal && !ext.internal);
    assert_eq!(int.rank, None);
    let total: u64 = g.nodes.iter().map(|n| n.bytes).sum();
    assert_eq!(total, host_total(&f, &p));
    // The scanner's 5 000 targets are folded: edges stay bounded and the
    // scanner keeps one aggregated edge to the external fold.
    assert!(g.edges.len() < 200, "{}", g.edges.len());
    let ids: HashSet<_> = g.nodes.iter().map(|n| n.id.as_str()).collect();
    for e in &g.edges {
        assert!(ids.contains(e.src.as_str()) && ids.contains(e.dst.as_str()));
        assert!(e.services.len() <= 3);
        assert_ne!(e.src, e.dst);
    }
    // At 30 the scanner (#46) is folded too: its traffic is on the
    // internal → external fold edge.
    assert!(!ids.contains(SCANNER));
    let fold = g
        .edges
        .iter()
        .find(|e| e.src == FOLDED_INTERNAL && e.dst == FOLDED_EXTERNAL)
        .unwrap();
    assert!(fold.flows >= SCANNED as u64);
    assert_eq!(fold.services[0], "SSH/22");
    let g = graph(&f.conn(), f.dir.path(), &p, &f.nets, 50).unwrap();
    let scan = g
        .edges
        .iter()
        .find(|e| e.src == SCANNER && e.dst == FOLDED_EXTERNAL)
        .unwrap();
    assert_eq!(scan.flows, SCANNED as u64);
    assert_eq!(scan.services, vec!["SSH/22".to_string()]);
    assert_eq!(
        g.nodes.iter().map(|n| n.bytes).sum::<u64>(),
        host_total(&f, &p)
    );
    // The limit is clamped to 10..=1000.
    let g = graph(&f.conn(), f.dir.path(), &p, &f.nets, 1).unwrap();
    assert_eq!(
        g.nodes
            .iter()
            .filter(|n| !n.id.starts_with("autres:"))
            .count(),
        10
    );
    let g = graph(&f.conn(), f.dir.path(), &p, &f.nets, 1_000_000).unwrap();
    assert!(g.nodes.len() <= 1002);
}

#[test]
fn graph_filters_proto_and_port() {
    let f = fixture_store();
    let mut p = params();
    p.proto = Some("icmp".into());
    let g = graph(&f.conn(), f.dir.path(), &p, &f.nets, 300).unwrap();
    let ids: HashSet<_> = g.nodes.iter().map(|n| n.id.as_str()).collect();
    // ICMP matches ICMP and IPv6-ICMP, case-insensitively.
    assert_eq!(
        ids,
        HashSet::from(["10.0.2.5", "10.0.1.1", "fe80::1", "fe80::2"])
    );
    let svc: HashSet<_> = g.edges.iter().flat_map(|e| e.services.clone()).collect();
    assert_eq!(svc, HashSet::from(["ICMP".into(), "IPv6-ICMP".into()]));

    let mut p = params();
    p.port = Some(53);
    let g = graph(&f.conn(), f.dir.path(), &p, &f.nets, 300).unwrap();
    assert!(g.nodes.iter().any(|n| n.id == "9.9.9.9"));
    assert!(!g.nodes.iter().any(|n| n.id == "10.0.1.10"));

    let mut p = params();
    p.proto = Some("udp".into());
    p.port = Some(123);
    let g = graph(&f.conn(), f.dir.path(), &p, &f.nets, 300).unwrap();
    let ids: HashSet<_> = g.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(ids, HashSet::from(["10.0.1.1", "192.0.2.123"]));

    let mut p = params();
    p.proto = Some("TCP'; DROP TABLE flows; --".into());
    assert!(matches!(
        graph(&f.conn(), f.dir.path(), &p, &f.nets, 300),
        Err(QueryError::Invalid(_))
    ));
}

/// Fixture content used by Tasks 8 and 21: QUIC (UDP/443) and a file.
#[test]
fn fixture_has_quic_and_files() {
    let f = fixture_store();
    let mut p = params();
    p.proto = Some("udp".into());
    p.port = Some(443);
    let g = graph(&f.conn(), f.dir.path(), &p, &f.nets, 300).unwrap();
    let e = g
        .edges
        .iter()
        .find(|e| e.src == "10.0.2.4" && e.dst == "198.51.100.7")
        .unwrap();
    assert_eq!(e.services, vec!["QUIC/443".to_string()]);
    let files: i64 = f
        .conn()
        .query_row(
            "SELECT count(*) FROM v_files WHERE dataset = 'live' AND filename = 'rapport.pdf'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(files, 1);
}

#[test]
fn service_label_fallbacks() {
    assert_eq!(service_label("TCP", Some(445), Some("smb")), "SMB/445");
    assert_eq!(service_label("UDP", Some(53), None), "DNS/53");
    assert_eq!(service_label("TCP", Some(8443), None), "TCP/8443");
    assert_eq!(service_label("ICMP", None, None), "ICMP");
    assert_eq!(service_label("IPv6-ICMP", None, None), "IPv6-ICMP");
    assert_eq!(service_label("TCP", Some(443), Some("tls")), "HTTPS/443");
    assert_eq!(service_label("TCP", Some(8443), Some("tls")), "TLS/8443");
    assert_eq!(service_label("TCP", Some(22), None), "SSH/22");
    assert_eq!(service_label("TCP", Some(9100), Some("failed")), "TCP/9100");
    assert_eq!(service_label("UDP", Some(5353), Some("mdns")), "MDNS/5353");
    assert_eq!(service_label("tcp", Some(1), None), "TCP/1");
}

#[test]
fn networks_groups_and_drilldown() {
    let f = fixture_store();
    let p = params();
    let r = networks(&f.conn(), f.dir.path(), &p, &f.nets, None).unwrap();
    let g = |id: &str| r.groups.iter().find(|g| g.id == id).unwrap();
    let srv = g("Serveurs");
    assert_eq!(srv.name, "Serveurs");
    assert_eq!(srv.cidr.as_deref(), Some("10.0.1.0/24"));
    assert!(srv.internal);
    assert_eq!(srv.host_count, 5); // .1 .5 .10 .42 .53
    let inet = g("internet");
    assert_eq!(inet.name, "Internet");
    assert!(!inet.internal);
    assert_eq!(inet.host_count, 6 + SCANNED as u64);
    let printer = g("192.168.1.0/24");
    assert_eq!(printer.name, "192.168.1.0/24");
    assert_eq!(printer.cidr.as_deref(), Some("192.168.1.0/24"));
    assert_eq!(g("fd00::/64").host_count, 1);
    assert_eq!(g("Postes").host_count, 41);
    let total: u64 = r.groups.iter().map(|g| g.bytes).sum();
    assert_eq!(total, host_total(&f, &p));
    assert!(
        r.edges
            .iter()
            .any(|e| e.src == "Serveurs" && e.dst == "internet")
    );
    let pe = r
        .edges
        .iter()
        .find(|e| e.src == "Postes" && e.dst == "Serveurs")
        .unwrap();
    assert!(pe.bytes >= 40_000_000);
    assert!(r.edges.iter().all(|e| e.src != e.dst));
    assert!(r.hosts.is_empty() && r.host_edges.is_empty());

    let r = networks(&f.conn(), f.dir.path(), &p, &f.nets, Some("Serveurs")).unwrap();
    let ids: HashSet<_> = r.hosts.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(
        ids,
        HashSet::from([
            "10.0.1.1",
            "10.0.1.5",
            "10.0.1.10",
            "10.0.1.42",
            "10.0.1.53"
        ])
    );
    let e = r
        .host_edges
        .iter()
        .find(|e| e.src == "10.0.1.42" && e.dst == "10.0.1.10")
        .unwrap();
    assert_eq!(e.services, vec!["SMB/445".to_string()]);
    // Intra-group edges only.
    assert!(
        r.host_edges
            .iter()
            .all(|e| ids.contains(e.src.as_str()) && ids.contains(e.dst.as_str()))
    );
    let fs = r.hosts.iter().find(|h| h.id == "10.0.1.10").unwrap();
    assert_eq!(fs.rank, Some(1));
    assert!(
        r.hosts
            .iter()
            .find(|h| h.id == "10.0.1.42")
            .unwrap()
            .alerted
    );

    // The Internet drill-down folds beyond 300 hosts, keeping the bytes.
    let r = networks(&f.conn(), f.dir.path(), &p, &f.nets, Some("internet")).unwrap();
    assert!(r.hosts.len() <= 301, "{}", r.hosts.len());
    assert!(r.hosts.iter().any(|h| h.id == FOLDED_EXTERNAL));
    assert_eq!(
        r.hosts.iter().map(|h| h.bytes).sum::<u64>(),
        g("internet").bytes
    );
    // Unnamed subnet ids are matched exactly.
    let r = networks(&f.conn(), f.dir.path(), &p, &f.nets, Some("192.168.1.0/24")).unwrap();
    assert_eq!(r.hosts.len(), 1);
    assert_eq!(r.hosts[0].id, "192.168.1.20");
    for bad in ["Inconnu", "192.168.1.0/23", "10.0.1.0/24", "8.8.8.0/24", ""] {
        assert!(
            matches!(
                networks(&f.conn(), f.dir.path(), &p, &f.nets, Some(bad)),
                Err(QueryError::Invalid(_))
            ),
            "{bad}"
        );
    }
}

#[test]
fn paths_top_n_sorted() {
    let f = fixture_store();
    let r = paths(&f.conn(), f.dir.path(), &params(), 20).unwrap();
    assert!(r.paths.len() <= 20 && !r.paths.is_empty());
    assert!(r.paths.windows(2).all(|w| w[0].bytes >= w[1].bytes));
    let first = &r.paths[0];
    assert_eq!(
        (
            first.src.as_str(),
            first.service.as_str(),
            first.dst.as_str()
        ),
        ("10.0.1.42", "SMB/445", "10.0.1.10")
    );
    assert_eq!(first.bytes, 41_000_000);
    assert_eq!(first.flows, 10);
    assert!(first.first <= first.last);
    let r = paths(&f.conn(), f.dir.path(), &params(), 0).unwrap();
    assert_eq!(r.paths.len(), 1);
    let r = paths(&f.conn(), f.dir.path(), &params(), 1_000).unwrap();
    assert_eq!(r.paths.len(), 100);
}

#[test]
fn paths_merge_same_service_label() {
    // TCP/53 and UDP/53 between 10.0.2.1 and 10.0.1.53 are both `DNS/53`:
    // one path, not two (the web keys paths by src|service|dst).
    let f = fixture_store();
    let mut p = params();
    p.port = Some(53);
    let r = paths(&f.conn(), f.dir.path(), &p, 100).unwrap();
    let keys: HashSet<_> = r
        .paths
        .iter()
        .map(|p| (&p.src, &p.service, &p.dst))
        .collect();
    assert_eq!(keys.len(), r.paths.len(), "{:?}", r.paths);
    let dns = r
        .paths
        .iter()
        .find(|p| p.src == "10.0.2.1" && p.dst == "10.0.1.53")
        .unwrap();
    assert_eq!(dns.service, "DNS/53");
    assert_eq!(dns.bytes, 200 + 55_000);
    assert_eq!(dns.flows, 2);
    // Both in the 09:00 hour bucket (whole hours read hour rollups).
    assert_eq!(dns.first, t("2026-12-09T09:00:00Z"));
    assert!(dns.first <= dns.last);
    assert!(r.paths.windows(2).all(|w| w[0].bytes >= w[1].bytes));
    assert_eq!(r.paths[0].src, "10.0.2.1");
    // Merging happens before the limit.
    let r = paths(&f.conn(), f.dir.path(), &p, 1).unwrap();
    assert_eq!(r.paths.len(), 1);
    assert_eq!(r.paths[0].bytes, 55_200);
}

#[test]
fn top_talkers_ranked() {
    let f = fixture_store();
    let t = top_talkers(&f.conn(), f.dir.path(), &params(), 10).unwrap();
    assert_eq!(t.len(), 10);
    assert_eq!(t[0].ip, "10.0.1.10");
    assert_eq!(t[0].rank, 1);
    assert_eq!(t[0].label, "fileserver.corp.lan");
    assert_eq!(t[0].bytes_in, 10 * 4_000_000 + 50 * 200_000);
    assert_eq!(t[0].bytes_out, 10 * 100_000 + 50 * 800_000);
    assert_eq!(t[1].ip, "10.0.1.42");
    assert_eq!(t[1].bytes_out, 41_000_000 - 1_000_000 + 200_000);
    assert!(
        t.windows(2)
            .all(|w| w[0].bytes_in + w[0].bytes_out >= w[1].bytes_in + w[1].bytes_out)
    );
    assert_eq!(
        top_talkers(&f.conn(), f.dir.path(), &params(), 0)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn search_by_ip_cidr_name_mac() {
    let f = fixture_store();
    let p = params();
    let s = |q: &str| search(&f.conn(), f.dir.path(), &p, q).unwrap();
    let hit = |hits: &[netmap_types::SearchHit], ip: &str| hits.iter().any(|h| h.ip == ip);

    let h = s("10.0.1.");
    assert!(hit(&h, "10.0.1.10"));
    assert!(h.iter().all(|h| h.ip.starts_with("10.0.1.")), "{h:?}");
    assert_eq!(h.iter().find(|h| h.ip == "10.0.1.10").unwrap().kind, "ip");
    // Partial last octet: "10.0.1.1" also matches .10 and .1.
    let h = s("10.0.1.1");
    assert!(hit(&h, "10.0.1.1") && hit(&h, "10.0.1.10"));
    assert!(!hit(&h, "10.0.1.42"));
    let h = s("10.0.1.0/24");
    assert!(hit(&h, "10.0.1.10") && hit(&h, "10.0.1.42"));
    assert!(!hit(&h, "10.0.2.1"));
    assert_eq!(h[0].kind, "cidr");
    let h = s("example");
    let named = h.iter().find(|h| h.ip == "198.51.100.7").unwrap();
    assert_eq!(named.kind, "name");
    assert_eq!(named.matched, "www.example.com");
    assert!(hit(&h, "203.0.113.80"));
    let h = s("00:50:56");
    assert_eq!(h.len(), 1);
    assert_eq!(h[0].ip, "10.0.1.10");
    assert_eq!(h[0].kind, "mac");
    assert_eq!(h[0].matched, "00:50:56:aa:bb:cc");
    assert!(hit(&s("00-50-56-AA"), "10.0.1.10"));
    assert!(hit(&s("3C22FB"), "10.0.1.42"));
    assert!(hit(&s("fe80::"), "fe80::1"));
    assert!(hit(&s("fd00:0:0:0:0:0:0:10"), "fd00::10"));
    // Max 20 hits (the scanner reached 5 000 hosts in 45.33.0.0/16).
    assert_eq!(s("45.33.").len(), 20);
    // LIKE wildcards are literal.
    assert!(s("%").is_empty());
    assert!(s("_").is_empty());
    assert!(s("").is_empty());
    assert!(matches!(
        search(&f.conn(), f.dir.path(), &p, &"a".repeat(101)),
        Err(QueryError::Invalid(_))
    ));
}

#[test]
fn dataset_isolation() {
    let f = fixture_store();
    let replay_ip = "10.66.66.66";
    // The replay also has traffic inside the live window (today 09:00).
    let g = graph(&f.conn(), f.dir.path(), &params(), &f.nets, 1000).unwrap();
    assert!(!g.nodes.iter().any(|n| n.id == replay_ip));
    let n42 = g.nodes.iter().find(|n| n.id == "10.0.1.42").unwrap();
    assert_eq!(n42.bytes, 42_000_000);
    // Live over the replay's capture time: nothing.
    let p = params_in("live", replay_time() - Duration::hours(1), replay_time());
    assert!(
        graph(&f.conn(), f.dir.path(), &p, &f.nets, 300)
            .unwrap()
            .nodes
            .is_empty()
    );
    let t = top_talkers(&f.conn(), f.dir.path(), &params(), 100).unwrap();
    assert!(!t.iter().any(|t| t.ip == replay_ip));
    assert!(
        search(&f.conn(), f.dir.path(), &params(), "10.66.")
            .unwrap()
            .is_empty()
    );
    assert!(
        search(&f.conn(), f.dir.path(), &params(), "replay")
            .unwrap()
            .is_empty()
    );

    let rp = replay_params();
    let g = graph(&f.conn(), f.dir.path(), &rp, &f.nets, 300).unwrap();
    let ids: HashSet<_> = g.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(ids, HashSet::from([replay_ip, "10.0.1.10", "198.51.100.7"]));
    assert_eq!(
        g.nodes
            .iter()
            .find(|n| n.id == "198.51.100.7")
            .unwrap()
            .label,
        "replay.example.net"
    );
    assert!(g.nodes.iter().all(|n| !n.alerted));
    let r = paths(&f.conn(), f.dir.path(), &rp, 20).unwrap();
    assert_eq!(r.paths[0].bytes, 1_000_000_000_000);
    assert!(hit_ip(
        &search(&f.conn(), f.dir.path(), &rp, "10.66.").unwrap(),
        replay_ip
    ));

    let mut bad = params();
    bad.dataset = "nope".into();
    assert!(matches!(
        graph(&f.conn(), f.dir.path(), &bad, &f.nets, 300),
        Err(QueryError::UnknownDataset(_))
    ));
    assert!(matches!(
        top_talkers(&f.conn(), f.dir.path(), &bad, 10),
        Err(QueryError::UnknownDataset(_))
    ));
}

fn hit_ip(hits: &[netmap_types::SearchHit], ip: &str) -> bool {
    hits.iter().any(|h| h.ip == ip)
}

#[test]
fn empty_store_returns_empty() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = netmap_server::store::Store::open(&netmap_server::store::StoreConfig {
        data_dir: dir.path().to_path_buf(),
        memory_limit: "256MB".into(),
        threads: 1,
    })
    .unwrap();
    let c = store.reader().unwrap();
    let nets = fixture_networks();
    let p = params();
    let g = graph(&c, dir.path(), &p, &nets, 300).unwrap();
    assert!(g.nodes.is_empty() && g.edges.is_empty());
    let n = networks(&c, dir.path(), &p, &nets, None).unwrap();
    assert!(n.groups.is_empty() && n.edges.is_empty());
    assert!(paths(&c, dir.path(), &p, 20).unwrap().paths.is_empty());
    assert!(top_talkers(&c, dir.path(), &p, 10).unwrap().is_empty());
    assert!(search(&c, dir.path(), &p, "10.").unwrap().is_empty());
}

#[test]
fn hour_grain_matches_minute_totals() {
    let f = fixture_store();
    // 3 days: hour grain; same bytes as the minute grain over 24 h here.
    let p = params_in("live", now() - Duration::days(3), now());
    assert_eq!(p.grain(), Grain::Hour);
    let g = graph(&f.conn(), f.dir.path(), &p, &f.nets, 300).unwrap();
    let n = g.nodes.iter().find(|n| n.id == "10.0.1.10").unwrap();
    assert_eq!(n.bytes, 91_000_000);
    assert_eq!(n.rank, Some(1));
}

/// Hour rollups for whole hours plus minute rollups for the edges add up to
/// exactly what the minute rollups alone say, on unaligned ranges.
#[test]
fn mixed_grain_totals_equal_minute_reads() {
    let f = fixture_store();
    let c = f.conn();
    let minute_total = |p: &netmap_server::query::Params| -> u64 {
        let from = p.from.duration_trunc(Duration::minutes(1)).unwrap();
        c.query_row(
            "SELECT COALESCE(SUM(bytes_in + bytes_out), 0)::UBIGINT FROM v_host_1m \
             WHERE dataset = 'live' AND bucket >= ? AND bucket < ?",
            duckdb::params![us(from), us(p.to)],
            |r| r.get::<_, u64>(0),
        )
        .unwrap()
    };
    let minute_conv = |p: &netmap_server::query::Params, src: &str, dst: &str| -> u64 {
        let from = p.from.duration_trunc(Duration::minutes(1)).unwrap();
        c.query_row(
            "SELECT COALESCE(SUM(bytes_ts + bytes_tc), 0)::UBIGINT FROM v_conv_1m \
             WHERE dataset = 'live' AND bucket >= ? AND bucket < ? AND src_ip = ? AND dst_ip = ?",
            duckdb::params![
                us(from),
                us(p.to),
                duckdb::types::Value::UHugeInt(ip(src)),
                duckdb::types::Value::UHugeInt(ip(dst))
            ],
            |r| r.get::<_, u64>(0),
        )
        .unwrap()
    };
    for (from, to) in [
        ("2026-12-09T08:17:30Z", "2026-12-09T11:42:10Z"), // edges + 3 whole hours
        ("2026-12-09T08:00:00Z", "2026-12-09T10:20:00Z"), // aligned start
        ("2026-12-09T09:05:00Z", "2026-12-09T09:40:00Z"), // inside one hour
        ("2026-12-08T19:30:00Z", "2026-12-09T09:10:00Z"), // across the archived day
    ] {
        let p = params_in("live", t(from), t(to));
        let g = graph(&c, f.dir.path(), &p, &f.nets, 1000).unwrap();
        let total = minute_total(&p);
        assert!(total > 0, "{from}");
        assert_eq!(
            g.nodes.iter().map(|n| n.bytes).sum::<u64>(),
            total,
            "{from}"
        );
        let n = networks(&c, f.dir.path(), &p, &f.nets, None).unwrap();
        assert_eq!(
            n.groups.iter().map(|g| g.bytes).sum::<u64>(),
            total,
            "{from}"
        );
        let tt = top_talkers(&c, f.dir.path(), &p, 100).unwrap();
        let fs = tt.iter().find(|t| t.ip == "10.0.1.10").unwrap();
        let want = minute_conv(&p, "10.0.1.42", "10.0.1.10")
            + (1..=40)
                .map(|i| minute_conv(&p, &format!("10.0.2.{i}"), "10.0.1.10"))
                .sum::<u64>();
        assert_eq!(fs.bytes_in + fs.bytes_out, want, "{from}");
        let r = paths(&c, f.dir.path(), &p, 100).unwrap();
        if let Some(smb) = r
            .paths
            .iter()
            .find(|x| x.src == "10.0.1.42" && x.dst == "10.0.1.10")
        {
            assert_eq!(
                smb.bytes,
                minute_conv(&p, "10.0.1.42", "10.0.1.10"),
                "{from}"
            );
        }
        // Same with a filter (conversation rollups only).
        let mut pf = p.clone();
        pf.port = Some(445);
        let g = graph(&c, f.dir.path(), &pf, &f.nets, 1000).unwrap();
        let e = g
            .edges
            .iter()
            .find(|e| e.src == "10.0.1.42" && e.dst == "10.0.1.10");
        assert_eq!(
            e.map_or(0, |e| e.bytes),
            minute_conv(&p, "10.0.1.42", "10.0.1.10"),
            "{from}"
        );
    }
}

#[test]
fn parse_range_relative_and_limits() {
    let now = now();
    let (from, to) = parse_range("-24h", None, now).unwrap();
    assert_eq!(to, now);
    assert_eq!(to - from, Duration::hours(24));
    for (s, d) in [
        ("-15m", Duration::minutes(15)),
        ("-1h", Duration::hours(1)),
        ("-7d", Duration::days(7)),
        ("-30d", Duration::days(30)),
        ("-365d", Duration::days(365)),
    ] {
        let (from, to) = parse_range(s, None, now).unwrap();
        assert_eq!(to - from, d, "{s}");
    }
    let (from, to) = parse_range(
        "2026-12-01T00:00:00Z",
        Some("2026-12-02T00:00:00+01:00"),
        now,
    )
    .unwrap();
    assert_eq!(from, Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap());
    assert_eq!(to, Utc.with_ymd_and_hms(2026, 12, 1, 23, 0, 0).unwrap());
    let (_, to) = parse_range("-2h", Some("-1h"), now).unwrap();
    assert_eq!(to, now - Duration::hours(1));
    assert!(parse_range("-400d", None, now).is_err());
    assert!(parse_range("2025-01-01T00:00:00Z", Some("2026-02-05T00:00:00Z"), now).is_err());
    assert!(parse_range("-1h", Some("-2h"), now).is_err());
    for bad in [
        "",
        "-",
        "-0h",
        "24h",
        "-1y",
        "-h",
        "hier",
        "-99999999999999d",
    ] {
        assert!(
            matches!(parse_range(bad, None, now), Err(QueryError::Invalid(_))),
            "{bad}"
        );
    }
}

#[test]
fn grain_selection() {
    let t0 = now();
    assert_eq!(grain_for(t0 - Duration::days(2), t0), Grain::Minute);
    assert_eq!(grain_for(t0 - Duration::hours(1), t0), Grain::Minute);
    assert_eq!(grain_for(t0 - Duration::days(3), t0), Grain::Hour);
    // Live minute rollups are kept 7 days: an older start uses hours.
    let p = params_in("live", t0 - Duration::days(8), t0 - Duration::days(7));
    assert_eq!(p.grain(), Grain::Hour);
    let p = params_in("live", t0 - Duration::days(6), t0 - Duration::days(5));
    assert_eq!(p.grain(), Grain::Minute);
    // Replays keep their minute rollups whatever their age.
    assert_eq!(replay_params().grain(), Grain::Minute);
}

/// Synthetic traffic for the benches.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Profile {
    /// Every flow a random (client, server, service): almost no two flows
    /// share a rollup row (≈ 1 M `conv_1m` rows for 1 M flows).
    WorstCase,
    /// Heavily recurring pairs: 20 % of 2 000 clients make 80 % of the
    /// flows, each to its resolver, 3 favourite SaaS endpoints and one
    /// internal server, plus a 10 % long tail to 20 000 externals.
    Realistic,
}

/// (src, dst, proto, dst_port, app) of flow number `r` (a random u64).
fn bench_flow(profile: Profile, r: u64) -> (u128, u128, &'static str, u16, Option<&'static str>) {
    const SERVICES: [(&str, u16, Option<&str>); 8] = [
        ("TCP", 443, Some("tls")),
        ("TCP", 445, Some("smb")),
        ("UDP", 53, Some("dns")),
        ("TCP", 80, Some("http")),
        ("TCP", 22, Some("ssh")),
        ("UDP", 123, Some("ntp")),
        ("TCP", 3389, Some("rdp")),
        ("TCP", 8443, None),
    ];
    let ext = |x: u64| {
        parse(&format!(
            "45.{}.{}.{}",
            10 + x / 65_536,
            (x / 256) % 256,
            x % 256
        ))
    };
    match profile {
        Profile::WorstCase => {
            let src = parse(&format!("10.0.{}.{}", 2 + (r % 8), (r >> 8) % 250 + 1));
            let dst = if (r >> 16).is_multiple_of(3) {
                parse(&format!("10.0.1.{}", (r >> 20) % 200 + 1))
            } else {
                ext((r >> 20) % 20_000)
            };
            let (proto, port, app) = SERVICES[((r >> 40) % 8) as usize];
            (src, dst, proto, port, app)
        }
        Profile::Realistic => {
            let client = if !r.is_multiple_of(5) {
                (r >> 3) % 400
            } else {
                (r >> 3) % 2_000
            };
            let src = parse(&format!("10.0.{}.{}", 2 + client / 250, client % 250 + 1));
            match (r >> 24) % 20 {
                // 40 %: DNS to the client's resolver.
                0..=7 => (
                    src,
                    parse(&format!("10.0.1.{}", 53 + client % 2)),
                    "UDP",
                    53,
                    Some("dns"),
                ),
                // 30 %: HTTPS to one of 3 favourite SaaS endpoints (of 50).
                8..=13 => (
                    src,
                    ext((client * 7 + (r >> 32) % 3) % 50),
                    "TCP",
                    443,
                    Some("tls"),
                ),
                // 15 %: the client's internal server (of 20).
                14..=16 => {
                    let (proto, port, app) = [
                        ("TCP", 445, Some("smb")),
                        ("TCP", 389, Some("ldap")),
                        ("TCP", 88, Some("krb5")),
                    ][((r >> 40) % 3) as usize];
                    (
                        src,
                        parse(&format!("10.0.1.{}", 100 + client % 20)),
                        proto,
                        port,
                        app,
                    )
                }
                // 5 %: NTP to 2 public servers.
                17 => (src, ext(60 + client % 2), "UDP", 123, Some("ntp")),
                // 10 %: long tail.
                _ => (src, ext(100 + (r >> 32) % 20_000), "TCP", 443, Some("tls")),
            }
        }
    }
}

/// A store with 1 M flows (rollups, hosts and names; no raw rows) over the
/// last 24 h before [`now`], the previous day archived to Parquet.
fn bench_store(profile: Profile) -> (tempfile::TempDir, netmap_server::store::Store) {
    use std::sync::Arc;

    use netmap_server::eve::{Event, FlowEv};
    use netmap_server::rollup::Aggregator;
    use netmap_server::store::{Batch, Checkpoint, Store, StoreConfig};

    let dir = tempfile::TempDir::new().unwrap();
    let mut store = Store::open(&StoreConfig {
        data_dir: dir.path().to_path_buf(),
        memory_limit: "512MB".into(),
        threads: 2,
    })
    .unwrap();
    let nets = fixture_networks();
    let n_flows: u64 = 1_000_000;
    let start = now() - Duration::hours(24);
    let gen_t = Instant::now();
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let chunk = 100_000u64;
    for (batch_no, c0) in (0..n_flows).step_by(chunk as usize).enumerate() {
        let mut a = Aggregator::new(Arc::new(nets.clone()));
        for i in c0..c0 + chunk {
            let r = next();
            let (src, dst, proto, port, app) = bench_flow(profile, r);
            let end = start + Duration::milliseconds((i * 86_400_000 / n_flows) as i64);
            a.add(&Event::Flow(FlowEv {
                dataset: "live".into(),
                ts: end,
                ts_start: end,
                ts_end: end,
                src_ip: src,
                dst_ip: dst,
                flow_id: None,
                src_port: Some(30_000 + (r >> 48) as u16 % 30_000),
                dst_port: Some(port),
                proto: proto.into(),
                app_proto: app.map(str::to_owned),
                pkts_ts: 4,
                pkts_tc: 4,
                bytes_ts: 100 + (r >> 33) % 100_000,
                bytes_tc: 100 + (r >> 13) % 500_000,
                state: None,
                reason: None,
                alerted: false,
                community_id: None,
                src_mac: None,
                dst_mac: None,
            }));
        }
        store
            .write_batch(&Batch {
                rollups: a.drain(),
                events: Vec::new(),
                checkpoint: Checkpoint {
                    path: "/eve.json".into(),
                    inode: 1,
                    offset: batch_no as u64 + 1,
                },
            })
            .unwrap();
    }
    store.roll_over(now()).unwrap();
    let c = store.reader().unwrap();
    let rows = |t: &str| -> i64 {
        c.query_row(&format!("SELECT count(*) FROM v_{t}"), [], |r| r.get(0))
            .unwrap()
    };
    println!(
        "{profile:?}: {n_flows} flows -> {} conv_1m / {} conv_1h / {} host_1m rows in {:?}",
        rows("conv_1m"),
        rows("conv_1h"),
        rows("host_1m"),
        gen_t.elapsed()
    );
    (dir, store)
}

/// p95 of `n` runs of `f` (nearest rank), with min and median.
fn p95(
    n: usize,
    mut f: impl FnMut(),
) -> (
    std::time::Duration,
    std::time::Duration,
    std::time::Duration,
) {
    let mut times: Vec<_> = (0..n)
        .map(|_| {
            let t0 = Instant::now();
            f();
            t0.elapsed()
        })
        .collect();
    times.sort();
    let rank = (n * 95).div_ceil(100) - 1;
    (times[0], times[n / 2], times[rank])
}

/// Spec §6: dashboards over 24 h at ~1 M flows/day answer in < 300 ms p95.
/// Prints min / median / p95 of 20 runs per endpoint; asserts the graph's.
fn run_bench(profile: Profile) {
    let (dir, store) = bench_store(profile);
    let c = store.reader().unwrap();
    let nets = fixture_networks();
    let p = params();
    let d = dir.path();
    let n = 20;
    let graph_p95 = {
        let (min, med, p95) = p95(n, || {
            assert!(graph(&c, d, &p, &nets, 300).unwrap().nodes.len() <= 302);
        });
        println!("{profile:?} graph limit=300: min {min:?} median {med:?} p95 {p95:?}");
        p95
    };
    let report = |name: &str, f: &mut dyn FnMut()| {
        let (min, med, p95) = p95(n, f);
        let over = if p95 >= std::time::Duration::from_millis(300) {
            "  OVER"
        } else {
            ""
        };
        println!("{profile:?} {name}: min {min:?} median {med:?} p95 {p95:?}{over}");
    };
    report("networks", &mut || {
        networks(&c, d, &p, &nets, None).unwrap();
    });
    report("networks group=Postes", &mut || {
        networks(&c, d, &p, &nets, Some("Postes")).unwrap();
    });
    report("paths", &mut || {
        paths(&c, d, &p, 20).unwrap();
    });
    report("top_talkers", &mut || {
        top_talkers(&c, d, &p, 10).unwrap();
    });
    report("search", &mut || {
        search(&c, d, &p, "10.0.1.").unwrap();
    });
    assert!(
        graph_p95 < std::time::Duration::from_millis(300),
        "{profile:?} graph p95 {graph_p95:?}"
    );
}

/// Worst case (the scanner-like profile). Run with
/// `cargo test --release -p netmap-server --test query_dashboards -- --ignored --nocapture`.
#[test]
#[ignore]
fn graph_24h_1m_flows_under_300ms() {
    run_bench(Profile::WorstCase);
}

/// Realistic profile: recurring pairs.
#[test]
#[ignore]
fn graph_24h_realistic_under_300ms() {
    run_bench(Profile::Realistic);
}

fn parse(s: &str) -> u128 {
    netmap_server::net::parse_ip(s).unwrap()
}

/// An edge's top 3 services are ranked on their summed bytes per label: two
/// `DNS/53` rows (TCP and UDP) that are each smaller than `SSH/22` still
/// outrank it together.
#[test]
fn graph_edge_services_summed_by_label() {
    let mut f = fixture_store();
    let at = t("2026-12-09T11:30:00Z");
    let ev = |proto: &str, port: u16, app: Option<&str>, b: u64| {
        flow(
            "live",
            at,
            "10.0.1.42",
            Some(40000),
            "10.0.1.10",
            Some(port),
            proto,
            app,
            b,
            0,
        )
    };
    let events = vec![
        ev("TCP", 53, Some("dns"), 15_000_000),
        ev("UDP", 53, Some("dns"), 15_000_000),
        ev("TCP", 80, Some("http"), 20_000_000),
        ev("TCP", 22, None, 18_000_000),
    ];
    let nets = f.nets.clone();
    write(&mut f.store, &nets, events, 100);
    let g = graph(&f.conn(), f.dir.path(), &params(), &f.nets, 300).unwrap();
    let e = g
        .edges
        .iter()
        .find(|e| e.src == "10.0.1.42" && e.dst == "10.0.1.10")
        .unwrap();
    assert_eq!(e.services, vec!["SMB/445", "DNS/53", "HTTP/80"]);
}
