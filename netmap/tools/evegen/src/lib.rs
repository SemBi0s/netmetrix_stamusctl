//! Synthetic Suricata EVE generator.
//!
//! Pure and deterministic: the same [`Config`] (including `seed`) always yields the same lines.
//! Batch mode ([`Batch`]) walks a timeline minute by minute, `--flows-per-day` flows per day;
//! live mode ([`Generator::live_lines`]) stamps every event with the clock the caller passes.
//!
//! Per flow, on average: 0.8 DNS events (a query/answer pair for 40 % of flows), 0.3 TLS, 0.05 HTTP,
//! 0.01 fileinfo; plus `alerts_per_day` alerts per day and one `stats` line every 8 s.
//! Talkers are Zipf distributed; one internal host acts as a scanner.
//!
//! **Behaviour change** (`--behaviour-change-after <hours>`, batch mode only): the timeline also
//! holds a regular internal-only host, a printer ([`Actors::printer`]), and from `start + hours`
//! on the changes the baseline alerts must catch (spec §6), each once and at the server's default
//! thresholds (see [`Actors`]): a new internal host, a new served port (`tcp/5900`, `rfb`) on a
//! known host, the printer's first outbound Internet access and first inbound Internet connection,
//! a 30-port scan (unsuccessful TCP), one regular host at ×10 its flows for the first whole hour,
//! and another regular host silent until the end.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use chrono::{DateTime, Duration, DurationRound, TimeZone, Utc};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------------------------
// Configuration

#[derive(Debug, Clone)]
pub struct Config {
    pub flows_per_day: u64,
    pub hosts: u32,
    pub days: u32,
    /// Start of the first day (00:00 UTC recommended).
    pub start: DateTime<Utc>,
    pub seed: u64,
    pub alerts_per_day: u32,
    /// Share of flows emitted by the scanner host.
    pub scanner_share: f64,
    /// Value of the EVE `host` field. Equal to the live sensor name => dataset `live`.
    pub sensor: String,
    /// Distinct external servers.
    pub external_hosts: u32,
    /// Length of the timeline in hours; `None`: `days` days.
    pub hours: Option<u32>,
    /// Behaviour-change profile: the changes start this many hours after `start` (see the module
    /// documentation); `None`: plain traffic.
    pub behaviour_change_after: Option<u32>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            flows_per_day: 1_000_000,
            hosts: 2000,
            days: 1,
            start: Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
            seed: 42,
            alerts_per_day: 20,
            scanner_share: 0.02,
            sensor: "suricata".into(),
            external_hosts: 5000,
            hours: None,
            behaviour_change_after: None,
        }
    }
}

impl Config {
    pub fn validate(&self) -> Result<(), String> {
        if self.hosts < 30 {
            return Err("--hosts must be at least 30".into());
        }
        if self.hosts > 1_000_000 {
            return Err("--hosts must be at most 1000000".into());
        }
        if self.flows_per_day == 0 && self.days > 0 {
            return Err("--flows-per-day must be positive".into());
        }
        if !(0.0..0.5).contains(&self.scanner_share) {
            return Err("scanner share must be in [0, 0.5)".into());
        }
        if self.external_hosts == 0 {
            return Err("external hosts must be positive".into());
        }
        if self.hours == Some(0) {
            return Err("--hours must be positive".into());
        }
        Ok(())
    }

    /// Minutes of the timeline.
    pub fn total_minutes(&self) -> u64 {
        match self.hours {
            Some(h) => h as u64 * 60,
            None => self.days as u64 * MINUTES_PER_DAY,
        }
    }

    /// Start of the behaviour change, if any.
    pub fn change_at(&self) -> Option<DateTime<Utc>> {
        self.behaviour_change_after
            .map(|h| self.start + Duration::hours(h as i64))
    }
}

// ---------------------------------------------------------------------------------------------
// Behaviour-change profile

/// The hosts of the behaviour-change profile. Zipf ranks 2, 3 and 5-10 are regular talkers (at
/// 50 000 flows/day over 30 hosts rank 2 has ~180 flows/h, rank 3 ~130 as clients alone).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actors {
    /// Internal DNS server the actors use (rank 1; rank 0 also serves DNS).
    pub dns: Ipv4Addr,
    /// Silent from the change on: no flow to or from it (host-level `volume_silence`).
    pub silent: Ipv4Addr,
    /// Ten times its flows during [`Actors::spike_hour`] (`volume_spike`, over 500 flows).
    pub spike: Ipv4Addr,
    /// Serves `tcp/5900` (`rfb`) for the first time (`new_service`, `new_protocol`).
    pub service_host: Ipv4Addr,
    /// Its client (`new_dst_port`, `new_protocol`).
    pub service_client: Ipv4Addr,
    /// Sends 30 unsuccessful TCP attempts on 30 ports in 30 s (`port_scan`).
    pub scan_host: Ipv4Addr,
    pub scan_target: Ipv4Addr,
    /// Internal-only host: DNS to [`Actors::dns`] and print jobs on `tcp/9100` every 10 minutes
    /// over the whole timeline; after the change, a DNS query to 8.8.8.8 (`first_internet_out`)
    /// and a connection from [`Actors::internet_client`] (`first_internet_in`).
    pub printer: Ipv4Addr,
    /// The only clients of the printer.
    pub print_clients: [Ipv4Addr; 2],
    /// First seen after the change: a DNS query every 10 minutes (`new_host`).
    pub newcomer: Ipv4Addr,
    pub internet_client: Ipv4Addr,
    /// First whole hour from the change on, when it ends inside the timeline. Evegen traffic has
    /// no daily shape, so this hour stands for the "night hour" of the plan.
    pub spike_hour: Option<DateTime<Utc>>,
}

/// Distinct ports of the scan (above the default `scan_min_ports` of 25).
pub const SCAN_PORTS: u16 = 30;
/// Flows of the spike host during the spike hour, per flow of a normal hour.
pub const SPIKE_FACTOR: usize = 10;

impl Actors {
    pub fn of(cfg: &Config) -> Actors {
        let r = Generator::internal_ip_of;
        let spike_hour = cfg.change_at().and_then(|c| {
            let h = c.duration_trunc(Duration::hours(1)).ok()?;
            let h = if h < c { h + Duration::hours(1) } else { h };
            let end = cfg.start + Duration::minutes(cfg.total_minutes() as i64);
            (h + Duration::hours(1) <= end).then_some(h)
        });
        Actors {
            dns: r(1),
            silent: r(2),
            spike: r(3),
            service_host: r(5),
            service_client: r(6),
            scan_host: r(7),
            scan_target: r(8),
            print_clients: [r(9), r(10)],
            printer: r(cfg.hosts),
            newcomer: r(cfg.hosts + 1),
            internet_client: Ipv4Addr::new(203, 0, 113, 50),
            spike_hour,
        }
    }
}

#[derive(Debug, Clone)]
struct Profile {
    actors: Actors,
    change: DateTime<Utc>,
}

// ---------------------------------------------------------------------------------------------
// Random numbers (SplitMix64, no dependency)

#[derive(Debug, Clone)]
pub struct Rng(u64);

fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(mix(seed))
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        mix(self.0.wrapping_sub(0x9E37_79B9_7F4A_7C15))
    }
    /// Uniform in [0, 1).
    pub fn f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// Uniform in [0, n).
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }
    pub fn chance(&mut self, p: f64) -> bool {
        self.f64() < p
    }
    pub fn exp(&mut self, mean: f64) -> f64 {
        -mean * (1.0 - self.f64()).ln()
    }
    /// Pareto with minimum `min` and tail index `alpha`, capped at `cap`.
    pub fn pareto(&mut self, min: f64, alpha: f64, cap: f64) -> f64 {
        (min / (1.0 - self.f64()).powf(1.0 / alpha)).min(cap)
    }
    pub fn hex(&mut self, bytes: usize) -> String {
        (0..bytes)
            .map(|_| format!("{:02x}", self.below(256)))
            .collect()
    }
}

/// Zipf sampler over ranks `0..n` (rank 0 is the most popular).
#[derive(Debug, Clone)]
pub struct Zipf {
    cdf: Vec<f64>,
}

impl Zipf {
    pub fn new(n: usize, s: f64) -> Self {
        let mut acc = 0.0;
        let mut cdf: Vec<f64> = (0..n)
            .map(|i| {
                acc += 1.0 / ((i + 1) as f64).powf(s);
                acc
            })
            .collect();
        for v in &mut cdf {
            *v /= acc;
        }
        Zipf { cdf }
    }
    pub fn sample(&self, rng: &mut Rng) -> usize {
        let u = rng.f64();
        self.cdf.partition_point(|&c| c < u).min(self.cdf.len() - 1)
    }
}

// ---------------------------------------------------------------------------------------------
// Formatting helpers

/// Suricata timestamp: `2026-01-01T00:00:01.123456+0000`.
pub fn fmt_ts(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%S%.6f%z").to_string()
}

/// IPv4 dotted, IPv6 fully expanded like Suricata (`2a00:0001:...`).
pub fn fmt_ip(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(a) => a.to_string(),
        IpAddr::V6(a) => a
            .segments()
            .iter()
            .map(|s| format!("{s:04x}"))
            .collect::<Vec<_>>()
            .join(":"),
    }
}

fn mac_for(ip: IpAddr, external: bool) -> String {
    if external {
        return "02:00:5e:00:00:01".into(); // the gateway
    }
    let h = match ip {
        IpAddr::V4(a) => u32::from(a) as u64,
        IpAddr::V6(a) => u128::from(a) as u64,
    };
    let h = mix(h);
    format!(
        "02:00:5e:{:02x}:{:02x}:{:02x}",
        h & 255,
        (h >> 8) & 255,
        (h >> 16) & 255
    )
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn community_id(a: IpAddr, ap: u16, b: IpAddr, bp: u16, proto: u8) -> String {
    let key = format!("{a}{ap}{b}{bp}{proto}");
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for byte in key.bytes() {
        h = (h ^ byte as u64).wrapping_mul(0x1000_0000_01b3);
    }
    let mut bytes = [0u8; 20];
    for chunk in bytes.chunks_mut(8) {
        h = mix(h);
        for (i, c) in chunk.iter_mut().enumerate() {
            *c = (h >> (8 * i)) as u8;
        }
    }
    let mut out = String::from("1:");
    for tri in bytes.chunks(3) {
        let n = (tri[0] as u32) << 16
            | (*tri.get(1).unwrap_or(&0) as u32) << 8
            | *tri.get(2).unwrap_or(&0) as u32;
        let chars = [(n >> 18) & 63, (n >> 12) & 63, (n >> 6) & 63, n & 63];
        for (i, c) in chars.iter().enumerate() {
            if i <= tri.len() {
                out.push(B64[*c as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Generator

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Tls,
    Http,
    Dns,
    Ssh,
    Smb,
    Icmp,
    OtherTcp,
    OtherUdp,
    Scan,
}

/// (kind, weight). Weights sum to 1.0 once the scanner share is taken out.
const MIX: [(Kind, f64); 8] = [
    (Kind::Tls, 0.30),
    (Kind::Http, 0.05),
    (Kind::Dns, 0.40),
    (Kind::Ssh, 0.05),
    (Kind::Smb, 0.04),
    (Kind::Icmp, 0.04),
    (Kind::OtherTcp, 0.07),
    (Kind::OtherUdp, 0.05),
];

const SIGNATURES: [(&str, u64, &str, u8); 10] = [
    (
        "ET SCAN Potential SSH Scan",
        2001219,
        "Attempted Information Leak",
        2,
    ),
    (
        "ET POLICY Possible Kali Linux hostname in DHCP Request",
        2022000,
        "Potential Corporate Privacy Violation",
        3,
    ),
    (
        "ET MALWARE Cobalt Strike Beacon Observed",
        2027865,
        "A Network Trojan was detected",
        1,
    ),
    (
        "ET EXPLOIT Possible ETERNALBLUE MS17-010 Heap Spray",
        2024217,
        "A Network Trojan was detected",
        1,
    ),
    (
        "ET DNS Query to a *.top domain - Likely Hostile",
        2023883,
        "Potentially Bad Traffic",
        2,
    ),
    (
        "ET INFO Observed DNS Query to .onion proxy Domain",
        2027863,
        "Misc activity",
        3,
    ),
    (
        "ET USER_AGENTS Suspicious User-Agent (python-requests)",
        2013031,
        "Potentially Bad Traffic",
        2,
    ),
    (
        "ET POLICY Self Signed SSL Certificate",
        2013504,
        "Not Suspicious Traffic",
        3,
    ),
    (
        "ET SCAN Nmap Scripting Engine User-Agent Detected",
        2009358,
        "Web Application Attack",
        1,
    ),
    ("GPL ICMP_INFO PING *NIX", 2100366, "Misc activity", 3),
];

const SUB: [&str; 6] = ["www", "api", "cdn", "mail", "app", "login"];
const WORD: [&str; 32] = [
    "alpha", "borealis", "cumulus", "delta", "ember", "fjord", "granite", "harbor", "indigo",
    "juniper", "krypton", "lumen", "meridian", "nimbus", "onyx", "pylon", "quartz", "raven",
    "solstice", "tundra", "umbra", "vertex", "willow", "xenon", "yarrow", "zephyr", "atlas",
    "beacon", "cobalt", "dynamo", "equinox", "forge",
];
const TLD: [&str; 5] = ["com", "net", "org", "io", "fr"];
const UA: [&str; 4] = [
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Gecko/20100101 Firefox/130.0",
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/128.0",
    "curl/8.5.0",
    "python-requests/2.31.0",
];
const TLS_VERSIONS: [&str; 3] = ["TLS 1.3", "TLS 1.2", "TLS 1.3"];

pub struct Generator {
    cfg: Config,
    rng: Rng,
    internal: Zipf,
    external: Zipf,
    servers: Zipf,
    scanner: Ipv4Addr,
    profile: Option<Profile>,
}

#[derive(Clone)]
struct Flow {
    kind: Kind,
    client: IpAddr,
    server: IpAddr,
    client_ext: bool,
    server_ext: bool,
    cport: Option<u16>,
    sport: Option<u16>,
    proto: &'static str,
    app: Option<&'static str>,
    /// External server index when it has a name (DNS, SNI, HTTP host).
    name_idx: Option<u32>,
}

type Line = (DateTime<Utc>, String);

impl Generator {
    pub fn new(cfg: Config) -> Self {
        let rng = Rng::new(cfg.seed);
        let internal = Zipf::new((cfg.hosts - 1) as usize, 1.1);
        let external = Zipf::new(cfg.external_hosts as usize, 1.05);
        let servers = Zipf::new(20, 1.0);
        let scanner = Self::internal_ip_of(cfg.hosts - 1);
        let profile = cfg.change_at().map(|change| Profile {
            actors: Actors::of(&cfg),
            change,
        });
        Generator {
            cfg,
            rng,
            internal,
            external,
            servers,
            scanner,
            profile,
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// The scanner host: the last internal host.
    pub fn scanner_ip(&self) -> Ipv4Addr {
        self.scanner
    }

    /// Internal host `i`: spread over /24 networks of 100 hosts inside 10.0.0.0/8.
    pub fn internal_ip_of(i: u32) -> Ipv4Addr {
        let net = i / 100;
        Ipv4Addr::new(
            10,
            (net / 256) as u8,
            (net % 256) as u8,
            (i % 100 + 1) as u8,
        )
    }

    fn external_ip_of(&self, idx: u32) -> IpAddr {
        let h = mix(idx as u64 ^ self.cfg.seed.rotate_left(17));
        if idx.is_multiple_of(33) && idx > 0 {
            return IpAddr::V6(Ipv6Addr::new(
                0x2a00,
                (h & 0xffff) as u16,
                ((h >> 16) & 0xffff) as u16,
                0,
                0,
                0,
                0,
                ((h >> 32) & 0xffff) as u16 | 1,
            ));
        }
        let mut a = 11 + (h % 200) as u8;
        if matches!(a, 127 | 169 | 172 | 192) {
            a += 1;
        }
        IpAddr::V4(Ipv4Addr::new(
            a,
            (h >> 8) as u8,
            (h >> 16) as u8,
            1 + ((h >> 24) % 254) as u8,
        ))
    }

    pub fn domain_of(idx: u32) -> String {
        let i = idx as usize;
        format!(
            "{}.{}{}.{}",
            SUB[i % SUB.len()],
            WORD[(i / SUB.len()) % WORD.len()],
            i / (SUB.len() * WORD.len()),
            TLD[i % TLD.len()]
        )
    }

    fn pick_internal(&mut self) -> Ipv4Addr {
        Self::internal_ip_of(self.internal.sample(&mut self.rng) as u32)
    }

    fn pick_internal_server(&mut self) -> Ipv4Addr {
        Self::internal_ip_of(self.servers.sample(&mut self.rng) as u32)
    }

    fn eph(&mut self) -> u16 {
        32768 + self.rng.below(28000) as u16
    }

    fn pick_kind(&mut self) -> Kind {
        if self.rng.chance(self.cfg.scanner_share) {
            return Kind::Scan;
        }
        let mut u = self.rng.f64();
        for (k, w) in MIX {
            if u < w {
                return k;
            }
            u -= w;
        }
        Kind::Tls
    }

    fn make_flow(&mut self) -> Flow {
        let kind = self.pick_kind();
        let ext_idx = self.external.sample(&mut self.rng) as u32;
        let ext = self.external_ip_of(ext_idx);
        let client = IpAddr::V4(self.pick_internal());
        let eph = Some(self.eph());
        let mut f = Flow {
            kind,
            client,
            server: ext,
            client_ext: false,
            server_ext: true,
            cport: eph,
            sport: None,
            proto: "TCP",
            app: None,
            name_idx: None,
        };
        match kind {
            Kind::Tls => {
                f.sport = Some(if self.rng.chance(0.03) { 8443 } else { 443 });
                f.app = Some("tls");
                f.name_idx = Some(ext_idx);
            }
            Kind::Http => {
                f.sport = Some(if self.rng.chance(0.1) { 8080 } else { 80 });
                f.app = Some("http");
                f.name_idx = Some(ext_idx);
            }
            Kind::Dns => {
                f.proto = "UDP";
                f.sport = Some(53);
                f.app = Some("dns");
                f.server = if self.rng.chance(0.7) {
                    IpAddr::V4(Self::internal_ip_of(self.rng.below(2) as u32))
                } else if self.rng.chance(0.5) {
                    IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))
                } else {
                    IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))
                };
                f.server_ext = !matches!(f.server, IpAddr::V4(a) if a.octets()[0] == 10);
                f.name_idx = Some(ext_idx);
            }
            Kind::Ssh => {
                f.sport = Some(22);
                f.app = Some("ssh");
            }
            Kind::Smb => {
                f.sport = Some(445);
                f.app = Some("smb");
                f.server = IpAddr::V4(self.pick_internal_server());
                f.server_ext = false;
            }
            Kind::Icmp => {
                f.proto = "ICMP";
                f.cport = None;
                if self.rng.chance(0.5) {
                    f.server = IpAddr::V4(self.pick_internal());
                    f.server_ext = false;
                }
            }
            Kind::OtherTcp => {
                const P: [u16; 8] = [25, 143, 993, 3306, 5432, 8080, 3389, 636];
                f.sport = Some(P[self.rng.below(P.len() as u64) as usize]);
            }
            Kind::OtherUdp => {
                const P: [(u16, Option<&str>); 5] = [
                    (123, Some("ntp")),
                    (161, None),
                    (514, None),
                    (5353, None),
                    (1900, None),
                ];
                let (p, a) = P[self.rng.below(P.len() as u64) as usize];
                f.proto = "UDP";
                f.sport = Some(p);
                f.app = a;
            }
            Kind::Scan => {
                f.client = IpAddr::V4(self.scanner);
                f.server = IpAddr::V4(Ipv4Addr::new(
                    10,
                    self.rng.below(4) as u8,
                    self.rng.below(256) as u8,
                    1 + self.rng.below(254) as u8,
                ));
                f.server_ext = false;
                f.sport = Some(1 + self.rng.below(65535) as u16);
                f.name_idx = None;
            }
        }
        // A few percent of web/ssh traffic comes from outside to an internal server.
        if matches!(kind, Kind::Tls | Kind::Http | Kind::Ssh) && self.rng.chance(0.03) {
            f.client = ext;
            f.client_ext = true;
            f.server = IpAddr::V4(self.pick_internal_server());
            f.server_ext = false;
            f.name_idx = None;
        }
        f
    }

    fn base(&self, ts: DateTime<Utc>, event: &str, f: &Flow, flow_id: u64, swap: bool) -> Value {
        let (src, sp, dst, dp) = if swap {
            (f.server, f.sport, f.client, f.cport)
        } else {
            (f.client, f.cport, f.server, f.sport)
        };
        let (se, de) = if swap {
            (f.server_ext, f.client_ext)
        } else {
            (f.client_ext, f.server_ext)
        };
        let pnum = match f.proto {
            "TCP" => 6,
            "UDP" => 17,
            _ => 1,
        };
        let mut v = json!({
            "timestamp": fmt_ts(ts),
            "flow_id": flow_id,
            "in_iface": "eth0",
            "event_type": event,
            "src_ip": fmt_ip(src),
            "dest_ip": fmt_ip(dst),
            "ip_v": if src.is_ipv6() { 6 } else { 4 },
            "proto": f.proto,
            "community_id": community_id(f.client, f.cport.unwrap_or(0), f.server, f.sport.unwrap_or(0), pnum),
            "host": self.cfg.sensor,
        });
        let m = v.as_object_mut().unwrap();
        if let Some(p) = sp {
            m.insert("src_port".into(), p.into());
        }
        if let Some(p) = dp {
            m.insert("dest_port".into(), p.into());
        }
        if event != "flow" {
            m.insert("pkt_src".into(), "wire/pcap".into());
            m.insert(
                "ether".into(),
                json!({"src_mac": mac_for(src, se), "dest_mac": mac_for(dst, de)}),
            );
        }
        v
    }

    fn push(out: &mut Vec<Line>, ts: DateTime<Utc>, v: Value) {
        out.push((ts, v.to_string()));
    }

    /// Generates one flow and its side events. `log_ts` is when the flow event is logged.
    /// `compress` pins the side events to `log_ts` (live mode: keeps the measured lag honest).
    pub fn gen_flow(
        &mut self,
        log_ts: DateTime<Utc>,
        alert: bool,
        compress: bool,
        out: &mut Vec<Line>,
    ) {
        let f = self.make_flow();
        let Some(a) = self
            .profile
            .as_ref()
            .filter(|p| log_ts >= p.change)
            .map(|p| &p.actors)
        else {
            return self.emit(f, log_ts, alert, compress, out);
        };
        let silent = IpAddr::V4(a.silent);
        if f.client == silent || f.server == silent {
            return;
        }
        let in_spike = a
            .spike_hour
            .is_some_and(|h| log_ts >= h && log_ts < h + Duration::hours(1));
        let copies = if in_spike && f.client == IpAddr::V4(a.spike) {
            SPIKE_FACTOR - 1
        } else {
            0
        };
        for _ in 0..copies {
            let mut c = f.clone();
            if c.cport.is_some() {
                c.cport = Some(self.eph());
            }
            self.emit(c, log_ts, false, compress, out);
        }
        self.emit(f, log_ts, alert, compress, out);
    }

    /// The behaviour-change profile's own flows logged in the minute starting at `m_start`.
    fn scripted(&mut self, m_start: DateTime<Utc>, out: &mut Vec<Line>) {
        let Some(p) = self.profile.clone() else {
            return;
        };
        let a = &p.actors;
        let v4 = IpAddr::V4;
        let flow = |kind, client: Ipv4Addr, server: IpAddr, sport: u16| Flow {
            kind,
            client: v4(client),
            server,
            client_ext: false,
            server_ext: !matches!(server, IpAddr::V4(s) if s.octets()[0] == 10),
            cport: None,
            sport: Some(sport),
            proto: if kind == Kind::Dns { "UDP" } else { "TCP" },
            app: (kind == Kind::Dns).then_some("dns"),
            name_idx: (kind == Kind::Dns).then_some(0),
        };
        let mut run = |g: &mut Self, mut f: Flow, s: i64| {
            f.cport = Some(g.eph());
            g.emit(f, m_start + Duration::seconds(s), false, false, out);
        };
        let minute = (m_start - self.cfg.start).num_minutes();
        if minute % 10 == 0 {
            run(self, flow(Kind::Dns, a.printer, v4(a.dns), 53), 7);
            let client = a.print_clients[(minute / 10 % 2) as usize];
            run(self, flow(Kind::OtherTcp, client, v4(a.printer), 9100), 23);
        }
        if m_start < p.change {
            return;
        }
        let rel = (m_start - p.change).num_minutes();
        if rel % 10 == 1 {
            run(self, flow(Kind::Dns, a.newcomer, v4(a.dns), 53), 11);
        }
        match rel {
            2 => {
                let mut f = flow(Kind::OtherTcp, a.service_client, v4(a.service_host), 5900);
                f.app = Some("rfb");
                run(self, f, 5);
            }
            3 => run(
                self,
                flow(Kind::Dns, a.printer, v4(Ipv4Addr::new(8, 8, 8, 8)), 53),
                13,
            ),
            4 => {
                let mut f = flow(Kind::OtherTcp, a.internet_client, v4(a.printer), 9100);
                f.client_ext = true;
                run(self, f, 17);
            }
            5 => {
                for i in 0..SCAN_PORTS {
                    let f = flow(Kind::Scan, a.scan_host, v4(a.scan_target), 1001 + i);
                    run(self, f, i as i64);
                }
            }
            _ => {}
        }
    }

    /// Emits one flow and its side events (see [`Generator::gen_flow`]).
    fn emit(
        &mut self,
        f: Flow,
        log_ts: DateTime<Utc>,
        alert: bool,
        compress: bool,
        out: &mut Vec<Line>,
    ) {
        let flow_id = self.rng.next_u64() >> 12;

        let dur_s = match f.kind {
            Kind::Dns | Kind::Icmp => self.rng.exp(0.05),
            Kind::Scan => 0.0,
            _ if self.rng.chance(0.01) => 600.0 + self.rng.f64() * 3000.0,
            _ => self.rng.exp(8.0).min(600.0),
        };
        let dur = Duration::microseconds((dur_s * 1e6) as i64);
        let lag = Duration::microseconds(50_000 + self.rng.below(1_500_000) as i64);
        let end = log_ts - lag;
        let start = end - dur;
        let at = |g: &mut Self, frac_lo: f64, frac_hi: f64| {
            if compress {
                log_ts
            } else {
                let fr = frac_lo + g.rng.f64() * (frac_hi - frac_lo);
                start + Duration::microseconds((dur.num_microseconds().unwrap() as f64 * fr) as i64)
            }
        };

        // --- the flow itself
        let (bts, btc, pts, ptc, state) = match f.kind {
            Kind::Scan => (60, 0, 1, 0, "new"),
            Kind::Dns => (70, 150, 1, 1, "closed"),
            Kind::Icmp => (84, 84, 1, 1, "established"),
            _ => {
                let up = self.rng.pareto(400.0, 1.4, 5e8) as u64;
                let down = self.rng.pareto(2000.0, 1.1, 2e9) as u64;
                // TCP adds the handshake and the teardown: SYN, ACK, FIN to the server, SYN-ACK
                // and FIN to the client (a completed connection, spec §5's success rule).
                let tcp = f.proto == "TCP";
                let (hs, hc) = if tcp { (3, 2) } else { (1, 1) };
                (
                    up,
                    down,
                    up / 800 + hs,
                    down / 1200 + hc,
                    if tcp { "closed" } else { "established" },
                )
            }
        };
        let mut fl = self.base(log_ts, "flow", &f, flow_id, false);
        let m = fl.as_object_mut().unwrap();
        if let Some(a) = f.app {
            m.insert("app_proto".into(), a.into());
        }
        m.insert(
            "flow".into(),
            json!({
                "pkts_toserver": pts, "pkts_toclient": ptc,
                "bytes_toserver": bts, "bytes_toclient": btc,
                "start": fmt_ts(start), "end": fmt_ts(end),
                "age": dur.num_seconds(), "state": state, "reason": "timeout",
                "alerted": alert,
            }),
        );
        // `src_macs` belongs to the client side of the flow.
        m.insert(
            "ether".into(),
            json!({
                "src_macs": [mac_for(f.client, f.client_ext)],
                "dest_macs": [mac_for(f.server, f.server_ext)],
            }),
        );
        Self::push(out, log_ts, fl);

        // --- side events
        let name = f.name_idx.map(Self::domain_of);
        match f.kind {
            Kind::Dns => {
                // Every DNS flow emits a query/answer pair: 0.4 flows * 2 events = 0.8 DNS events per flow.
                {
                    let name = name.clone().unwrap();
                    let idx = f.name_idx.unwrap();
                    let answer_ip = self.external_ip_of(idx);
                    let rrtype = if answer_ip.is_ipv6() { "AAAA" } else { "A" };
                    let id = self.rng.below(65536);
                    let tq = at(self, 0.0, 0.0);
                    let mut q = self.base(tq, "dns", &f, flow_id, false);
                    q.as_object_mut().unwrap().insert(
                        "dns".into(),
                        json!({"version": 2, "type": "query", "id": id, "rrname": name, "rrtype": rrtype, "tx_id": 0, "opcode": 0}),
                    );
                    Self::push(out, tq, q);
                    let ta = if compress {
                        tq
                    } else {
                        tq + Duration::microseconds(1500)
                    };
                    let mut a = self.base(ta, "dns", &f, flow_id, true);
                    a.as_object_mut().unwrap().insert(
                        "dns".into(),
                        json!({"version": 2, "type": "answer", "id": id, "flags": "8180", "qr": true, "rd": true, "ra": true,
                               "opcode": 0, "rrname": name, "rrtype": rrtype, "rcode": "NOERROR",
                               "answers": [{"rrname": name, "rrtype": rrtype, "ttl": 300, "rdata": fmt_ip(answer_ip)}]}),
                    );
                    Self::push(out, ta, a);
                }
            }
            Kind::Tls => {
                let t = at(self, 0.0, 0.2);
                let sni = name.clone().unwrap_or_default();
                let mut v = self.base(t, "tls", &f, flow_id, false);
                let ver = TLS_VERSIONS[self.rng.below(3) as usize];
                let (j3, j3s, fp) = (self.rng.hex(16), self.rng.hex(16), self.rng.hex(20));
                v.as_object_mut().unwrap().insert(
                    "tls".into(),
                    json!({
                        "subject": format!("CN={sni}"),
                        "issuerdn": "C=US, O=Let's Encrypt, CN=R11",
                        "fingerprint": fp,
                        "sni": sni, "version": ver,
                        "ja3": {"hash": j3}, "ja3s": {"hash": j3s},
                        "ja4": "t13d1517h2_8daaf6152771_b0da82dd1658",
                    }),
                );
                // Inbound TLS has no name: drop an empty SNI.
                if name.is_none() {
                    v["tls"].as_object_mut().unwrap().remove("sni");
                }
                Self::push(out, t, v);
            }
            Kind::Http => {
                let t = at(self, 0.0, 0.5);
                let host = name.clone().unwrap_or_else(|| "intranet.local".into());
                let url = format!("/p/{}", self.rng.below(5000));
                let len = self.rng.pareto(200.0, 1.2, 5e7) as u64;
                let ua = UA[self.rng.below(UA.len() as u64) as usize];
                let mut v = self.base(t, "http", &f, flow_id, false);
                v.as_object_mut().unwrap().insert(
                    "http".into(),
                    json!({"hostname": host, "url": url, "http_user_agent": ua, "http_content_type": "text/html",
                           "http_method": "GET", "protocol": "HTTP/1.1", "status": 200, "length": len}),
                );
                Self::push(out, t, v);
                // 0.2 of HTTP flows carry a file: 0.05 * 0.2 = 0.01 fileinfo per flow.
                if self.rng.chance(0.2) {
                    let tf = at(self, 0.5, 1.0);
                    let (md5, sha) = (self.rng.hex(16), self.rng.hex(32));
                    let mut v = self.base(tf, "fileinfo", &f, flow_id, true);
                    let m = v.as_object_mut().unwrap();
                    m.insert("app_proto".into(), "http".into());
                    m.insert(
                        "fileinfo".into(),
                        json!({"filename": url, "magic": "HTML document, ASCII text", "gaps": false,
                               "state": "CLOSED", "md5": md5, "sha256": sha, "stored": false, "size": len, "tx_id": 0}),
                    );
                    Self::push(out, tf, v);
                }
            }
            _ => {}
        }

        if alert {
            let t = at(self, 0.1, 0.9);
            let (sig, sid, cat, sev) = SIGNATURES[self.rng.below(SIGNATURES.len() as u64) as usize];
            let mut v = self.base(t, "alert", &f, flow_id, false);
            let m = v.as_object_mut().unwrap();
            if let Some(a) = f.app {
                m.insert("app_proto".into(), a.into());
            }
            m.insert(
                "alert".into(),
                json!({"action": "allowed", "gid": 1, "signature_id": sid, "rev": 3, "signature": sig,
                       "category": cat, "severity": sev}),
            );
            Self::push(out, t, v);
        }
    }

    /// `stats` event (ignored by the server, but present in real EVE files).
    pub fn stats_line(&self, ts: DateTime<Utc>, uptime_s: i64, pkts: u64) -> String {
        json!({
            "timestamp": fmt_ts(ts), "event_type": "stats", "host": self.cfg.sensor,
            "stats": {"uptime": uptime_s, "capture": {"kernel_packets": pkts, "kernel_drops": 0}},
        })
        .to_string()
    }

    /// Live mode: one flow stamped `now`, returned in emission order.
    pub fn live_lines(&mut self, now: DateTime<Utc>) -> Vec<String> {
        let p = self.cfg.alerts_per_day as f64 / self.cfg.flows_per_day.max(1) as f64;
        let alert = self.rng.chance(p);
        let mut out = Vec::new();
        self.gen_flow(now, alert, true, &mut out);
        out.into_iter().map(|(_, l)| l).collect()
    }
}

// ---------------------------------------------------------------------------------------------
// Batch mode

/// Iterator over all lines of the configured days, near-sorted by timestamp
/// (exactly sorted inside each one-minute chunk, like a busy sensor).
pub struct Batch {
    gen_: Generator,
    minute: u64,
    total_minutes: u64,
    alert_idx: HashSet<u64>,
    buf: std::collections::VecDeque<String>,
    stats_pkts: u64,
}

const MINUTES_PER_DAY: u64 = 1440;

impl Batch {
    pub fn new(cfg: Config) -> Self {
        let total = cfg.total_minutes();
        Batch {
            gen_: Generator::new(cfg),
            minute: 0,
            total_minutes: total,
            alert_idx: HashSet::new(),
            buf: Default::default(),
            stats_pkts: 0,
        }
    }

    pub fn generator(&self) -> &Generator {
        &self.gen_
    }

    fn pick_alerts(&mut self) {
        let n = self.gen_.cfg.flows_per_day;
        let want = (self.gen_.cfg.alerts_per_day as u64).min(n);
        self.alert_idx.clear();
        while (self.alert_idx.len() as u64) < want {
            let i = self.gen_.rng.below(n);
            self.alert_idx.insert(i);
        }
    }

    /// Lines of the next minute, sorted by timestamp. `None` at the end.
    pub fn next_chunk(&mut self) -> Option<Vec<String>> {
        if self.minute >= self.total_minutes {
            return None;
        }
        let day = self.minute / MINUTES_PER_DAY;
        let mi = self.minute % MINUTES_PER_DAY;
        if mi == 0 {
            self.pick_alerts();
        }
        let n = self.gen_.cfg.flows_per_day;
        let day_start = self.gen_.cfg.start + Duration::days(day as i64);
        let (k0, k1) = (mi * n / MINUTES_PER_DAY, (mi + 1) * n / MINUTES_PER_DAY);
        let mut lines: Vec<Line> = Vec::with_capacity(((k1 - k0) * 4) as usize);
        for k in k0..k1 {
            let off_us = ((k as f64 + 0.5) / n as f64 * 86_400e6) as i64;
            let log_ts = day_start + Duration::microseconds(off_us);
            let alert = self.alert_idx.contains(&k);
            self.gen_.gen_flow(log_ts, alert, false, &mut lines);
        }
        let m_start = day_start + Duration::minutes(mi as i64);
        self.gen_.scripted(m_start, &mut lines);
        // stats every 8 s of the timeline
        let uptime0 = (self.minute * 60) as i64;
        let mut s = 0;
        while s < 60 {
            self.stats_pkts += k1 - k0;
            let ts = m_start + Duration::seconds(s);
            lines.push((ts, self.gen_.stats_line(ts, uptime0 + s, self.stats_pkts)));
            s += 8;
        }
        lines.sort_by_key(|(t, _)| *t);
        self.minute += 1;
        Some(lines.into_iter().map(|(_, l)| l).collect())
    }
}

impl Iterator for Batch {
    type Item = String;
    fn next(&mut self) -> Option<String> {
        loop {
            if let Some(l) = self.buf.pop_front() {
                return Some(l);
            }
            self.buf = self.next_chunk()?.into();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Command line

#[derive(Debug, Clone)]
pub struct Args {
    pub cfg: Config,
    pub out: String,
    pub rate: Option<f64>,
}

pub const USAGE: &str = "\
evegen: synthetic Suricata EVE NDJSON generator

USAGE: evegen --out <file|-> [options]

  --flows-per-day <n>   flows per generated day (default 1000000)
  --hosts <n>           internal hosts in 10.0.0.0/8, at least 30 (default 2000)
  --days <n>            days to generate (default 1)
  --hours <n>           hours to generate instead of days
  --start <RFC3339>     start of the timeline (default: 00:00 UTC, <days> days ago;
                        with --hours, <hours> hours ago)
  --seed <n>            RNG seed (default 42)
  --alerts-per-day <n>  alert events per day (default 20)
  --scanner-share <f>   share of flows from the scanner host (default 0.02)
  --sensor <name>       EVE `host` value (default suricata)
  --out <file|->        output file (`-` for stdout)
  --rate <lines/s>      live mode: append at this rate, timestamps = now
  --behaviour-change-after <hours>
                        batch mode: add a regular printer, then after <hours> the changes the
                        baseline alerts catch (new host, new served port, first Internet access
                        out and in, 30-port scan, x10 hour, silent host)
";

pub fn parse_args<I: IntoIterator<Item = String>>(
    args: I,
    now: DateTime<Utc>,
) -> Result<Args, String> {
    let mut cfg = Config::default();
    let mut out = None;
    let mut rate = None;
    let mut start = None;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        let num = |s: String, name: &str| {
            s.parse::<u64>()
                .map_err(|_| format!("invalid value for {name}: {s}"))
        };
        match a.as_str() {
            "--flows-per-day" => cfg.flows_per_day = num(val(&a)?, &a)?,
            "--hosts" => cfg.hosts = num(val(&a)?, &a)? as u32,
            "--days" => cfg.days = num(val(&a)?, &a)? as u32,
            "--hours" => cfg.hours = Some(num(val(&a)?, &a)? as u32),
            "--behaviour-change-after" => {
                cfg.behaviour_change_after = Some(num(val(&a)?, &a)? as u32)
            }
            "--seed" => cfg.seed = num(val(&a)?, &a)?,
            "--alerts-per-day" => cfg.alerts_per_day = num(val(&a)?, &a)? as u32,
            "--sensor" => cfg.sensor = val(&a)?,
            "--scanner-share" => {
                let s = val(&a)?;
                cfg.scanner_share = s
                    .parse()
                    .map_err(|_| format!("invalid value for {a}: {s}"))?;
            }
            "--rate" => {
                let s = val(&a)?;
                let r: f64 = s
                    .parse()
                    .map_err(|_| format!("invalid value for {a}: {s}"))?;
                if r <= 0.0 {
                    return Err("--rate must be positive".into());
                }
                rate = Some(r);
            }
            "--start" => {
                let s = val(&a)?;
                start = Some(
                    DateTime::parse_from_rfc3339(&s)
                        .map_err(|e| format!("invalid --start {s}: {e}"))?
                        .with_timezone(&Utc),
                );
            }
            "--out" => out = Some(val(&a)?),
            "-h" | "--help" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n\n{USAGE}")),
        }
    }
    cfg.start = start.unwrap_or_else(|| match cfg.hours {
        Some(h) => now - Duration::hours(h as i64),
        None => {
            let midnight = now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc();
            midnight - Duration::days(cfg.days as i64)
        }
    });
    cfg.validate()?;
    if rate.is_some() && cfg.behaviour_change_after.is_some() {
        return Err("--behaviour-change-after needs batch mode (no --rate)".into());
    }
    Ok(Args {
        cfg,
        out: out.ok_or("--out is required")?,
        rate,
    })
}
