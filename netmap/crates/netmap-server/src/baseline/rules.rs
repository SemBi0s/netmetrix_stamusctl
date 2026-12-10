//! Pure detection rules (spec §5-§6): what a flow teaches the baseline, and
//! the spike / silence / learning decisions. No I/O, no clock.
//!
//! The caller filters datasets: only `live` flows are ever passed in; replays
//! never reach these functions.

use std::collections::HashMap;
use std::net::IpAddr;

use chrono::{DateTime, Duration, Utc};

use crate::eve::FlowEv;
use crate::net::{Networks, u128_to_ip};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObsKind {
    Host,
    Service,
    DstPort,
    Protocol,
    InternetOut,
    InternetIn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub host: u128,
    pub kind: ObsKind,
    pub key: String,
    pub peer: u128,
}

/// An unsuccessful flow from an internal client (feeds the scan detector).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanAttempt {
    pub host: u128,
    pub peer: u128,
    pub key: String,
}

/// TCP: handshake completed and the server sent something after its SYN-ACK
/// (`pkts_ts >= 3 && pkts_tc >= 2`); any other protocol: `pkts_tc >= 1`.
pub fn is_successful(f: &FlowEv) -> bool {
    if f.proto.eq_ignore_ascii_case("tcp") {
        f.pkts_ts >= 3 && f.pkts_tc >= 2
    } else {
        f.pkts_tc >= 1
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
/// destination the server.
pub fn observe_flow(f: &FlowEv, nets: &Networks) -> (Vec<Observation>, Option<ScanAttempt>) {
    let mut obs = Vec::new();
    let ok = is_successful(f);
    let (client, server) = (f.src_ip, f.dst_ip);
    let proto = f.proto.to_ascii_lowercase();
    let client_ok = nets.is_internal(client) && !ignored(client);
    let server_ok = nets.is_internal(server) && !ignored(server);
    let mut push = |host, kind, key: String, peer| {
        obs.push(Observation {
            host,
            kind,
            key,
            peer,
        })
    };

    if client_ok {
        push(client, ObsKind::Host, String::new(), server);
        if let Some(key) = f.dst_port.and_then(|p| port_key(&proto, p)) {
            push(client, ObsKind::DstPort, key, server);
        }
        if is_internet(server, nets) {
            push(client, ObsKind::InternetOut, String::new(), server);
        }
        if ok && let Some(key) = protocol_key(f) {
            push(client, ObsKind::Protocol, key, server);
        }
    }
    if server_ok {
        push(server, ObsKind::Host, String::new(), client);
        if ok {
            if let Some(key) = f.dst_port.and_then(|p| port_key(&proto, p)) {
                push(server, ObsKind::Service, key, client);
            }
            if is_internet(client, nets) {
                push(server, ObsKind::InternetIn, String::new(), client);
            }
            if let Some(key) = protocol_key(f) {
                push(server, ObsKind::Protocol, key, client);
            }
        }
    }

    let scan = (client_ok && !ok).then(|| ScanAttempt {
        host: client,
        peer: server,
        key: match f.dst_port {
            Some(p) => format!("{proto}/{p}"),
            None => proto.clone(),
        },
    });
    (obs, scan)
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
#[derive(Debug, Default)]
pub struct ScanWindow {
    pairs: HashMap<(u128, String), DateTime<Utc>>,
}

impl ScanWindow {
    /// Records an attempt and returns the distinct pairs seen in the last 5 min.
    pub fn push(&mut self, at: DateTime<Utc>, peer: u128, key: &str) -> usize {
        let cutoff = at - Duration::minutes(5);
        self.pairs.retain(|_, t| *t > cutoff);
        let slot = self.pairs.entry((peer, key.to_string())).or_insert(at);
        if at > *slot {
            *slot = at;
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
        let (obs, scan) = observe_flow(&flow("10.0.0.1", "10.0.0.2", "TCP", 445, 1, 0), &nets());
        assert!(!obs.iter().any(|o| o.kind == ObsKind::Service));
        assert!(has(&obs, "10.0.0.1", ObsKind::DstPort));
        let scan = scan.unwrap();
        assert_eq!(scan.host, ip("10.0.0.1"));
        assert_eq!(scan.peer, ip("10.0.0.2"));
        assert_eq!(scan.key, "tcp/445");

        let (obs, scan) = observe_flow(&flow("10.0.0.1", "10.0.0.2", "TCP", 445, 5, 4), &nets());
        assert!(has(&obs, "10.0.0.2", ObsKind::Service));
        assert!(scan.is_none());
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
    }
}
