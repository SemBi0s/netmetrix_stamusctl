//! Host page queries (spec §5.5 `/hosts/{ip}…`) over the fixture store of
//! `common`.

mod common;

use std::collections::HashSet;

use chrono::Duration;
use common::*;
use netmap_server::query::QueryError;
use netmap_server::query::host::{
    CSV_HEADER, FlowFilter, RawOr, host_alerts, host_files, host_flows, host_flows_csv,
    host_flows_csv_capped, host_names, host_neighbours, host_peers, host_services, host_summary,
    host_timeline,
};
use netmap_types::{Dir, FlowPage, RawNotice};

/// Bytes the host sent and received over `[from, to)`, read independently
/// from the raw flows.
fn raw_bytes(f: &Fixture, host: &str, p: &netmap_server::query::Params) -> (u64, u64) {
    f.conn()
        .query_row(
            "SELECT COALESCE(SUM(CASE WHEN src_ip = ?1 THEN bytes_ts ELSE bytes_tc END), 0)::UBIGINT, \
             COALESCE(SUM(CASE WHEN src_ip = ?1 THEN bytes_tc ELSE bytes_ts END), 0)::UBIGINT \
             FROM v_flows WHERE dataset = ?2 AND (src_ip = ?1 OR dst_ip = ?1) \
             AND ts_end >= ?3 AND ts_end < ?4",
            duckdb::params![
                duckdb::types::Value::UHugeInt(ip(host)),
                p.dataset,
                us(p.from),
                us(p.to)
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

fn us(t: chrono::DateTime<chrono::Utc>) -> duckdb::types::Value {
    duckdb::types::Value::Timestamp(duckdb::types::TimeUnit::Microsecond, t.timestamp_micros())
}

#[test]
fn summary_kpis_and_rank() {
    let f = fixture_store();
    let p = params();
    let h = host_summary(&f.conn(), f.dir.path(), &p, &f.nets, ip("10.0.1.42"))
        .unwrap()
        .unwrap();
    assert_eq!(h.ip, "10.0.1.42");
    assert_eq!(h.rank, Some(2));
    assert_eq!(h.bytes_out, 10 * 4_000_000 + 200_000);
    assert_eq!(h.bytes_in, 10 * 100_000 + 800_000);
    assert_eq!((h.bytes_out, h.bytes_in), raw_bytes(&f, "10.0.1.42", &p));
    assert_eq!((h.flows_out, h.flows_in), (11, 0));
    // 10.0.1.10 (internal) and 198.51.100.7 (external).
    assert_eq!((h.peers_internal, h.peers_external), (1, 1));
    assert!(
        h.names.contains(&"poste42.corp.lan".to_string()),
        "{:?}",
        h.names
    );
    assert_eq!(h.label, "poste42.corp.lan");
    assert_eq!(h.mac.as_deref(), Some("3c:22:fb:12:34:56"));
    assert_eq!(h.network.as_deref(), Some("Serveurs"));
    assert!(h.internal);
    assert!(h.first_seen <= h.last_seen);
    // Nothing in the previous 24 h: no delta.
    assert_eq!((h.delta_out_pct, h.delta_in_pct), (None, None));

    let top = host_summary(&f.conn(), f.dir.path(), &p, &f.nets, ip("10.0.1.10"))
        .unwrap()
        .unwrap();
    assert_eq!(top.rank, Some(1));
    assert_eq!(top.bytes_out + top.bytes_in, 91_000_000);
    // Outside the top 10, an external host: no rank, no network.
    let ext = host_summary(&f.conn(), f.dir.path(), &p, &f.nets, ip("45.33.0.7"))
        .unwrap()
        .unwrap();
    assert_eq!(ext.rank, None);
    assert!(!ext.internal);
    assert_eq!(ext.network, None);
    assert_eq!((ext.peers_internal, ext.peers_external), (1, 0));
}

#[test]
fn summary_deltas_vs_previous_window() {
    let f = fixture_store();
    let p = params_in("live", t("2026-12-07T06:20:00Z"), t("2026-12-07T06:40:00Z"));
    let prev = params_in("live", t("2026-12-07T06:00:00Z"), t("2026-12-07T06:20:00Z"));
    let h = host_summary(&f.conn(), f.dir.path(), &p, &f.nets, ip(PAGER))
        .unwrap()
        .unwrap();
    let (o, i) = raw_bytes(&f, PAGER, &p);
    let (po, pi) = raw_bytes(&f, PAGER, &prev);
    assert_eq!((h.bytes_out, h.bytes_in), (o, i));
    assert!(po > 0 && pi > 0);
    let pct = |c: u64, p: u64| (c as f64 - p as f64) / p as f64 * 100.0;
    assert!((h.delta_out_pct.unwrap() - pct(o, po)).abs() < 1e-9);
    assert!((h.delta_in_pct.unwrap() - pct(i, pi)).abs() < 1e-9);
    // 210 flows end in 06:20-06:40, 240 in 06:00-06:20.
    assert!(h.delta_out_pct.unwrap() < 0.0);
    assert!(h.delta_out_pct.unwrap() > -100.0);
    // With a filter, totals come from the conversations: same numbers.
    let tcp = netmap_server::query::Params {
        proto: Some("tcp".into()),
        ..p.clone()
    };
    let ht = host_summary(&f.conn(), f.dir.path(), &tcp, &f.nets, ip(PAGER))
        .unwrap()
        .unwrap();
    assert_eq!((ht.bytes_out, ht.bytes_in), (o, i));
    assert_eq!(ht.delta_out_pct, h.delta_out_pct);
    assert_eq!((ht.flows_out, ht.flows_in), (h.flows_out, h.flows_in));
}

#[test]
fn summary_unknown_host_is_none() {
    let f = fixture_store();
    let c = f.conn();
    let d = f.dir.path();
    assert!(
        host_summary(&c, d, &params(), &f.nets, ip("10.9.9.9"))
            .unwrap()
            .is_none()
    );
    // Seen only in the replay: unknown in `live`, known in the replay.
    assert!(
        host_summary(&c, d, &params(), &f.nets, ip("10.66.66.66"))
            .unwrap()
            .is_none()
    );
    let r = host_summary(&c, d, &replay_params(), &f.nets, ip("10.66.66.66"))
        .unwrap()
        .unwrap();
    assert_eq!(r.bytes_out, 1_000_000_000_000 + 1_000);
    // A known host with no traffic in the range: zeros, not None.
    let quiet = params_in("live", now() - Duration::minutes(10), now());
    let q = host_summary(&c, d, &quiet, &f.nets, ip("10.0.1.42"))
        .unwrap()
        .unwrap();
    assert_eq!((q.bytes_out, q.bytes_in, q.rank), (0, 0, None));
}

#[test]
fn timeline_steps_and_zero_fill() {
    let f = fixture_store();
    let c = f.conn();
    let d = f.dir.path();
    let h42 = ip("10.0.1.42");
    let hour = params_in("live", now() - Duration::hours(1), now());
    let tl = host_timeline(&c, d, &hour, h42).unwrap();
    assert_eq!(tl.step_secs, 60);
    assert_eq!(tl.points.len(), 60);
    assert_eq!(tl.points[0].t, now() - Duration::hours(1));
    assert!(
        tl.points
            .windows(2)
            .all(|w| w[1].t - w[0].t == Duration::seconds(60))
    );
    // Flows of .42 in 11:00-12:00 end at 11:15 and 11:35.
    let busy: Vec<_> = tl.points.iter().filter(|p| p.bytes_out > 0).collect();
    assert_eq!(busy.len(), 2, "{busy:?}");
    assert_eq!(busy[0].t, t("2026-12-09T11:15:00Z"));
    assert_eq!(busy[0].bytes_out, 4_000_000);

    let day = host_timeline(&c, d, &params(), h42).unwrap();
    assert_eq!(day.step_secs, 300);
    assert_eq!(day.points.len(), 288);
    let out: u64 = day.points.iter().map(|p| p.bytes_out).sum();
    let inb: u64 = day.points.iter().map(|p| p.bytes_in).sum();
    assert_eq!((out, inb), raw_bytes(&f, "10.0.1.42", &params()));

    let week = params_in("live", now() - Duration::days(7), now());
    let w = host_timeline(&c, d, &week, h42).unwrap();
    assert_eq!((w.step_secs, w.points.len()), (3600, 168));
    assert_eq!(w.points.iter().map(|p| p.bytes_out).sum::<u64>(), out);
    let month = params_in("live", now() - Duration::days(30), now());
    let m = host_timeline(&c, d, &month, h42).unwrap();
    // From the UTC day holding `from` (partial) to today: 31 buckets.
    assert_eq!((m.step_secs, m.points.len()), (86_400, 31));
    assert_eq!(m.points[0].t, t("2026-11-09T00:00:00Z"));
    assert_eq!(m.points.iter().map(|p| p.bytes_out).sum::<u64>(), out);
    // Minute rollups gone (live, older than 7 days): hourly steps instead.
    let old = params_in(
        "live",
        now() - Duration::days(10),
        now() - Duration::days(10) + Duration::hours(1),
    );
    let o = host_timeline(&c, d, &old, h42).unwrap();
    assert_eq!((o.step_secs, o.points.len()), (3600, 1));
}

#[test]
fn peers_limit_applies() {
    let f = fixture_store();
    let c = f.conn();
    let d = f.dir.path();
    let p = params();
    let peers = host_peers(&c, d, &p, ip(SCANNER), 50).unwrap();
    assert_eq!(peers.len(), 50);
    assert!(peers.windows(2).all(|w| w[0].bytes >= w[1].bytes));
    assert!(
        peers
            .iter()
            .all(|x| x.dir == Dir::Out && x.services == ["SSH/22"])
    );
    assert_eq!(peers[0].bytes, 60);
    // Clamped to 1..=200.
    assert_eq!(
        host_peers(&c, d, &p, ip(SCANNER), 100_000).unwrap().len(),
        200
    );
    assert_eq!(host_peers(&c, d, &p, ip(SCANNER), 0).unwrap().len(), 1);

    let p42 = host_peers(&c, d, &p, ip("10.0.1.42"), 50).unwrap();
    assert_eq!(p42.len(), 2);
    assert_eq!(p42[0].ip, "10.0.1.10");
    assert_eq!(p42[0].label, "fileserver.corp.lan");
    assert_eq!((p42[0].bytes, p42[0].flows), (41_000_000, 10));
    assert_eq!(p42[0].services, ["SMB/445"]);
    assert_eq!(p42[1].ip, "198.51.100.7");
    // .10 sees .42 as an inbound peer; the pager host has both directions.
    let p10 = host_peers(&c, d, &p, ip("10.0.1.10"), 200).unwrap();
    assert_eq!(
        p10.iter().find(|x| x.ip == "10.0.1.42").unwrap().dir,
        Dir::In
    );
    let pp = host_peers(&c, d, &pager_params(), ip(PAGER), 10).unwrap();
    assert_eq!(pp.len(), 2);
    assert_eq!(pp[0].ip, "172.16.5.6");
    assert_eq!(pp[0].dir, Dir::Out);
    assert_eq!(pp[1].dir, Dir::In);
}

#[test]
fn neighbours_capped_and_folded() {
    let f = fixture_store();
    let c = f.conn();
    let d = f.dir.path();
    let g = host_neighbours(&c, d, &params(), &f.nets, ip(SCANNER), 30).unwrap();
    // The host, 29 peers and the external fold.
    assert_eq!(g.nodes.len(), 31, "{}", g.nodes.len());
    assert_eq!(g.nodes[0].id, SCANNER);
    let fold = g.nodes.iter().find(|n| n.id == "autres:external").unwrap();
    assert_eq!(fold.label, "Autres (externes)");
    let fe = g.edges.iter().find(|e| e.dst == "autres:external").unwrap();
    assert_eq!(fe.flows, SCANNED as u64 - 29);
    assert_eq!(fe.services, ["SSH/22"]);
    assert_eq!(g.edges.len(), 30);
    assert!(g.edges.iter().all(|e| e.src == SCANNER));
    assert_eq!(g.nodes[0].bytes, 60 * SCANNED as u64);
    // Clamped to 10..=300.
    let small = host_neighbours(&c, d, &params(), &f.nets, ip(SCANNER), 1).unwrap();
    assert_eq!(small.nodes.len(), 11);
    let big = host_neighbours(&c, d, &params(), &f.nets, ip(SCANNER), 9_999).unwrap();
    assert_eq!(big.nodes.len(), 301);
    // An alerted pair, both directions.
    let g42 = host_neighbours(&c, d, &params(), &f.nets, ip("10.0.1.42"), 30).unwrap();
    assert!(g42.nodes.iter().all(|n| !n.id.starts_with("autres:")));
    assert!(
        g42.nodes
            .iter()
            .find(|n| n.id == "10.0.1.10")
            .unwrap()
            .alerted
    );
    assert!(g42.nodes[0].alerted);
    let pg = host_neighbours(&c, d, &pager_params(), &f.nets, ip(PAGER), 30).unwrap();
    assert!(
        pg.edges
            .iter()
            .any(|e| e.dst == PAGER && e.src == "172.16.5.7")
    );
    assert!(
        pg.edges
            .iter()
            .any(|e| e.src == PAGER && e.dst == "172.16.5.6")
    );
}

#[test]
fn services_client_vs_server() {
    let f = fixture_store();
    let c = f.conn();
    let d = f.dir.path();
    let p = params();
    let s10 = host_services(&c, d, &p, ip("10.0.1.10")).unwrap();
    assert_eq!(s10.as_server[0].service, "SMB/445");
    assert_eq!(s10.as_server[0].flows, 10 + 40 + 10);
    assert!(s10.as_client.is_empty(), "{:?}", s10.as_client);
    let s42 = host_services(&c, d, &p, ip("10.0.1.42")).unwrap();
    assert!(s42.as_server.is_empty());
    let names: Vec<_> = s42.as_client.iter().map(|s| s.service.as_str()).collect();
    assert_eq!(names, ["SMB/445", "HTTPS/443"]);
    assert_eq!(s42.as_client[0].bytes, 41_000_000);
    // TCP and UDP DNS merge into one label.
    let dns = host_services(&c, d, &p, ip("10.0.1.53")).unwrap();
    let d53 = dns
        .as_server
        .iter()
        .find(|s| s.service == "DNS/53")
        .unwrap();
    assert_eq!(d53.flows, 41);
    assert_eq!(dns.as_client[0].service, "DNS/53");
}

#[test]
fn names_alerts_files() {
    let f = fixture_store();
    let c = f.conn();
    let d = f.dir.path();
    let p = params();
    let n = host_names(&c, d, &p, ip("10.0.1.42"), None)
        .unwrap()
        .unwrap_data();
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(
        (n[0].name.as_str(), n[0].source.as_str(), n[0].count),
        ("fileserver.corp.lan", "dns", 3)
    );
    assert_eq!(n[0].last, t("2026-12-09T09:12:00Z"));
    // SNI and HTTP hostnames where the host is the client.
    let n2 = host_names(&c, d, &p, ip("10.0.2.1"), None)
        .unwrap()
        .unwrap_data();
    assert!(
        n2.iter()
            .any(|x| x.name == "www.example.com" && x.source == "tls")
    );
    // Answers received count when no query was logged.
    assert!(
        n2.iter()
            .any(|x| x.name == "fileserver.corp.lan" && x.source == "dns" && x.count == 3)
    );
    let n9 = host_names(&c, d, &p, ip("10.0.2.9"), Some(1))
        .unwrap()
        .unwrap_data();
    assert_eq!(n9[0].name, "intranet.example.org");
    assert_eq!(n9[0].source, "http");
    // The server side of a TLS session did not contact the name.
    assert!(
        host_names(&c, d, &p, ip("198.51.100.7"), None)
            .unwrap()
            .unwrap_data()
            .is_empty()
    );

    let a = host_alerts(&c, d, &p, ip("10.0.1.42"), None)
        .unwrap()
        .unwrap_data();
    assert_eq!(a.len(), 1);
    assert_eq!(
        (a[0].signature_id, a[0].severity, a[0].count),
        (2_100_001, 2, 1)
    );
    assert_eq!(a[0].last, t("2026-12-09T10:00:00Z"));
    assert_eq!(
        host_alerts(&c, d, &p, ip("10.0.1.10"), None)
            .unwrap()
            .unwrap_data()
            .len(),
        1
    );
    assert!(
        host_alerts(&c, d, &p, ip("10.0.2.1"), None)
            .unwrap()
            .unwrap_data()
            .is_empty()
    );

    let fs = host_files(&c, d, &p, ip("10.0.1.10"), None)
        .unwrap()
        .unwrap_data();
    assert_eq!(fs.len(), 1);
    assert_eq!(
        (fs[0].filename.as_str(), fs[0].size),
        ("rapport.pdf", 120_000)
    );
    assert_eq!(
        (fs[0].dir.clone(), fs[0].peer.as_str()),
        (Dir::Out, "10.0.2.3")
    );
    assert_eq!(fs[0].app_proto, "smb");
    let fr = host_files(&c, d, &p, ip("10.0.2.3"), None)
        .unwrap()
        .unwrap_data();
    assert_eq!(
        (fr[0].dir.clone(), fr[0].peer.as_str()),
        (Dir::In, "10.0.1.10")
    );
}

fn page(f: &Fixture, filter: &FlowFilter, cursor: Option<&str>) -> Result<FlowPage, QueryError> {
    page_n(f, filter, cursor, 200)
}

fn page_n(
    f: &Fixture,
    filter: &FlowFilter,
    cursor: Option<&str>,
    n: usize,
) -> Result<FlowPage, QueryError> {
    host_flows(
        &f.conn(),
        f.dir.path(),
        &pager_params(),
        ip(PAGER),
        filter,
        cursor,
        n,
    )
    .map(RawOr::unwrap_data)
}

/// Every page of the pager host's flows for `filter`.
fn all_pages(f: &Fixture, filter: &FlowFilter) -> Vec<FlowPage> {
    let mut pages = vec![page(f, filter, None).unwrap()];
    while let Some(c) = pages.last().unwrap().next_cursor.clone() {
        pages.push(page(f, filter, Some(&c)).unwrap());
        assert!(pages.len() < 10);
    }
    pages
}

#[test]
fn flows_pagination_is_stable() {
    let f = fixture_store();
    let pages = all_pages(&f, &FlowFilter::default());
    let sizes: Vec<_> = pages.iter().map(|p| p.rows.len()).collect();
    assert_eq!(sizes, [200, 200, 50]);
    assert!(pages.iter().all(|p| p.total == PAGER_FLOWS as u64));
    let rows: Vec<_> = pages.into_iter().flat_map(|p| p.rows).collect();
    // No duplicates although two flows share each `ts_end`.
    let keys: HashSet<_> = rows
        .iter()
        .map(|r| {
            (
                r.ts_end,
                r.src_ip.clone(),
                r.dst_ip.clone(),
                r.bytes_ts,
                r.ts_start,
            )
        })
        .collect();
    assert_eq!(rows.len(), PAGER_FLOWS);
    assert!(
        rows.windows(2).all(|w| w[0].ts_end >= w[1].ts_end),
        "newest first"
    );
    assert_eq!(rows[0].ts_end, t("2026-12-07T06:37:20Z"));
    assert_eq!(rows[PAGER_FLOWS - 1].ts_end, t("2026-12-07T06:00:00Z"));
    // Each ts_end holds one flow of each kind or two outbound ones: the
    // 450 flows are all there exactly once.
    let outbound = rows.iter().filter(|r| r.src_ip == PAGER).count();
    assert_eq!(outbound, 300);
    assert!(keys.len() >= 225);

    let inbound = all_pages(
        &f,
        &FlowFilter {
            dir: Some(Dir::In),
            ..Default::default()
        },
    );
    assert_eq!(inbound.len(), 1);
    assert_eq!(inbound[0].total, 150);
    assert!(
        inbound[0]
            .rows
            .iter()
            .all(|r| r.dst_ip == PAGER && r.dst_port == Some(22))
    );
    let out = all_pages(
        &f,
        &FlowFilter {
            dir: Some(Dir::Out),
            ..Default::default()
        },
    );
    assert_eq!(out.iter().map(|p| p.rows.len()).sum::<usize>(), 300);
    // Peer, port and protocol filters.
    let by = |filter: FlowFilter| page(&f, &filter, None).unwrap().total;
    assert_eq!(
        by(FlowFilter {
            peer: Some(ip("172.16.5.7")),
            ..Default::default()
        }),
        150
    );
    assert_eq!(
        by(FlowFilter {
            port: Some(443),
            ..Default::default()
        }),
        300
    );
    assert_eq!(
        by(FlowFilter {
            port: Some(22),
            ..Default::default()
        }),
        150
    );
    assert_eq!(
        by(FlowFilter {
            proto: Some("tcp".into()),
            ..Default::default()
        }),
        450
    );
    assert_eq!(
        by(FlowFilter {
            proto: Some("ICMP".into()),
            ..Default::default()
        }),
        0
    );
    // ICMP also matches IPv6-ICMP.
    let icmp6 = host_flows(
        &f.conn(),
        f.dir.path(),
        &params(),
        ip("fe80::1"),
        &FlowFilter {
            proto: Some("icmp".into()),
            ..Default::default()
        },
        None,
        200,
    )
    .unwrap()
    .unwrap_data();
    assert_eq!(icmp6.total, 2);
    assert_eq!(icmp6.rows[0].src_port, None);
}

#[test]
fn flows_reject_bad_cursor_and_filters() {
    let f = fixture_store();
    for bad in ["", "abc", "!!!!", &"A".repeat(76), &"A".repeat(5000)] {
        assert!(
            matches!(
                page(&f, &FlowFilter::default(), Some(bad)),
                Err(QueryError::Invalid(_))
            ),
            "{bad:?}"
        );
    }
    let bad_proto = FlowFilter {
        proto: Some("tcp'; DROP TABLE flows; --".into()),
        ..Default::default()
    };
    assert!(matches!(
        page(&f, &bad_proto, None),
        Err(QueryError::Invalid(_))
    ));
    // A cursor from one filter used on another is still a valid position.
    let first = page(&f, &FlowFilter::default(), None).unwrap();
    let c = first.next_cursor.unwrap();
    let inb = FlowFilter {
        dir: Some(Dir::In),
        ..Default::default()
    };
    assert!(page(&f, &inb, Some(&c)).unwrap().rows.len() <= 150);
}

#[test]
fn csv_has_french_header_and_all_rows() {
    let f = fixture_store();
    let mut buf = Vec::new();
    let notice = host_flows_csv(
        &f.conn(),
        f.dir.path(),
        &pager_params(),
        ip(PAGER),
        &FlowFilter::default(),
        &mut buf,
    )
    .unwrap();
    assert_eq!(notice, None);
    let text = String::from_utf8(buf).unwrap();
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(
        lines[0],
        "Début;Fin;Source;Port src;Destination;Port dst;Proto;App;Paquets →;Paquets ←;Octets →;Octets ←;État"
    );
    assert_eq!(lines[0], CSV_HEADER);
    assert_eq!(lines.len(), 1 + PAGER_FLOWS);
    assert_eq!(
        lines[1],
        "2026-12-07T06:37:18Z;2026-12-07T06:37:20Z;172.16.5.5;50449;172.16.5.6;443;TCP;tls;1;0;100;900;closed"
    );
    assert!(lines[1..].iter().all(|l| l.split(';').count() == 13));
    // Filters apply; the cap ends with a French comment line.
    let mut buf = Vec::new();
    host_flows_csv_capped(
        &f.conn(),
        f.dir.path(),
        &pager_params(),
        ip(PAGER),
        &FlowFilter::default(),
        &mut buf,
        100,
    )
    .unwrap();
    let text = String::from_utf8(buf).unwrap();
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 1 + 100 + 1);
    assert!(
        lines[101].starts_with("# Export tronqué : 100 lignes au plus"),
        "{}",
        lines[101]
    );
    // Exactly the cap: no truncation line.
    let mut buf = Vec::new();
    host_flows_csv_capped(
        &f.conn(),
        f.dir.path(),
        &pager_params(),
        ip(PAGER),
        &FlowFilter {
            dir: Some(Dir::In),
            ..Default::default()
        },
        &mut buf,
        150,
    )
    .unwrap();
    assert_eq!(String::from_utf8(buf).unwrap().lines().count(), 151);
}

#[test]
fn beyond_raw_retention_returns_notice() {
    let f = fixture_store();
    let c = f.conn();
    let d = f.dir.path();
    let old = params_in("live", now() - Duration::days(40), now());
    let h = ip("10.0.1.42");
    let notice = RawNotice { retained_days: 30 };
    assert_eq!(
        host_names(&c, d, &old, h, None).unwrap(),
        RawOr::Notice(notice.clone())
    );
    assert_eq!(
        host_alerts(&c, d, &old, h, None).unwrap(),
        RawOr::Notice(notice.clone())
    );
    assert_eq!(
        host_files(&c, d, &old, h, None).unwrap(),
        RawOr::Notice(notice.clone())
    );
    let fl = host_flows(&c, d, &old, h, &FlowFilter::default(), None, 200).unwrap();
    assert_eq!(
        serde_json::to_string(&fl).unwrap(),
        r#"{"retained_days":30}"#
    );
    let mut buf = Vec::new();
    let csv = host_flows_csv(&c, d, &old, h, &FlowFilter::default(), &mut buf).unwrap();
    assert_eq!(csv, Some(notice));
    assert!(buf.is_empty());
    // Data serialises bare.
    let ok = host_alerts(&c, d, &params(), ip("10.0.2.1"), None).unwrap();
    assert_eq!(serde_json::to_string(&ok).unwrap(), "[]");
    // Rollup-backed cards still answer; replays keep their raw rows.
    assert!(host_summary(&c, d, &old, &f.nets, h).unwrap().is_some());
    let r = host_flows(
        &c,
        d,
        &replay_params(),
        ip("10.66.66.66"),
        &FlowFilter::default(),
        None,
        200,
    )
    .unwrap()
    .unwrap_data();
    assert_eq!(r.total, 2);
}

#[test]
fn unknown_dataset_and_invalid_range() {
    let f = fixture_store();
    let c = f.conn();
    let d = f.dir.path();
    let p = params_in("nope.pcap", now() - Duration::hours(1), now());
    assert!(matches!(
        host_summary(&c, d, &p, &f.nets, ip("10.0.1.42")),
        Err(QueryError::UnknownDataset(_))
    ));
    assert!(matches!(
        host_peers(&c, d, &p, ip("10.0.1.42"), 10),
        Err(QueryError::UnknownDataset(_))
    ));
    let rev = params_in("live", now(), now() - Duration::hours(1));
    assert!(matches!(
        host_timeline(&c, d, &rev, ip("10.0.1.42")),
        Err(QueryError::Invalid(_))
    ));
}

/// Spec §6: host page endpoints < 500 ms p95, on the worst-case bench
/// profile's busiest host (1 M flows over 24 h, raw flows included). Run
/// with `cargo test --release -p netmap-server --test query_host --
/// --ignored --nocapture`.
#[test]
#[ignore]
fn host_page_24h_under_500ms() {
    use common::bench::{Profile, bench_store, p95};
    use netmap_server::query::dashboards::top_talkers;
    for profile in [Profile::WorstCase, Profile::Realistic] {
        let (dir, store) = bench_store(profile, true);
        let c = store.reader().unwrap();
        let d = dir.path();
        let nets = fixture_networks();
        let p = params();
        let busiest = top_talkers(&c, d, &p, 1).unwrap().remove(0).ip;
        let h = ip(&busiest);
        let n = 20;
        let mut worst = std::time::Duration::ZERO;
        let mut report = |name: &str, f: &mut dyn FnMut()| {
            let (min, med, p95) = p95(n, f);
            worst = worst.max(p95);
            let over = if p95 >= std::time::Duration::from_millis(500) {
                "  OVER"
            } else {
                ""
            };
            println!("{profile:?} {busiest} {name}: min {min:?} median {med:?} p95 {p95:?}{over}");
        };
        report("summary", &mut || {
            host_summary(&c, d, &p, &nets, h).unwrap().unwrap();
        });
        report("timeline", &mut || {
            assert_eq!(host_timeline(&c, d, &p, h).unwrap().points.len(), 288);
        });
        report("peers", &mut || {
            host_peers(&c, d, &p, h, 50).unwrap();
        });
        report("flows (first page)", &mut || {
            let pg = host_flows(&c, d, &p, h, &FlowFilter::default(), None, 200)
                .unwrap()
                .unwrap_data();
            assert_eq!(pg.rows.len(), 200);
        });
        report("services", &mut || {
            host_services(&c, d, &p, h).unwrap();
        });
        report("neighbours", &mut || {
            host_neighbours(&c, d, &p, &nets, h, 30).unwrap();
        });
        report("names", &mut || {
            host_names(&c, d, &p, h, None).unwrap();
        });
        assert!(
            worst < std::time::Duration::from_millis(500),
            "{profile:?} worst p95 {worst:?}"
        );
    }
}

/// Page boundaries inside a `ts_end` tie group (two flows per `ts_end`):
/// odd page sizes put the cut between the two flows of a group.
#[test]
fn flows_pagination_ties_across_page_boundary() {
    let f = fixture_store();
    for size in [199usize, 201] {
        let mut rows = Vec::new();
        let mut cursor: Option<String> = None;
        let mut sizes = Vec::new();
        loop {
            let pg = page_n(&f, &FlowFilter::default(), cursor.as_deref(), size).unwrap();
            assert_eq!(pg.total, PAGER_FLOWS as u64);
            sizes.push(pg.rows.len());
            rows.extend(pg.rows);
            match pg.next_cursor {
                Some(c) => cursor = Some(c),
                None => break,
            }
            assert!(sizes.len() < 10);
        }
        assert_eq!(rows.len(), PAGER_FLOWS, "size {size}: {sizes:?}");
        // The cut falls inside a tie group: same ts_end on both sides.
        assert_eq!(rows[size - 1].ts_end, rows[size].ts_end, "size {size}");
        let keys: HashSet<_> = rows
            .iter()
            .map(|r| {
                (
                    r.ts_end,
                    r.src_ip.clone(),
                    r.src_port,
                    r.dst_ip.clone(),
                    r.dst_port,
                    r.bytes_ts,
                )
            })
            .collect();
        assert_eq!(keys.len(), PAGER_FLOWS, "size {size}");
    }
}

/// A crafted cursor at the edge of chrono's range must be rejected, never
/// panic (`ts_end + 1 µs` used to overflow).
#[test]
fn flows_crafted_out_of_range_cursor_is_invalid() {
    fn b64url(b: &[u8]) -> String {
        const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in b.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, x)| n | (u32::from(*x) << (16 - 8 * i)));
            for i in 0..=chunk.len() {
                out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
            }
        }
        out
    }
    let cursor = |ts_end: i64| {
        let mut b = vec![1u8];
        b.extend_from_slice(&ts_end.to_be_bytes());
        b.extend_from_slice(&1u64.to_be_bytes());
        b.extend_from_slice(&ip(PAGER).to_be_bytes());
        b.extend_from_slice(&ip("172.16.5.6").to_be_bytes());
        b.extend_from_slice(&50000i32.to_be_bytes());
        b.extend_from_slice(&443i32.to_be_bytes());
        b64url(&b)
    };
    let f = fixture_store();
    let max = chrono::DateTime::<chrono::Utc>::MAX_UTC.timestamp_micros();
    let min = chrono::DateTime::<chrono::Utc>::MIN_UTC.timestamp_micros();
    for ts in [max, min, -1, i64::MIN, i64::MAX, 253_402_300_800_000_000] {
        let r = page(&f, &FlowFilter::default(), Some(&cursor(ts)));
        assert!(matches!(r, Err(QueryError::Invalid(_))), "{ts}: {r:?}");
    }
    // A valid position still works.
    let ok = page(
        &f,
        &FlowFilter::default(),
        Some(&cursor(t("2026-12-07T06:10:00Z").timestamp_micros())),
    );
    assert!(!ok.unwrap().rows.is_empty());
}

/// Dates outside 1970..=9999 are refused before any arithmetic on them.
#[test]
fn range_outside_supported_years_is_invalid() {
    let f = fixture_store();
    let c = f.conn();
    let d = f.dir.path();
    let p = params_in("live", t("0001-01-01T00:00:00Z"), t("0001-01-02T00:00:00Z"));
    assert!(matches!(
        host_summary(&c, d, &p, &f.nets, ip("10.0.1.42")),
        Err(QueryError::Invalid(_))
    ));
    assert!(matches!(
        host_timeline(&c, d, &p, ip("10.0.1.42")),
        Err(QueryError::Invalid(_))
    ));
    assert!(matches!(
        netmap_server::query::parse_range(
            "1969-12-31T00:00:00Z",
            Some("1970-01-02T00:00:00Z"),
            now()
        ),
        Err(QueryError::Invalid(_))
    ));
}

/// A live range exactly as long as the raw retention (`-30d`, with `now`
/// read a little later) still gets its raw data: one day of grace.
#[test]
fn raw_retention_has_one_day_of_grace() {
    let f = fixture_store();
    let c = f.conn();
    let d = f.dir.path();
    let h = ip("10.0.1.42");
    let edge = params_in(
        "live",
        now() - Duration::days(30) - Duration::seconds(1),
        now(),
    );
    assert!(matches!(
        host_alerts(&c, d, &edge, h, None).unwrap(),
        RawOr::Data(_)
    ));
    let late = params_in(
        "live",
        now() - Duration::days(31) - Duration::seconds(1),
        now(),
    );
    assert!(matches!(
        host_alerts(&c, d, &late, h, None).unwrap(),
        RawOr::Notice(_)
    ));
}
