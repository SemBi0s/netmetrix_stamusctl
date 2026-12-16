//! Pure detection rules (spec §5-§6): what a flow teaches the baseline, and
//! the spike / silence / learning decisions. No I/O, no clock.
//!
//! The caller filters datasets: only `live` flows are ever passed in; replays
//! never reach these functions.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;

use chrono::{DateTime, Duration, Utc};

use netmap_types::AlertKind;

use crate::eve::FlowEv;
use crate::net::{Networks, u128_to_ip};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ObsKind {
    Host,
    Service,
    DstPort,
    Protocol,
    InternetOut,
    InternetIn,
}

impl ObsKind {
    pub const ALL: [ObsKind; 6] = [
        ObsKind::Host,
        ObsKind::Service,
        ObsKind::DstPort,
        ObsKind::Protocol,
        ObsKind::InternetOut,
        ObsKind::InternetIn,
    ];

    /// The `baseline_seen.kind` value (host-level rows use `host`, key `''`).
    pub fn as_str(self) -> &'static str {
        match self {
            ObsKind::Host => "host",
            ObsKind::Service => "service",
            ObsKind::DstPort => "dst_port",
            ObsKind::Protocol => "protocol",
            ObsKind::InternetOut => "internet_out",
            ObsKind::InternetIn => "internet_in",
        }
    }

    pub fn parse(s: &str) -> Option<ObsKind> {
        ObsKind::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// The alert a miss of this kind raises.
    pub fn alert_kind(self) -> AlertKind {
        match self {
            ObsKind::Host => AlertKind::NewHost,
            ObsKind::Service => AlertKind::NewService,
            ObsKind::DstPort => AlertKind::NewDstPort,
            ObsKind::Protocol => AlertKind::NewProtocol,
            ObsKind::InternetOut => AlertKind::FirstInternetOut,
            ObsKind::InternetIn => AlertKind::FirstInternetIn,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub host: u128,
    pub kind: ObsKind,
    pub key: String,
    pub peer: u128,
}

/// An unsuccessful TCP flow from an internal client to a unicast peer
/// (feeds the scan detector).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanAttempt {
    pub host: u128,
    pub peer: u128,
    /// `proto/port` of the attempt, **unfiltered**: dynamic-range ports are
    /// kept, since a scan sweeps them too. Only the scan window uses it; it
    /// is never a `baseline_seen` key (those come from [`port_key`]).
    pub key: String,
}

/// TCP: handshake completed and the server sent something after its SYN-ACK
/// (`pkts_ts >= 3 && pkts_tc >= 2`); any other protocol: `pkts_tc >= 1`.
pub fn is_successful(f: &FlowEv) -> bool {
    successful(&f.proto, f.pkts_ts, f.pkts_tc)
}

fn successful(proto: &str, to_server: u64, to_client: u64) -> bool {
    if proto.eq_ignore_ascii_case("tcp") {
        to_server >= 3 && to_client >= 2
    } else {
        to_client >= 1
    }
}

/// The flow was logged server-first: its source port is a service port
/// ([`kept_src_port`](crate::query::kept_src_port)) and its destination
/// port is not. Suricata names the side of the first packet it sees the
/// source, so a connection picked up midstream (after a restart, or when
/// its handshake was missed) can start with the server's reply.
pub fn is_reversed(f: &FlowEv) -> bool {
    use crate::query::kept_src_port;
    match (f.src_port, f.dst_port) {
        (Some(s), Some(d)) => kept_src_port(s) && !kept_src_port(d),
        _ => false,
    }
}

/// `"tcp/445"`; `None` in the dynamic range (49152-65535) unless the port is
/// named (`kept_src_port`).
pub fn port_key(proto: &str, port: u16) -> Option<String> {
    if port >= 49152 && !crate::query::kept_src_port(port) {
        return None;
    }
    Some(format!("{}/{port}", proto.to_ascii_lowercase()))
}

/// Loopback and IPv6 link-local endpoints are ignored entirely.
fn ignored(ip: u128) -> bool {
    match u128_to_ip(ip) {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

fn unicast(ip: u128) -> bool {
    match u128_to_ip(ip) {
        IpAddr::V4(v) => !(v.is_multicast() || v.is_broadcast()),
        IpAddr::V6(v) => !v.is_multicast(),
    }
}

/// Not internal, and not private, loopback, link-local, multicast, broadcast
/// or unspecified.
pub fn is_internet(ip: u128, nets: &Networks) -> bool {
    if nets.is_internal(ip) {
        return false;
    }
    match u128_to_ip(ip) {
        IpAddr::V4(v) => {
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_multicast()
                || v.is_broadcast()
                || v.is_unspecified())
        }
        IpAddr::V6(v) => {
            !(v.is_unique_local()
                || v.is_loopback()
                || (v.segments()[0] & 0xffc0) == 0xfe80
                || v.is_multicast()
                || v.is_unspecified())
        }
    }
}

fn protocol_key(f: &FlowEv) -> Option<String> {
    if let Some(app) = f.app_proto.as_deref().filter(|a| !a.is_empty()) {
        return Some(app.to_ascii_lowercase());
    }
    let p = f.proto.to_ascii_lowercase();
    (!p.is_empty() && p != "tcp" && p != "udp").then_some(p)
}

/// What one flow teaches the baseline. The source is the client, the
/// destination the server, unless the flow was logged server-first
/// ([`is_reversed`]): then both sides and their packet counts are swapped.
/// Unsuccessful flows never create keys (§6.2: the scanned hosts get
/// nothing, the scanner only a `port_scan`); they feed the scan detector
/// instead, except a reversed one, which is the tail of a connection.
pub fn observe_flow(f: &FlowEv, nets: &Networks) -> (Vec<Observation>, Option<ScanAttempt>) {
    let reversed = is_reversed(f);
    let (client, server, server_port, to_server, to_client) = if reversed {
        (f.dst_ip, f.src_ip, f.src_port, f.pkts_tc, f.pkts_ts)
    } else {
        (f.src_ip, f.dst_ip, f.dst_port, f.pkts_ts, f.pkts_tc)
    };
    let proto = f.proto.to_ascii_lowercase();
    let client_ok = nets.is_internal(client) && !ignored(client);
    let server_ok = nets.is_internal(server) && !ignored(server);
    if !successful(&proto, to_server, to_client) {
        // TCP only: one-way UDP (syslog, traps, discovery) is not a scan.
        // Multicast and broadcast peers are never scan targets.
        let scan =
            (!reversed && client_ok && proto == "tcp" && unicast(server)).then(|| ScanAttempt {
                host: client,
                peer: server,
                key: match server_port {
                    Some(p) => format!("{proto}/{p}"),
                    None => proto.clone(),
                },
            });
        return (Vec::new(), scan);
    }

    let mut obs = Vec::new();
    let mut push = |host, kind, key: String, peer| {
        obs.push(Observation {
            host,
            kind,
            key,
            peer,
        })
    };
    let port = server_port.and_then(|p| port_key(&proto, p));
    let app = protocol_key(f);
    if client_ok {
        push(client, ObsKind::Host, String::new(), server);
        if let Some(key) = &port {
            push(client, ObsKind::DstPort, key.clone(), server);
        }
        if is_internet(server, nets) {
            push(client, ObsKind::InternetOut, String::new(), server);
        }
        if let Some(key) = &app {
            push(client, ObsKind::Protocol, key.clone(), server);
        }
    }
    if server_ok {
        push(server, ObsKind::Host, String::new(), client);
        if let Some(key) = port {
            push(server, ObsKind::Service, key, client);
        }
        if is_internet(client, nets) {
            push(server, ObsKind::InternetIn, String::new(), client);
        }
        if let Some(key) = app {
            push(server, ObsKind::Protocol, key, client);
        }
    }
    (obs, None)
}

/// Spike: `value > factor * max(history + neighbours)` and `value > floor`;
/// needs at least 3 same-hour history values. Returns the expected range
/// (min..max over history and neighbours).
pub fn spike(
    value: u64,
    history: &[u64],
    neighbours: &[u64],
    factor: f64,
    floor: u64,
) -> Option<(u64, u64)> {
    if history.len() < 3 {
        return None;
    }
    let all = history.iter().chain(neighbours);
    let hi = *all.clone().max()?;
    let lo = *all.min()?;
    (value > floor && value as f64 > factor * hi as f64).then_some((lo, hi))
}

/// Silence: needs at least 3 values, every one at least `min_flows`.
pub fn silence(flows: u64, history_flows: &[u64], min_flows: u64) -> bool {
    flows == 0 && history_flows.len() >= 3 && history_flows.iter().all(|&h| h >= min_flows)
}

pub fn learning_done(learned_hours: u32, min: u32) -> bool {
    learned_hours >= min
}

pub fn host_learning_done(first_seen: DateTime<Utc>, now: DateTime<Utc>, min_hours: u32) -> bool {
    now - first_seen >= Duration::hours(i64::from(min_hours))
}

/// Sliding 5-minute window of distinct (peer, key) pairs for one host.
/// Expiry is amortised O(1): attempts are queued in arrival order and the
/// queue head is dropped once it is older than the window.
#[derive(Debug, Default)]
pub struct ScanWindow {
    pairs: HashMap<(u128, String), DateTime<Utc>>,
    order: VecDeque<(DateTime<Utc>, u128, String)>,
}

impl ScanWindow {
    /// Records an attempt and returns the distinct pairs seen in the last 5 min.
    pub fn push(&mut self, at: DateTime<Utc>, peer: u128, key: &str) -> usize {
        let cutoff = at - Duration::minutes(5);
        while self.order.front().is_some_and(|(t, _, _)| *t <= cutoff) {
            let (t, p, k) = self.order.pop_front().expect("front exists");
            let pair = (p, k);
            // A later attempt of the same pair keeps it in the window.
            if self.pairs.get(&pair) == Some(&t) {
                self.pairs.remove(&pair);
            }
        }
        let pair = (peer, key.to_string());
        match self.pairs.get_mut(&pair) {
            Some(slot) if at > *slot => {
                *slot = at;
                self.order.push_back((at, peer, pair.1));
            }
            Some(_) => {}
            None => {
                self.order.push_back((at, peer, key.to_string()));
                self.pairs.insert(pair, at);
            }
        }
        self.pairs.len()
    }

    pub fn pairs(&self) -> impl Iterator<Item = &(u128, String)> {
        self.pairs.keys()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::parse_ip;
    use chrono::TimeZone;

    fn ip(s: &str) -> u128 {
        parse_ip(s).unwrap()
    }

    fn nets() -> Networks {
        Networks::parse("10.0.0.0/8", "").unwrap()
    }

    fn flow(src: &str, dst: &str, proto: &str, port: u16, ts: u64, tc: u64) -> FlowEv {
        let t = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        FlowEv {
            dataset: "live".into(),
            ts: t,
            ts_start: t,
            ts_end: t,
            src_ip: ip(src),
            dst_ip: ip(dst),
            flow_id: None,
            src_port: Some(40000),
            dst_port: Some(port),
            proto: proto.into(),
            app_proto: None,
            pkts_ts: ts,
            pkts_tc: tc,
            bytes_ts: 0,
            bytes_tc: 0,
            state: None,
            reason: None,
            alerted: false,
            community_id: None,
            src_mac: None,
            dst_mac: None,
        }
    }

    fn flow_ports(src: &str, sp: u16, dst: &str, dp: u16, ts: u64, tc: u64) -> FlowEv {
        FlowEv {
            src_port: Some(sp),
            ..flow(src, dst, "TCP", dp, ts, tc)
        }
    }

    fn has_key(o: &[Observation], host: &str, kind: ObsKind, key: &str) -> bool {
        o.iter()
            .any(|x| x.host == ip(host) && x.kind == kind && x.key == key)
    }

    #[test]
    fn reply_logged_first_is_turned_around() {
        // Picked up midstream: Suricata logged the server's reply as the
        // flow's source (internet 443 -> internal ephemeral port).
        let (obs, scan) = observe_flow(
            &flow_ports("192.0.2.80", 443, "10.0.0.1", 37232, 41, 26),
            &nets(),
        );
        assert!(scan.is_none());
        assert!(has_key(&obs, "10.0.0.1", ObsKind::DstPort, "tcp/443"));
        assert!(has(&obs, "10.0.0.1", ObsKind::InternetOut));
        assert!(!has(&obs, "10.0.0.1", ObsKind::Service));
        assert!(!has(&obs, "10.0.0.1", ObsKind::InternetIn));
    }

    #[test]
    fn reply_logged_first_uses_turned_counts() {
        // Logged 2 out, 3 back: the client sent 3 and the server 2, which
        // is successful only once turned around.
        let (obs, _) = observe_flow(
            &flow_ports("10.0.0.2", 445, "10.0.0.1", 40001, 2, 3),
            &nets(),
        );
        assert!(has_key(&obs, "10.0.0.2", ObsKind::Service, "tcp/445"));
        assert!(has_key(&obs, "10.0.0.1", ObsKind::DstPort, "tcp/445"));
        assert!(!has(&obs, "10.0.0.1", ObsKind::Service));
    }

    #[test]
    fn reply_logged_first_is_never_a_scan() {
        // The tail of a connection looks unsuccessful; it is not an attempt.
        let (obs, scan) = observe_flow(
            &flow_ports("10.0.0.2", 445, "10.0.0.1", 40001, 1, 0),
            &nets(),
        );
        assert!(obs.is_empty());
        assert!(scan.is_none());
    }

    #[test]
    fn service_to_service_keeps_its_direction() {
        let (obs, _) = observe_flow(&flow_ports("10.0.0.1", 53, "10.0.0.2", 53, 3, 2), &nets());
        assert!(has_key(&obs, "10.0.0.2", ObsKind::Service, "tcp/53"));
        assert!(!has(&obs, "10.0.0.1", ObsKind::Service));
        // A client on an ephemeral port is the normal case.
        let (obs, _) = observe_flow(
            &flow_ports("10.0.0.1", 40000, "10.0.0.2", 8080, 3, 2),
            &nets(),
        );
        assert!(has_key(&obs, "10.0.0.2", ObsKind::Service, "tcp/8080"));
    }

    fn has(o: &[Observation], host: &str, kind: ObsKind) -> bool {
        o.iter().any(|x| x.host == ip(host) && x.kind == kind)
    }

    #[test]
    fn syn_without_reply_is_not_successful() {
        assert!(!is_successful(&flow(
            "10.0.0.1", "10.0.0.2", "TCP", 80, 1, 0
        )));
        assert!(!is_successful(&flow(
            "10.0.0.1", "10.0.0.2", "TCP", 80, 3, 1
        )));
        assert!(is_successful(&flow(
            "10.0.0.1", "10.0.0.2", "TCP", 80, 3, 2
        )));
    }

    #[test]
    fn udp_with_reply_is_successful() {
        assert!(is_successful(&flow(
            "10.0.0.1", "10.0.0.2", "UDP", 53, 1, 1
        )));
        assert!(!is_successful(&flow(
            "10.0.0.1", "10.0.0.2", "UDP", 53, 1, 0
        )));
    }

    #[test]
    fn dynamic_port_not_a_key() {
        assert_eq!(port_key("tcp", 50000), None);
        assert_eq!(port_key("tcp", 8443).as_deref(), Some("tcp/8443"));
        assert_eq!(port_key("TCP", 445).as_deref(), Some("tcp/445"));
    }

    #[test]
    fn server_side_needs_success() {
        // An unsuccessful flow creates no key on either side (§6.2).
        let (obs, scan) = observe_flow(&flow("10.0.0.1", "10.0.0.2", "TCP", 445, 1, 0), &nets());
        assert!(obs.is_empty());
        let scan = scan.unwrap();
        assert_eq!(scan.host, ip("10.0.0.1"));
        assert_eq!(scan.peer, ip("10.0.0.2"));
        assert_eq!(scan.key, "tcp/445");

        let (obs, scan) = observe_flow(&flow("10.0.0.1", "10.0.0.2", "TCP", 445, 5, 4), &nets());
        assert!(has(&obs, "10.0.0.2", ObsKind::Service));
        assert!(scan.is_none());
    }

    #[test]
    fn scan_attempts_are_tcp_unicast_only() {
        let n = nets();
        // One-way UDP (syslog, SNMP traps) is not a scan attempt.
        let (_, scan) = observe_flow(&flow("10.0.0.1", "10.0.0.2", "UDP", 514, 1, 0), &n);
        assert!(scan.is_none());
        // Nor is ICMP without a reply.
        let (_, scan) = observe_flow(&flow("10.0.0.1", "10.0.0.2", "ICMP", 0, 1, 0), &n);
        assert!(scan.is_none());
        // Multicast and broadcast peers are never targets.
        for dst in ["224.0.0.251", "255.255.255.255", "ff02::1"] {
            let (_, scan) = observe_flow(&flow("10.0.0.1", dst, "TCP", 80, 1, 0), &n);
            assert!(scan.is_none(), "{dst}");
        }
        // Dynamic-range ports stay in the (unfiltered) scan key.
        let (_, scan) = observe_flow(&flow("10.0.0.1", "10.0.0.2", "TCP", 50000, 1, 0), &n);
        assert_eq!(scan.unwrap().key, "tcp/50000");
    }

    #[test]
    fn obs_kind_strings_round_trip() {
        for k in ObsKind::ALL {
            assert_eq!(ObsKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(ObsKind::Host.as_str(), "host");
    }

    #[test]
    fn internet_in_and_out() {
        let n = nets();
        let (obs, _) = observe_flow(&flow("10.0.0.1", "8.8.8.8", "UDP", 53, 1, 1), &n);
        assert!(has(&obs, "10.0.0.1", ObsKind::InternetOut));
        assert!(!obs.iter().any(|o| o.host == ip("8.8.8.8")));

        let (obs, _) = observe_flow(&flow("1.2.3.4", "10.0.0.1", "TCP", 443, 5, 4), &n);
        assert!(has(&obs, "10.0.0.1", ObsKind::InternetIn));
        assert!(has(&obs, "10.0.0.1", ObsKind::Service));
        assert!(!has(&obs, "10.0.0.1", ObsKind::InternetOut));
    }

    #[test]
    fn link_local_ignored() {
        let n = nets();
        let (obs, scan) = observe_flow(&flow("fe80::1", "10.0.0.1", "TCP", 80, 1, 0), &n);
        assert!(!obs.iter().any(|o| o.host == ip("fe80::1")));
        assert!(scan.is_none());
        let (obs, _) = observe_flow(&flow("fe80::1", "fe80::2", "UDP", 5353, 1, 1), &n);
        assert!(obs.is_empty());
    }

    #[test]
    fn loopback_ignored() {
        let n = nets();
        let (obs, scan) = observe_flow(&flow("::1", "::1", "TCP", 80, 5, 4), &n);
        assert!(obs.is_empty() && scan.is_none());
        let (obs, _) = observe_flow(&flow("127.0.0.1", "127.0.0.1", "TCP", 80, 5, 4), &n);
        assert!(obs.is_empty());
        // 169.254/16 behaves like any internal host.
        let (obs, _) = observe_flow(&flow("169.254.1.1", "10.0.0.1", "UDP", 53, 1, 1), &n);
        assert!(has(&obs, "169.254.1.1", ObsKind::Host));
    }

    #[test]
    fn protocol_observations() {
        let mut f = flow("10.0.0.1", "10.0.0.2", "TCP", 443, 5, 4);
        f.app_proto = Some("tls".into());
        let (obs, _) = observe_flow(&f, &nets());
        assert_eq!(
            obs.iter().filter(|o| o.kind == ObsKind::Protocol).count(),
            2
        );
        let (obs, _) = observe_flow(&flow("10.0.0.1", "10.0.0.2", "ICMP", 0, 1, 1), &nets());
        assert!(
            obs.iter()
                .any(|o| o.kind == ObsKind::Protocol && o.key == "icmp")
        );
    }

    #[test]
    fn replay_not_handled_here() {
        // Documented contract: the caller only passes dataset `live`.
        let mut f = flow("10.0.0.1", "10.0.0.2", "TCP", 80, 5, 4);
        f.dataset = "replay".into();
        let (obs, _) = observe_flow(&f, &nets());
        assert!(!obs.is_empty());
    }

    #[test]
    fn spike_rules() {
        assert_eq!(spike(40, &[10, 12, 11], &[], 3.0, 0), Some((10, 12)));
        assert_eq!(spike(30, &[10, 12, 11], &[], 3.0, 0), None);
        assert_eq!(spike(40, &[10, 12], &[], 3.0, 0), None);
        assert_eq!(spike(40, &[10, 12, 11], &[], 3.0, 100), None);
        // Neighbouring hours raise the reference.
        assert_eq!(spike(40, &[10, 12, 11], &[20], 3.0, 0), None);
    }

    #[test]
    fn silence_rules() {
        assert!(silence(0, &[25, 30, 22], 20));
        assert!(!silence(0, &[25, 10, 30], 20));
        assert!(!silence(0, &[25, 30], 20));
        assert!(!silence(1, &[25, 30, 22], 20));
    }

    #[test]
    fn learning_rules() {
        assert!(learning_done(72, 72));
        assert!(!learning_done(71, 72));
        let t = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        assert!(host_learning_done(t, t + Duration::hours(72), 72));
        assert!(!host_learning_done(t, t + Duration::hours(71), 72));
    }

    #[test]
    fn scan_window_counts_distinct_pairs_in_5_min() {
        let t = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let mut w = ScanWindow::default();
        let mut n = 0;
        for p in 0..24u16 {
            n = w.push(t, ip("10.0.0.2"), &format!("tcp/{p}"));
        }
        assert_eq!(n, 24);
        // Same pair again does not count twice.
        assert_eq!(w.push(t, ip("10.0.0.2"), "tcp/0"), 24);
        // 6 minutes later every old pair has expired.
        assert_eq!(w.push(t + Duration::minutes(6), ip("10.0.0.3"), "tcp/1"), 1);

        // A pair attempted again stays in the window past its first sight.
        let mut w = ScanWindow::default();
        w.push(t, ip("10.0.0.2"), "tcp/1");
        w.push(t + Duration::minutes(4), ip("10.0.0.2"), "tcp/1");
        assert_eq!(w.push(t + Duration::minutes(6), ip("10.0.0.3"), "tcp/2"), 2);
        assert_eq!(
            w.push(t + Duration::minutes(10), ip("10.0.0.3"), "tcp/2"),
            1
        );
    }
}
