use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, TimeZone, Utc};
use evegen::{Batch, Config, Generator, parse_args};
use netmap_server::eve::{Event, parse_line};
use netmap_server::net::{Cidr, ip_to_u128};

fn cfg(flows: u64) -> Config {
    Config {
        flows_per_day: flows,
        hosts: 200,
        days: 1,
        start: Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap(),
        ..Config::default()
    }
}

fn all(c: Config) -> Vec<String> {
    Batch::new(c).collect()
}

fn parsed(lines: &[String]) -> Vec<Option<Event>> {
    lines
        .iter()
        .map(|l| parse_line(l.as_bytes(), "suricata").unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect()
}

fn flows_of(c: Config) -> Vec<netmap_server::eve::FlowEv> {
    parsed(&all(c))
        .into_iter()
        .flatten()
        .filter_map(|e| {
            if let Event::Flow(f) = e {
                Some(f)
            } else {
                None
            }
        })
        .collect()
}

#[test]
fn every_line_parses_with_the_server_parser() {
    let lines = all(cfg(20_000));
    let evs = parsed(&lines);
    let count = |f: fn(&Event) -> bool| evs.iter().flatten().filter(|e| f(e)).count() as f64;
    let flows = count(|e| matches!(e, Event::Flow(_)));
    assert_eq!(flows, 20_000.0);
    // Documented mix per flow: 0.8 DNS, 0.3 TLS, 0.05 HTTP, 0.01 fileinfo.
    let ratio = |n: f64| n / flows;
    assert!((ratio(count(|e| matches!(e, Event::Dns(_)))) - 0.8).abs() < 0.05);
    assert!((ratio(count(|e| matches!(e, Event::Tls(_)))) - 0.3).abs() < 0.03);
    assert!((ratio(count(|e| matches!(e, Event::Http(_)))) - 0.05).abs() < 0.01);
    assert!((ratio(count(|e| matches!(e, Event::File(_)))) - 0.01).abs() < 0.005);
    assert_eq!(count(|e| matches!(e, Event::Alert(_))), 20.0);
    // stats lines are valid JSON that the parser skips (Ok(None)).
    let stats = evs.iter().filter(|e| e.is_none()).count();
    assert_eq!(
        stats,
        lines.iter().filter(|l| l.contains("\"stats\"")).count()
    );
    assert!(stats > 10_000, "one stats line every 8 s: {stats}");
    // Everything lands in dataset `live` for the default sensor name.
    assert!(evs.iter().flatten().all(|e| e.dataset() == "live"));
}

#[test]
fn other_sensor_name_makes_a_replay_dataset() {
    let mut c = cfg(200);
    c.sensor = "replay1".into();
    let evs = parsed(&all(c));
    assert!(evs.iter().flatten().all(|e| e.dataset() == "replay1"));
}

#[test]
fn deterministic_with_seed() {
    let a = all(cfg(500));
    let b = all(cfg(500));
    assert_eq!(a, b);
    let mut c = cfg(500);
    c.seed = 7;
    assert_ne!(a, all(c));
}

#[test]
fn flow_count_per_day_and_timeline() {
    let mut c = cfg(1000);
    c.days = 2;
    let start = c.start;
    let flows = flows_of(c);
    assert_eq!(flows.len(), 2000);
    let in_day = |d: i64| {
        flows
            .iter()
            .filter(|f| f.ts >= start + Duration::days(d) && f.ts < start + Duration::days(d + 1))
            .count()
    };
    assert_eq!((in_day(0), in_day(1)), (1000, 1000));
    for f in &flows {
        assert!(
            f.ts_start <= f.ts_end && f.ts_end <= f.ts,
            "start <= end <= log time"
        );
    }
}

#[test]
fn some_flows_cross_midnight_utc() {
    let flows = flows_of(cfg(50_000));
    let day = |t: DateTime<Utc>| t.date_naive();
    assert!(flows.iter().any(|f| day(f.ts_start) != day(f.ts_end)));
}

#[test]
fn internal_hosts_are_homenet_and_talkers_are_zipf() {
    let homenet = Cidr::parse("10.0.0.0/8").unwrap();
    let mut by_src: HashMap<u128, u64> = HashMap::new();
    let c = cfg(30_000);
    let scanner = ip_to_u128(Generator::new(c.clone()).scanner_ip().into());
    for f in flows_of(c) {
        assert!(
            homenet.contains(f.src_ip) || homenet.contains(f.dst_ip),
            "a flow without any homenet end"
        );
        if homenet.contains(f.src_ip) && f.src_ip != scanner {
            *by_src.entry(f.src_ip).or_default() += 1;
        }
    }
    let mut counts: Vec<u64> = by_src.values().copied().collect();
    counts.sort_unstable_by(|a, b| b.cmp(a));
    let median = counts[counts.len() / 2];
    assert!(
        counts[0] > 10 * median,
        "top talker {} vs median {median}",
        counts[0]
    );
    let top10: u64 = counts.iter().take(10).sum();
    let total: u64 = counts.iter().sum();
    assert!(
        top10 as f64 > 0.35 * total as f64,
        "top-10 share {top10}/{total}"
    );
}

#[test]
fn scanner_hits_thousands_of_peers_and_ports() {
    let c = cfg(50_000);
    let scanner = ip_to_u128(Generator::new(c.clone()).scanner_ip().into());
    let (mut peers, mut ports, mut n) = (HashSet::new(), HashSet::new(), 0);
    for f in flows_of(c) {
        if f.src_ip == scanner {
            n += 1;
            peers.insert(f.dst_ip);
            ports.insert(f.dst_port);
            assert_eq!(f.state.as_deref(), Some("new"));
        }
    }
    assert!((800..1200).contains(&n), "2 % of 50 000 flows, got {n}");
    assert!(
        peers.len() > 700 && ports.len() > 700,
        "{} peers {} ports",
        peers.len(),
        ports.len()
    );
}

#[test]
fn icmp_flows_have_no_ports_and_some_flows_have_no_app_proto() {
    let flows = flows_of(cfg(5000));
    let icmp: Vec<_> = flows.iter().filter(|f| f.proto == "ICMP").collect();
    assert!(!icmp.is_empty());
    assert!(
        icmp.iter()
            .all(|f| f.src_port.is_none() && f.dst_port.is_none())
    );
    assert!(
        flows
            .iter()
            .any(|f| f.app_proto.is_none() && f.proto != "ICMP")
    );
}

#[test]
fn ipv6_peers_use_the_expanded_form_and_parse() {
    let lines = all(cfg(20_000));
    let v6: Vec<_> = lines.iter().filter(|l| l.contains("\"2a00:")).collect();
    assert!(!v6.is_empty(), "some external peers are IPv6");
    for l in v6 {
        assert!(parse_line(l.as_bytes(), "suricata").is_ok());
    }
}

#[test]
fn dns_answers_carry_one_address() {
    let mut seen = 0;
    for ev in parsed(&all(cfg(2000))).into_iter().flatten() {
        if let Event::Dns(d) = ev
            && d.dns_type.as_deref() == Some("answer")
        {
            assert_eq!(d.answers.len(), 1);
            assert_eq!(d.rcode.as_deref(), Some("NOERROR"));
            seen += 1;
        }
    }
    assert!(seen > 100);
}

#[test]
fn live_lines_are_stamped_now_and_parse() {
    let mut g = Generator::new(cfg(1000));
    let now = Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0).unwrap();
    for _ in 0..200 {
        for l in g.live_lines(now) {
            let e = parse_line(l.as_bytes(), "suricata").unwrap().unwrap();
            assert_eq!(e.ts(), now);
        }
    }
}

#[test]
fn args_parse_defaults_and_errors() {
    let now = Utc.with_ymd_and_hms(2026, 5, 10, 15, 30, 0).unwrap();
    let a = parse_args(
        [
            "--flows-per-day",
            "1000000",
            "--hosts",
            "2000",
            "--days",
            "3",
            "--out",
            "x.json",
        ]
        .map(String::from),
        now,
    )
    .unwrap();
    assert_eq!(a.cfg.flows_per_day, 1_000_000);
    assert_eq!(
        a.cfg.start,
        Utc.with_ymd_and_hms(2026, 5, 7, 0, 0, 0).unwrap()
    );
    assert!(a.rate.is_none());
    let a = parse_args(
        [
            "--out",
            "-",
            "--rate",
            "1000",
            "--start",
            "2026-01-02T00:00:00Z",
            "--seed",
            "9",
        ]
        .map(String::from),
        now,
    )
    .unwrap();
    assert_eq!((a.rate, a.cfg.seed), (Some(1000.0), 9));
    assert_eq!(
        a.cfg.start,
        Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap()
    );
    assert!(parse_args(["--hosts", "5", "--out", "x"].map(String::from), now).is_err());
    assert!(parse_args(["--bogus"].map(String::from), now).is_err());
    assert!(parse_args(Vec::<String>::new(), now).is_err());
}
