//! Shared fixture store for the query tests (Tasks 7, 8 and 21).
//!
//! Task 21 uses `10.0.1.53` talking from source port 53 (to `9.9.9.9` and
//! three clients) and the first-time port 4444.
//!
//! [`fixture_store`] builds a small but data-rich store through the real
//! ingestion path (`Aggregator` → `Store::write_batch`), then archives the
//! previous live day and seals the replay, so queries read **both** the hot
//! tables and Parquet parts.
//!
//! **Clock.** Everything is relative to [`NOW`] = `2026-12-09T12:00:00Z`.
//! Use `Params { now: NOW, .. }` (see [`params`]) so tests never depend on
//! the wall clock.
//!
//! **Networks** ([`fixture_networks`]): homenet
//! `10.0.0.0/8,192.168.0.0/16,172.16.0.0/12,fd00::/8`; names
//! `10.0.1.0/24=Serveurs,10.0.2.0/24=Postes`. So the groups are `Serveurs`,
//! `Postes`, `192.168.1.0/24`, `fd00::/64`, `fe80::/64` and `internet`.
//!
//! **Live dataset `live`**, today 2026-12-09 08:00–11:59 UTC (hot):
//! | src → dst | proto / port / app | bytes (ts + tc) | notes |
//! |---|---|---|---|
//! | `10.0.1.42` → `10.0.1.10` | TCP 49152→445 smb | 10 × (4 000 000 + 100 000) | path #1; one flow alerted |
//! | `10.0.2.1..=40` → `10.0.1.10` | TCP 50000+i→445 smb | 200 000 + 800 000 each | |
//! | `10.0.2.1..=20` → `198.51.100.7` | TCP →443 tls | 30 000 + 170 000 each | TLS SNI `www.example.com` |
//! | `10.0.2.4` → `198.51.100.7` | UDP 53000→443 quic | 10 000 + 20 000 | label `QUIC/443` |
//! | `10.0.1.42` → `198.51.100.7` | TCP →443 tls | 200 000 + 800 000 | |
//! | `10.0.2.1..=40` → `10.0.1.53` | UDP →53 dns | 80 + 120 each | |
//! | `10.0.2.1` → `10.0.1.53` | TCP 45000→53 dns | 5 000 + 50 000 | same `DNS/53` label as UDP |
//! | `10.0.1.53` → `9.9.9.9` | UDP 53→53 dns | 100 + 300 | well-known src port kept |
//! | `10.0.1.53` → `10.0.2.11..=13` | UDP 53→58231..=58233 dns | 100 + 40 each | resolver answering from sport 53 (09:41–09:43); kept under 200 B so `paths` over-fetch tests keep their order |
//! | `10.0.2.1..=5` → `10.0.1.5` | TCP →88 krb5, TCP →389 ldap | 2 000 + 3 000 each | domain controller |
//! | `10.0.2.5` → `10.0.1.1` | ICMP (no ports) | 3 × (98 + 98) | |
//! | `fe80::1` → `fe80::2` | IPv6-ICMP (no ports) | 2 × (64 + 64) | link-local = internal |
//! | `10.0.1.1` → `192.0.2.123` | UDP 123→123 ntp | 90 + 90 | |
//! | `10.0.2.7` → `203.0.113.50` | TCP →8443 (no app) | 20 000 + 30 000 | label `TCP/8443` |
//! | `10.0.2.7` → `203.0.113.50` | TCP 60002→4444 (no app) | 1 000 + 500 | first-time port (only today) |
//! | `10.0.2.9` → `203.0.113.80` | TCP →80 http | 5 000 + 15 000 | HTTP host `intranet.example.org` |
//! | `10.0.2.8` → `192.168.1.20` | TCP →9100 (no app) | 300 000 + 1 000 | printer, unnamed subnet |
//! | `fd00::10` → `2001:db8::5` | TCP →443 tls | 40 000 + 60 000 | IPv6 |
//! | `10.0.2.99` → 5 000 × `45.33.x.y` | TCP →22 (no app) | 60 + 0 each | scanner |
//!
//! Yesterday 2026-12-08 20:00 UTC (archived to Parquet by `roll_over`):
//! `10.0.2.1..=10` → `10.0.1.10` TCP →445 smb, 200 000 + 800 000 each.
//!
//! **Pager host** [`PAGER`] `172.16.5.5`, 2026-12-07 06:00–06:37:20 UTC
//! (archived, outside every `-24h` window): [`PAGER_FLOWS`] = 450 flows,
//! flow number `k` (0..450) ends at 06:00 + `(k / 2) × 10 s` (two flows per
//! `ts_end`, told apart by `flow_id` = 1000 + k and by their source
//! port): `k % 3 == 0` → 150 inbound `172.16.5.7:(40000 + k)` →
//! `172.16.5.5` TCP →22 (60 + 40 bytes); otherwise 300 outbound
//! `172.16.5.5:(50000 + k)` → `172.16.5.6` TCP →443 tls (100 + 900 bytes).
//! Use [`pager_params`].
//!
//! Other events: a fileinfo `rapport.pdf` (120 000 bytes, smb) from
//! `10.0.1.10` to `10.0.2.3` at 10:05; an alert `10.0.1.42` → `10.0.1.10` (sid 2_100_001,
//! severity 2) at 10:00; DNS answers `fileserver.corp.lan` → `10.0.1.10` (3×)
//! and `www.example.com` → `198.51.100.7`; ARP `10.0.1.10` =
//! `00:50:56:aa:bb:cc`, `10.0.1.42` = `3c:22:fb:12:34:56`. DNS answer
//! `poste42.corp.lan` → `10.0.1.42` at 09:06; DNS queries by `10.0.1.42` to
//! `10.0.1.53`: `fileserver.corp.lan` (2×, 09:10 and 09:11) and
//! `FileServer.corp.lan.` (09:12, same name once normalised).
//!
//! Resulting ranking over `-24h` (bytes in + out): #1 `10.0.1.10`
//! (91 000 000), #2 `10.0.1.42` (42 000 000), #3 `198.51.100.7` (5 030 000).
//!
//! **Replay dataset `capture.pcap`** (sealed to Parquet), 2025-06-01 10:00:
//! `10.66.66.66` → `10.0.1.10` TCP →445 smb (1e12 + 0) and `10.66.66.66` →
//! `198.51.100.7` TCP →443 tls (1 000 + 2 000) with SNI `replay.example.net`;
//! plus, at 2026-12-09 09:00 (inside the live window), `10.66.66.66` →
//! `10.0.1.42` TCP →445 smb (5e11 + 0). `10.66.66.66` exists only in the
//! replay.

#![allow(dead_code)]

pub mod bench;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Duration, Utc};
use netmap_server::eve::*;
use netmap_server::net::{Networks, parse_ip};
use netmap_server::query::Params;
use netmap_server::rollup::Aggregator;
use netmap_server::store::{Batch, Checkpoint, Store, StoreConfig};
use tempfile::TempDir;

pub const HOMENET: &str = "10.0.0.0/8,192.168.0.0/16,172.16.0.0/12,fd00::/8";
pub const NAMES: &str = "10.0.1.0/24=Serveurs,10.0.2.0/24=Postes";
pub const REPLAY: &str = "capture.pcap";
pub const SCANNER: &str = "10.0.2.99";
pub const SCANNED: usize = 5_000;
pub const PAGER: &str = "172.16.5.5";
pub const PAGER_FLOWS: usize = 450;

pub fn t(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().into()
}

/// The fixture's "now".
pub fn now() -> DateTime<Utc> {
    t("2026-12-09T12:00:00Z")
}

/// When the replay capture happened.
pub fn replay_time() -> DateTime<Utc> {
    t("2025-06-01T10:00:00Z")
}

pub fn ip(s: &str) -> u128 {
    parse_ip(s).unwrap()
}

pub fn fixture_networks() -> Networks {
    Networks::parse(HOMENET, NAMES).unwrap()
}

pub struct Fixture {
    /// Keeps the data dir alive.
    pub dir: TempDir,
    pub store: Store,
    pub nets: Networks,
}

impl Fixture {
    pub fn conn(&self) -> duckdb::Connection {
        self.store.reader().unwrap()
    }
}

/// Live params over `[now - 24h, now)`.
pub fn params() -> Params {
    params_in("live", now() - Duration::hours(24), now())
}

pub fn params_in(dataset: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Params {
    Params {
        dataset: dataset.into(),
        from,
        to,
        proto: None,
        port: None,
        now: now(),
        minute_days: 7,
        raw_days: 30,
    }
}

/// Live params over the pager host's day, 2026-12-07.
pub fn pager_params() -> Params {
    params_in("live", t("2026-12-07T00:00:00Z"), t("2026-12-08T00:00:00Z"))
}

/// Replay params over the capture's hour.
pub fn replay_params() -> Params {
    params_in(
        REPLAY,
        replay_time() - Duration::hours(1),
        replay_time() + Duration::hours(1),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn flow(
    ds: &str,
    end: DateTime<Utc>,
    src: &str,
    sport: Option<u16>,
    dst: &str,
    dport: Option<u16>,
    proto: &str,
    app: Option<&str>,
    b_ts: u64,
    b_tc: u64,
) -> Event {
    Event::Flow(FlowEv {
        dataset: ds.into(),
        ts: end,
        ts_start: end - Duration::seconds(2),
        ts_end: end,
        src_ip: ip(src),
        dst_ip: ip(dst),
        flow_id: Some(1),
        src_port: sport,
        dst_port: dport,
        proto: proto.into(),
        app_proto: app.map(str::to_owned),
        pkts_ts: 1 + b_ts / 1000,
        pkts_tc: b_tc / 1000,
        bytes_ts: b_ts,
        bytes_tc: b_tc,
        state: Some("closed".into()),
        reason: Some("timeout".into()),
        alerted: false,
        community_id: None,
        src_mac: None,
        dst_mac: None,
    })
}

fn dns_answer(ts: DateTime<Utc>, name: &str, addr: &str) -> Event {
    Event::Dns(DnsEv {
        dataset: "live".into(),
        ts,
        src_ip: ip("10.0.1.53"),
        dst_ip: ip("10.0.2.1"),
        flow_id: Some(2),
        dns_type: Some("answer".into()),
        rrname: name.into(),
        rrtype: Some("A".into()),
        rcode: Some("NOERROR".into()),
        answers: vec![addr.into()],
    })
}

fn dns_query(ts: DateTime<Utc>, src: &str, name: &str) -> Event {
    Event::Dns(DnsEv {
        dataset: "live".into(),
        ts,
        src_ip: ip(src),
        dst_ip: ip("10.0.1.53"),
        flow_id: Some(7),
        dns_type: Some("query".into()),
        rrname: name.into(),
        rrtype: Some("A".into()),
        rcode: None,
        answers: Vec::new(),
    })
}

fn tls(ds: &str, ts: DateTime<Utc>, src: &str, dst: &str, sni: &str) -> Event {
    Event::Tls(TlsEv {
        dataset: ds.into(),
        ts,
        src_ip: ip(src),
        dst_ip: ip(dst),
        flow_id: Some(3),
        src_port: Some(51000),
        dst_port: Some(443),
        sni: Some(sni.into()),
        subject: None,
        issuer: None,
        version: Some("TLS 1.3".into()),
        ja3: None,
        ja3s: None,
        ja4: None,
        fingerprint: None,
    })
}

fn http(ts: DateTime<Utc>, src: &str, dst: &str, host: &str) -> Event {
    Event::Http(HttpEv {
        dataset: "live".into(),
        ts,
        src_ip: ip(src),
        dst_ip: ip(dst),
        flow_id: Some(4),
        src_port: Some(52000),
        dst_port: Some(80),
        hostname: Some(host.into()),
        url: Some("/".into()),
        method: Some("GET".into()),
        status: Some(200),
        content_type: None,
        user_agent: Some("curl/8".into()),
        length: Some(15_000),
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

fn alert(ts: DateTime<Utc>, src: &str, dst: &str) -> Event {
    Event::Alert(AlertEv {
        dataset: "live".into(),
        ts,
        src_ip: ip(src),
        dst_ip: ip(dst),
        flow_id: Some(5),
        src_port: Some(49152),
        dst_port: Some(445),
        proto: Some("TCP".into()),
        app_proto: Some("smb".into()),
        community_id: None,
        signature: "ET POLICY SMB executable transfer".into(),
        signature_id: 2_100_001,
        gid: 1,
        rev: 1,
        severity: 2,
        category: Some("Potential Corporate Privacy Violation".into()),
        action: Some("allowed".into()),
    })
}

/// Ingests `events` as one batch through the real path (aggregator, then
/// `write_batch`); `offset` is the batch checkpoint.
pub fn write(store: &mut Store, nets: &Networks, events: Vec<Event>, offset: u64) {
    let mut a = Aggregator::new(Arc::new(nets.clone()));
    for e in &events {
        a.add(e);
    }
    store
        .write_batch(&Batch {
            rollups: a.drain(),
            events,
            baseline: Default::default(),
            checkpoint: Checkpoint {
                path: "/eve.json".into(),
                inode: 1,
                offset,
            },
        })
        .unwrap();
}

/// Live events of today (hot), see the module docs.
fn live_today() -> Vec<Event> {
    let day = |hm: &str| t(&format!("2026-12-09T{hm}:00Z"));
    let at = |h: u32, m: u32| day(&format!("{h:02}:{m:02}"));
    let mut ev = Vec::new();
    let tcp = "TCP";
    let udp = "UDP";
    for i in 0..10u32 {
        ev.push(flow(
            "live",
            at(8 + i % 4, 5 * i),
            "10.0.1.42",
            Some(49152),
            "10.0.1.10",
            Some(445),
            tcp,
            Some("smb"),
            4_000_000,
            100_000,
        ));
    }
    if let Event::Flow(f) = &mut ev[5] {
        f.alerted = true;
    }
    for i in 1..=40u32 {
        let c = format!("10.0.2.{i}");
        let m = at(8 + i % 4, i);
        ev.push(flow(
            "live",
            m,
            &c,
            Some(50000 + i as u16),
            "10.0.1.10",
            Some(445),
            tcp,
            Some("smb"),
            200_000,
            800_000,
        ));
        ev.push(flow(
            "live",
            m,
            &c,
            Some(40000 + i as u16),
            "10.0.1.53",
            Some(53),
            udp,
            Some("dns"),
            80,
            120,
        ));
        if i <= 20 {
            ev.push(flow(
                "live",
                m,
                &c,
                Some(51000 + i as u16),
                "198.51.100.7",
                Some(443),
                tcp,
                Some("tls"),
                30_000,
                170_000,
            ));
            ev.push(tls("live", m, &c, "198.51.100.7", "www.example.com"));
        }
        if i <= 5 {
            for (port, app) in [(88, "krb5"), (389, "ldap")] {
                ev.push(flow(
                    "live",
                    m,
                    &c,
                    Some(52000 + i as u16),
                    "10.0.1.5",
                    Some(port),
                    tcp,
                    Some(app),
                    2_000,
                    3_000,
                ));
            }
        }
    }
    ev.push(flow(
        "live",
        at(9, 30),
        "10.0.1.42",
        Some(55555),
        "198.51.100.7",
        Some(443),
        tcp,
        Some("tls"),
        200_000,
        800_000,
    ));
    // DNS over TCP next to the UDP queries: same pair, same `DNS/53` label.
    ev.push(flow(
        "live",
        at(9, 32),
        "10.0.2.1",
        Some(45000),
        "10.0.1.53",
        Some(53),
        tcp,
        Some("dns"),
        5_000,
        50_000,
    ));
    ev.push(flow(
        "live",
        at(9, 31),
        "10.0.1.53",
        Some(53),
        "9.9.9.9",
        Some(53),
        udp,
        Some("dns"),
        100,
        300,
    ));
    // The resolver answering from source port 53 to three clients'
    // ephemeral ports (Suricata oriented these flows server-first).
    for k in 1..=3u16 {
        ev.push(flow(
            "live",
            at(9, 40 + u32::from(k)),
            "10.0.1.53",
            Some(53),
            &format!("10.0.2.{}", 10 + k),
            Some(58230 + k),
            udp,
            Some("dns"),
            100,
            40,
        ));
    }
    for m in 0..3 {
        ev.push(flow(
            "live",
            at(10, m),
            "10.0.2.5",
            None,
            "10.0.1.1",
            None,
            "ICMP",
            None,
            98,
            98,
        ));
    }
    for m in 0..2 {
        ev.push(flow(
            "live",
            at(10, 10 + m),
            "fe80::1",
            None,
            "fe80::2",
            None,
            "IPv6-ICMP",
            None,
            64,
            64,
        ));
    }
    ev.push(flow(
        "live",
        at(10, 20),
        "10.0.1.1",
        Some(123),
        "192.0.2.123",
        Some(123),
        udp,
        Some("ntp"),
        90,
        90,
    ));
    ev.push(flow(
        "live",
        at(10, 30),
        "10.0.2.7",
        Some(60001),
        "203.0.113.50",
        Some(8443),
        tcp,
        None,
        20_000,
        30_000,
    ));
    // A port seen for the first time today (Task 21 `is_new`).
    ev.push(flow(
        "live",
        at(10, 35),
        "10.0.2.7",
        Some(60002),
        "203.0.113.50",
        Some(4444),
        tcp,
        None,
        1_000,
        500,
    ));
    ev.push(flow(
        "live",
        at(10, 40),
        "10.0.2.9",
        Some(52000),
        "203.0.113.80",
        Some(80),
        tcp,
        Some("http"),
        5_000,
        15_000,
    ));
    ev.push(http(
        at(10, 40),
        "10.0.2.9",
        "203.0.113.80",
        "intranet.example.org",
    ));
    ev.push(flow(
        "live",
        at(10, 50),
        "10.0.2.8",
        Some(61000),
        "192.168.1.20",
        Some(9100),
        tcp,
        None,
        300_000,
        1_000,
    ));
    ev.push(flow(
        "live",
        at(11, 0),
        "fd00::10",
        Some(51515),
        "2001:db8::5",
        Some(443),
        tcp,
        Some("tls"),
        40_000,
        60_000,
    ));
    for i in 0..SCANNED {
        let dst = format!("45.33.{}.{}", i / 256, i % 256);
        ev.push(flow(
            "live",
            at(11, (i % 60) as u32),
            SCANNER,
            Some(44444),
            &dst,
            Some(22),
            tcp,
            None,
            60,
            0,
        ));
    }
    for k in 0..3 {
        ev.push(dns_answer(at(9, k), "fileserver.corp.lan", "10.0.1.10"));
    }
    ev.push(dns_answer(at(9, 5), "www.example.com", "198.51.100.7"));
    ev.push(dns_answer(at(9, 6), "poste42.corp.lan", "10.0.1.42"));
    ev.push(dns_query(at(9, 10), "10.0.1.42", "fileserver.corp.lan"));
    ev.push(dns_query(at(9, 11), "10.0.1.42", "fileserver.corp.lan"));
    ev.push(dns_query(at(9, 12), "10.0.1.42", "FileServer.corp.lan."));
    // QUIC (UDP/443) next to the TLS traffic to the same server.
    ev.push(flow(
        "live",
        at(10, 45),
        "10.0.2.4",
        Some(53000),
        "198.51.100.7",
        Some(443),
        udp,
        Some("quic"),
        10_000,
        20_000,
    ));
    ev.push(Event::File(FileEv {
        dataset: "live".into(),
        ts: at(10, 5),
        src_ip: ip("10.0.1.10"),
        dst_ip: ip("10.0.2.3"),
        flow_id: Some(6),
        src_port: Some(445),
        dst_port: Some(50003),
        app_proto: Some("smb".into()),
        filename: Some("rapport.pdf".into()),
        size: Some(120_000),
        magic: Some("PDF document".into()),
        md5: None,
        sha256: None,
        state: Some("CLOSED".into()),
    }));
    ev.push(arp(at(8, 0), "10.0.1.10", "00:50:56:aa:bb:cc"));
    ev.push(arp(at(8, 0), "10.0.1.42", "3c:22:fb:12:34:56"));
    ev.push(alert(at(10, 0), "10.0.1.42", "10.0.1.10"));
    ev
}

/// The pager host's 450 flows, see the module docs.
fn pager_flows() -> Vec<Event> {
    let base = t("2026-12-07T06:00:00Z");
    (0..PAGER_FLOWS)
        .map(|k| {
            let end = base + Duration::seconds(10 * (k as i64 / 2));
            let mut e = if k % 3 == 0 {
                flow(
                    "live",
                    end,
                    "172.16.5.7",
                    Some(40000 + k as u16),
                    PAGER,
                    Some(22),
                    "TCP",
                    None,
                    60,
                    40,
                )
            } else {
                flow(
                    "live",
                    end,
                    PAGER,
                    Some(50000 + k as u16),
                    "172.16.5.6",
                    Some(443),
                    "TCP",
                    Some("tls"),
                    100,
                    900,
                )
            };
            if let Event::Flow(f) = &mut e {
                f.flow_id = Some(1000 + k as u64);
            }
            e
        })
        .collect()
}

fn live_yesterday() -> Vec<Event> {
    let end = t("2026-12-08T20:00:00Z");
    (1..=10u32)
        .map(|i| {
            flow(
                "live",
                end + Duration::minutes(i as i64),
                &format!("10.0.2.{i}"),
                Some(50000),
                "10.0.1.10",
                Some(445),
                "TCP",
                Some("smb"),
                200_000,
                800_000,
            )
        })
        .collect()
}

fn replay() -> Vec<Event> {
    let at = replay_time();
    vec![
        flow(
            REPLAY,
            at,
            "10.66.66.66",
            Some(50001),
            "10.0.1.10",
            Some(445),
            "TCP",
            Some("smb"),
            1_000_000_000_000,
            0,
        ),
        flow(
            REPLAY,
            at,
            "10.66.66.66",
            Some(50002),
            "198.51.100.7",
            Some(443),
            "TCP",
            Some("tls"),
            1_000,
            2_000,
        ),
        tls(
            REPLAY,
            at,
            "10.66.66.66",
            "198.51.100.7",
            "replay.example.net",
        ),
        // A capture of today's traffic: inside the live window, other dataset.
        flow(
            REPLAY,
            t("2026-12-09T09:00:00Z"),
            "10.66.66.66",
            Some(50003),
            "10.0.1.42",
            Some(445),
            "TCP",
            Some("smb"),
            500_000_000_000,
            0,
        ),
    ]
}

/// Builds the fixture described in the module docs into `dir`.
fn build(dir: &Path) {
    let mut store = Store::open(&config(dir)).unwrap();
    let nets = fixture_networks();
    write(&mut store, &nets, live_yesterday(), 1);
    write(&mut store, &nets, pager_flows(), 4);
    write(&mut store, &nets, replay(), 2);
    // Archive 2026-12-08 (live) and seal the replay: both now read from Parquet.
    store.roll_over(now()).unwrap();
    store
        .seal_idle_replays(Utc::now() + Duration::minutes(11))
        .unwrap();
    write(&mut store, &nets, live_today(), 3);
}

fn config(dir: &Path) -> StoreConfig {
    StoreConfig {
        data_dir: dir.to_path_buf(),
        memory_limit: "256MB".into(),
        threads: 2,
    }
}

/// The fixture is built once per test binary build (in
/// `CARGO_TARGET_TMPDIR`, keyed by the binary's name and mtime) and copied
/// for every test. Safe with one process per test (nextest): each process
/// builds into its own temporary directory and renames it into place; the
/// first rename wins and the others use the winner's copy.
fn template() -> &'static Path {
    static TEMPLATE: OnceLock<PathBuf> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_stem().unwrap().to_string_lossy().into_owned();
        let built = std::fs::metadata(&exe)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let prefix = format!("fixture-{name}-");
        let dir = base.join(format!("{prefix}{built}"));
        if !dir.join(READY).exists() {
            let tmp = base.join(format!("{prefix}{built}.tmp-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(&tmp).unwrap();
            build(&tmp);
            std::fs::write(tmp.join(READY), b"").unwrap();
            if std::fs::rename(&tmp, &dir).is_err() {
                // Another process won the race.
                assert!(dir.join(READY).exists(), "{}", dir.display());
                let _ = std::fs::remove_dir_all(&tmp);
            }
        }
        // Best effort: drop the copies of older builds of this binary, and
        // the half-built `fixture-*.tmp-*` dirs of any test binary left by a
        // killed run (older than 1 h: a live build never takes that long).
        if let Ok(rd) = std::fs::read_dir(base) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                let stale_tmp = n.starts_with("fixture-")
                    && n.contains(".tmp-")
                    && e.metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|m| m.elapsed().ok())
                        .is_some_and(|age| age > std::time::Duration::from_secs(3600));
                let old_build = n.starts_with(&prefix) && !n.contains(".tmp-") && e.path() != dir;
                if stale_tmp || old_build {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        dir
    })
}

/// Marks a complete fixture template.
const READY: &str = "fixture.ready";

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_name() == READY {
            continue;
        }
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &target);
        } else {
            std::fs::copy(e.path(), &target).unwrap();
        }
    }
}

/// A fresh copy of the fixture described in the module docs (tests may
/// write to it freely).
pub fn fixture_store() -> Fixture {
    let dir = TempDir::new().unwrap();
    copy_dir(template(), dir.path());
    let store = Store::open(&config(dir.path())).unwrap();
    Fixture {
        dir,
        store,
        nets: fixture_networks(),
    }
}
