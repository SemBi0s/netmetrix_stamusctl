//! `--behaviour-change-after`: the generated changes cross the server's own
//! detection rules (`baseline::rules`) and default thresholds.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Duration, DurationRound, TimeZone, Utc};
use evegen::{Actors, Batch, Config, parse_args};
use netmap_server::baseline::rules::{ObsKind, ScanWindow, is_internet, observe_flow};
use netmap_server::eve::{Event, FlowEv, parse_line};
use netmap_server::net::{Networks, ip_to_u128};

fn start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap()
}

/// 27 hours of 30 hosts at 50 000 flows a day, the change after 24 hours (a day of history
/// keeps the Zipf tail's rare keys out of the novelties).
fn profile() -> Config {
    Config {
        flows_per_day: 50_000,
        hosts: 30,
        hours: Some(27),
        start: start(),
        behaviour_change_after: Some(24),
        ..Config::default()
    }
}

fn flows_of(c: Config) -> Vec<FlowEv> {
    Batch::new(c)
        .filter_map(|l| match parse_line(l.as_bytes(), "suricata").unwrap() {
            Some(Event::Flow(f)) => Some(f),
            _ => None,
        })
        .collect()
}

fn nets() -> Networks {
    Networks::parse("10.0.0.0/8", "").unwrap()
}

fn ip(a: std::net::Ipv4Addr) -> u128 {
    ip_to_u128(a.into())
}

fn hour(t: DateTime<Utc>) -> DateTime<Utc> {
    t.duration_trunc(Duration::hours(1)).unwrap()
}

/// Flows per (host, hour) like `host_1h` (both ends, bucket = flow end).
fn flows_per_hour(
    flows: &[FlowEv],
    nets: &Networks,
) -> HashMap<u128, BTreeMap<DateTime<Utc>, u64>> {
    let mut out: HashMap<u128, BTreeMap<DateTime<Utc>, u64>> = HashMap::new();
    for f in flows {
        for h in [f.src_ip, f.dst_ip] {
            if nets.is_internal(h) {
                *out.entry(h).or_default().entry(hour(f.ts_end)).or_default() += 1;
            }
        }
    }
    out
}

#[test]
fn behaviour_change_profile_emits_expected_events() {
    let cfg = profile();
    let a = Actors::of(&cfg);
    let change = start() + Duration::hours(24);
    let flows = flows_of(cfg);
    let nets = nets();
    let d = netmap_server::baseline::settings::builtin();

    // Novelty keys per (host, kind, key), before and after the change.
    let mut before: BTreeSet<(u128, ObsKind, String)> = BTreeSet::new();
    let mut after: BTreeSet<(u128, ObsKind, String)> = BTreeSet::new();
    let mut known_hosts = BTreeSet::new();
    let mut scans: HashMap<u128, ScanWindow> = HashMap::new();
    let mut scanners_before = BTreeSet::new();
    let mut scanners_after = BTreeSet::new();
    for f in &flows {
        let (obs, scan) = observe_flow(f, &nets);
        for o in obs {
            if f.ts < change {
                if o.kind == ObsKind::Host {
                    known_hosts.insert(o.host);
                }
                before.insert((o.host, o.kind, o.key));
            } else {
                after.insert((o.host, o.kind, o.key));
            }
        }
        if let Some(s) = scan {
            let n = scans.entry(s.host).or_default().push(f.ts, s.peer, &s.key);
            if n >= d.scan_min_ports as usize {
                if f.ts < change {
                    scanners_before.insert(s.host);
                } else {
                    scanners_after.insert(s.host);
                }
            }
        }
    }

    // What the server would alert on: novelties of the actors' hosts (other
    // hosts' rare keys are Zipf noise), a new host's other keys being
    // covered by its own learning.
    let actors = [a.newcomer, a.printer, a.service_host, a.service_client].map(ip);
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (host, kind, _key) in after.difference(&before) {
        let new_host = !known_hosts.contains(host);
        if !actors.contains(host) || (new_host && *kind != ObsKind::Host) {
            continue;
        }
        let name = match kind {
            ObsKind::Host => "new_host",
            ObsKind::Service => "new_service",
            ObsKind::DstPort => "new_dst_port",
            ObsKind::Protocol => "new_protocol",
            ObsKind::InternetOut => "first_internet_out",
            ObsKind::InternetIn => "first_internet_in",
        };
        *counts.entry(name).or_default() += 1;
    }
    // Port scans: every host, before and after (normal traffic never scans).
    assert!(
        scanners_before.is_empty(),
        "scan before the change: {scanners_before:?}"
    );
    *counts.entry("port_scan").or_default() += scanners_after.len();
    assert_eq!(scanners_after, BTreeSet::from([ip(a.scan_host)]));

    // Volume per host and hour: 24 whole hours of history, then the change.
    let per_hour = flows_per_hour(&flows, &nets);
    let hist_hours: Vec<_> = (0..24).map(|h| start() + Duration::hours(h)).collect();
    let after_hours: Vec<_> = (24..27).map(|h| start() + Duration::hours(h)).collect();
    let spike_hour = a.spike_hour.expect("a spike hour inside the timeline");
    assert_eq!(spike_hour, change);
    for (host, hours) in &per_hour {
        let v = |h: &DateTime<Utc>| hours.get(h).copied().unwrap_or(0);
        let hist: Vec<u64> = hist_hours.iter().map(v).collect();
        let max = *hist.iter().max().unwrap();
        let now = v(&spike_hour);
        if now > d.spike_floor_flows && now as f64 > d.spike_factor * max as f64 {
            *counts.entry("volume_spike").or_default() += 1;
            assert_eq!(*host, ip(a.spike), "spike of another host");
            let mean = hist.iter().sum::<u64>() as f64 / hist.len() as f64;
            assert!(now as f64 >= 8.0 * mean, "x10: {now} vs mean {mean}");
        }
        let silent = after_hours.iter().all(|h| v(h) == 0);
        if silent && hist.iter().all(|&x| x >= d.silence_min_flows) {
            *counts.entry("volume_silence").or_default() += 1;
            assert_eq!(*host, ip(a.silent), "silence of another host");
        }
    }

    let expected = BTreeMap::from([
        ("new_host", 1),
        ("new_service", 1),
        ("new_dst_port", 1),
        ("new_protocol", 2),
        ("first_internet_out", 1),
        ("first_internet_in", 1),
        ("port_scan", 1),
        ("volume_spike", 1),
        ("volume_silence", 1),
    ]);
    assert_eq!(counts, expected);

    // The printer is a regular, internal-only host before the change.
    let printer = ip(a.printer);
    assert!(known_hosts.contains(&printer));
    assert!(
        flows
            .iter()
            .filter(|f| f.ts < change && (f.src_ip == printer || f.dst_ip == printer))
            .all(|f| !is_internet(f.src_ip, &nets) && !is_internet(f.dst_ip, &nets))
    );
    // The newcomer only appears after the change.
    let newcomer = ip(a.newcomer);
    assert!(
        flows
            .iter()
            .all(|f| f.ts >= change || (f.src_ip != newcomer && f.dst_ip != newcomer))
    );
}

#[test]
fn normal_tcp_flows_complete_the_handshake() {
    // Success rule (§5): TCP pkts_toserver >= 3 and pkts_toclient >= 2.
    let c = Config {
        flows_per_day: 20_000,
        hosts: 200,
        start: start(),
        ..Config::default()
    };
    let scanner = ip(evegen::Generator::new(c.clone()).scanner_ip());
    for f in flows_of(c) {
        let ok = netmap_server::baseline::rules::is_successful(&f);
        assert_eq!(ok, f.src_ip != scanner, "{f:?}");
    }
}

#[test]
fn change_after_the_end_only_adds_the_regular_printer() {
    let mut c = profile();
    c.behaviour_change_after = Some(27);
    let a = Actors::of(&c);
    assert_eq!(a.spike_hour, None);
    let flows = flows_of(c);
    let (printer, newcomer) = (ip(a.printer), ip(a.newcomer));
    let silent = ip(a.silent);
    let last = start() + Duration::hours(26);
    assert!(flows.iter().any(|f| f.dst_ip == printer));
    assert!(
        flows
            .iter()
            .any(|f| f.ts >= last && (f.src_ip == silent || f.dst_ip == silent))
    );
    assert!(
        flows
            .iter()
            .all(|f| f.src_ip != newcomer && f.dst_ip != newcomer)
    );
    assert!(flows.iter().all(|f| f.dst_port != Some(5900)));
}

#[test]
fn hours_and_behaviour_change_args() {
    let now = Utc.with_ymd_and_hms(2026, 5, 10, 15, 30, 0).unwrap();
    let a = parse_args(
        [
            "--hours",
            "6",
            "--behaviour-change-after",
            "0",
            "--out",
            "x",
        ]
        .map(String::from),
        now,
    )
    .unwrap();
    assert_eq!(a.cfg.hours, Some(6));
    assert_eq!(a.cfg.behaviour_change_after, Some(0));
    assert_eq!(a.cfg.start, now - Duration::hours(6));
    // Live mode has no timeline to change.
    assert!(
        parse_args(
            [
                "--rate",
                "10",
                "--behaviour-change-after",
                "1",
                "--out",
                "-"
            ]
            .map(String::from),
            now
        )
        .is_err()
    );
    assert!(parse_args(["--hours", "0", "--out", "x"].map(String::from), now).is_err());
}
