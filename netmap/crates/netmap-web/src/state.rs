//! View state shared by every page and mirrored in the URL query. No web-sys here.
//!
//! Query keys: `d` dataset, `a` relative range (`15m|1h|24h|7d`), `ds`/`de` custom
//! range start/end (RFC 3339 UTC), `proto`, `port`, `sel`, `g` (network group
//! opened on `/reseaux`), `n` number of paths on `/chemins` (`10|20|50`), `ps=src`
//! (source-port side of `/ports`), `pd=<proto>/<port>` (port opened there), and the
//! flow-table filters of `/hotes/:ip`: `fd` direction (`out|in`), `fp` peer,
//! `fo` port, `fr` protocol (distinct from the global `proto`/`port`). Defaults
//! are omitted.

use chrono::{DateTime, Duration, SecondsFormat, Utc};

pub const LIVE: &str = "live";
/// Longest custom range accepted (spec 5.6).
pub const MAX_RANGE_DAYS: i64 = 365;

/// `true` when `from..to` is a valid custom window (ordered, at most 365 days).
pub fn custom_range_ok(from: DateTime<Utc>, to: DateTime<Utc>) -> bool {
    from <= to && to - from <= Duration::days(MAX_RANGE_DAYS)
}

/// Choices of the "Top N chemins" selector, and its default.
pub const PATHS_CHOICES: [u32; 3] = [10, 20, 50];
pub const DEFAULT_PATHS: u32 = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dur {
    M15,
    H1,
    H24,
    D7,
}

impl Dur {
    pub const ALL: [Dur; 4] = [Dur::M15, Dur::H1, Dur::H24, Dur::D7];

    pub fn key(self) -> &'static str {
        match self {
            Dur::M15 => "15m",
            Dur::H1 => "1h",
            Dur::H24 => "24h",
            Dur::D7 => "7d",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Dur::M15 => "15 min",
            Dur::H1 => "1 h",
            Dur::H24 => "24 h",
            Dur::D7 => "7 j",
        }
    }

    pub fn from_key(k: &str) -> Option<Dur> {
        Dur::ALL.into_iter().find(|d| d.key() == k)
    }

    pub fn duration(self) -> Duration {
        match self {
            Dur::M15 => Duration::minutes(15),
            Dur::H1 => Duration::hours(1),
            Dur::H24 => Duration::hours(24),
            Dur::D7 => Duration::days(7),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RangeSel {
    Last(Dur),
    Custom {
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    },
}

/// Direction chip of the host flow table (`fd`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlowDir {
    #[default]
    All,
    Out,
    In,
}

impl FlowDir {
    /// Value of `fd` and of the API `dir` parameter; `None` for "all".
    pub fn key(self) -> Option<&'static str> {
        match self {
            FlowDir::All => None,
            FlowDir::Out => Some("out"),
            FlowDir::In => Some("in"),
        }
    }

    fn from_key(k: &str) -> FlowDir {
        match k {
            "out" => FlowDir::Out,
            "in" => FlowDir::In,
            _ => FlowDir::All,
        }
    }
}

/// Filters of the host page flow table. Only meaningful on `/hotes/:ip`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FlowFilters {
    pub dir: FlowDir,
    pub peer: Option<String>,
    pub port: Option<u16>,
    pub proto: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewState {
    pub dataset: String,
    pub range: RangeSel,
    pub proto: Option<String>,
    pub port: Option<u16>,
    pub selected: Option<String>,
    /// Group id drilled into on the Networks dashboard (`g`).
    pub group: Option<String>,
    /// Number of paths on `/chemins` (`n`): one of [`PATHS_CHOICES`].
    pub paths: u32,
    /// Flow-table filters of the host page (`fd`, `fp`, `fo`, `fr`).
    pub flows: FlowFilters,
    /// Source-port side of `/ports` (`ps=src`); destination when false.
    pub port_src: bool,
    /// Port opened on `/ports` (`pd`): lower-case protocol and port.
    pub port_detail: Option<(String, u16)>,
}

/// `tcp/445` (any case) -> `("tcp", 445)`; `None` unless a short token of
/// letters, digits, `-` and `_`, a slash and a `u16`.
pub(crate) fn parse_port_detail(v: &str) -> Option<(String, u16)> {
    let (p, n) = v.split_once('/')?;
    let ok = !p.is_empty()
        && p.len() <= 16
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let n = n
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| n.parse().ok())??;
    ok.then(|| (p.to_ascii_lowercase(), n))
}

impl Default for ViewState {
    fn default() -> Self {
        ViewState {
            dataset: LIVE.into(),
            range: RangeSel::Last(Dur::H1),
            proto: None,
            port: None,
            selected: None,
            group: None,
            paths: DEFAULT_PATHS,
            flows: FlowFilters::default(),
            port_src: false,
            port_detail: None,
        }
    }
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b':' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn hex(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

/// Percent-decoding on bytes; `+` stays a literal plus.
pub(crate) fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl ViewState {
    pub fn from_query(q: &str) -> ViewState {
        let mut st = ViewState::default();
        let (mut ds, mut de) = (None, None);
        for pair in q.trim_start_matches('?').split('&') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            let v = decode(v);
            if v.is_empty() {
                continue;
            }
            match k {
                "d" => st.dataset = v,
                "a" => {
                    if let Some(d) = Dur::from_key(&v) {
                        st.range = RangeSel::Last(d);
                    }
                }
                "ds" => ds = DateTime::parse_from_rfc3339(&v).ok().map(|t| t.to_utc()),
                "de" => de = DateTime::parse_from_rfc3339(&v).ok().map(|t| t.to_utc()),
                "proto" => st.proto = Some(v),
                "port" => {
                    st.port = if v.starts_with('+') {
                        None
                    } else {
                        v.parse().ok()
                    }
                }
                "sel" => st.selected = Some(v),
                "g" => st.group = Some(v),
                "n" => {
                    if let Some(n) = v.parse().ok().filter(|n| PATHS_CHOICES.contains(n)) {
                        st.paths = n;
                    }
                }
                "fd" => st.flows.dir = FlowDir::from_key(&v),
                "fp" => st.flows.peer = Some(v),
                "fo" => st.flows.port = v.parse().ok(),
                "fr" => st.flows.proto = Some(v),
                "ps" => st.port_src = v == "src",
                "pd" => st.port_detail = parse_port_detail(&v),
                _ => {}
            }
        }
        if let (Some(from), Some(to)) = (ds, de)
            && custom_range_ok(from, to)
        {
            st.range = RangeSel::Custom { from, to };
        }
        st
    }

    pub fn to_query(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.dataset != LIVE {
            parts.push(format!("d={}", encode(&self.dataset)));
        }
        match &self.range {
            RangeSel::Last(Dur::H1) => {}
            RangeSel::Last(d) => parts.push(format!("a={}", d.key())),
            RangeSel::Custom { from, to } => {
                parts.push(format!("ds={}", encode(&rfc3339(*from))));
                parts.push(format!("de={}", encode(&rfc3339(*to))));
            }
        }
        if let Some(p) = &self.proto {
            parts.push(format!("proto={}", encode(p)));
        }
        if let Some(p) = self.port {
            parts.push(format!("port={p}"));
        }
        if let Some(s) = &self.selected {
            parts.push(format!("sel={}", encode(s)));
        }
        if let Some(g) = &self.group {
            parts.push(format!("g={}", encode(g)));
        }
        if self.paths != DEFAULT_PATHS {
            parts.push(format!("n={}", self.paths));
        }
        if let Some(d) = self.flows.dir.key() {
            parts.push(format!("fd={d}"));
        }
        if let Some(p) = &self.flows.peer {
            parts.push(format!("fp={}", encode(p)));
        }
        if let Some(p) = self.flows.port {
            parts.push(format!("fo={p}"));
        }
        if let Some(p) = &self.flows.proto {
            parts.push(format!("fr={}", encode(p)));
        }
        if self.port_src {
            parts.push("ps=src".into());
        }
        if let Some((p, n)) = &self.port_detail {
            parts.push(format!("pd={}", encode(&format!("{p}/{n}"))));
        }
        parts.join("&")
    }

    /// State carried to another page (`graphe`, `reseaux`, `hotes`, …): the
    /// group only means something on the Networks dashboard.
    pub fn for_page(&self, page: &str) -> ViewState {
        ViewState {
            group: if page == "reseaux" {
                self.group.clone()
            } else {
                None
            },
            paths: if page == "chemins" {
                self.paths
            } else {
                DEFAULT_PATHS
            },
            flows: if page == "hotes" {
                self.flows.clone()
            } else {
                FlowFilters::default()
            },
            port_src: page == "ports" && self.port_src,
            port_detail: self.port_detail.clone().filter(|_| page == "ports"),
            ..self.clone()
        }
    }

    /// Absolute time window for API calls.
    pub fn window(&self, now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
        match &self.range {
            RangeSel::Last(d) => (now - d.duration(), now),
            RangeSel::Custom { from, to } => (*from, *to),
        }
    }

    /// Query string sent to the server (`dataset`, `from`, `to`, `proto`, `port`).
    pub fn api_query(&self, now: DateTime<Utc>) -> String {
        let (from, to) = self.window(now);
        let mut q = format!(
            "dataset={}&from={}&to={}",
            encode(&self.dataset),
            encode(&rfc3339(from)),
            encode(&rfc3339(to))
        );
        if let Some(p) = &self.proto {
            q.push_str(&format!("&proto={}", encode(p)));
        }
        if let Some(p) = self.port {
            q.push_str(&format!("&port={p}"));
        }
        q
    }

    pub fn auto_refresh(&self) -> bool {
        matches!(self.range, RangeSel::Last(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn query_roundtrip() {
        let t1 = Utc.with_ymd_and_hms(2026, 12, 1, 8, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 2, 9, 30, 15).unwrap();
        let states = [
            ViewState::default(),
            ViewState {
                dataset: "sensor-2".into(),
                range: RangeSel::Last(Dur::D7),
                proto: Some("dns".into()),
                port: Some(443),
                selected: Some("10.0.0.1".into()),
                group: Some("192.168.1.0/24".into()),
                paths: 10,
                flows: FlowFilters {
                    dir: FlowDir::Out,
                    peer: Some("fe80::1".into()),
                    port: Some(443),
                    proto: Some("TCP".into()),
                },
                port_src: true,
                port_detail: Some(("tcp".into(), 445)),
            },
            ViewState {
                dataset: "a b&c=d".into(),
                range: RangeSel::Custom { from: t1, to: t2 },
                proto: None,
                port: Some(0),
                selected: Some("fe80::1".into()),
                group: Some("2001:db8::/64".into()),
                paths: 50,
                flows: FlowFilters {
                    dir: FlowDir::In,
                    peer: Some("a b&c=d".into()),
                    port: Some(0),
                    proto: None,
                },
                port_src: false,
                port_detail: Some(("icmp".into(), 0)),
            },
            ViewState {
                group: Some("Serveurs & Postes".into()),
                ..ViewState::default()
            },
        ];
        for s in states {
            assert_eq!(ViewState::from_query(&s.to_query()), s);
        }
    }

    #[test]
    fn group_key_roundtrips_slashes_and_colons() {
        let s = ViewState {
            group: Some("2001:db8::/64".into()),
            ..ViewState::default()
        };
        let q = s.to_query();
        assert_eq!(q, "g=2001:db8::%2F64");
        assert_eq!(ViewState::from_query(&q).group, s.group);
        assert_eq!(ViewState::from_query("g=").group, None);
        assert_eq!(ViewState::default().group, None);
    }

    #[test]
    fn only_the_networks_page_keeps_the_group() {
        let s = ViewState {
            group: Some("internet".into()),
            ..ViewState::default()
        };
        assert_eq!(s.for_page("reseaux").group.as_deref(), Some("internet"));
        for page in ["graphe", "chemins", "ports", "hotes"] {
            assert_eq!(s.for_page(page).group, None, "{page}");
            assert_eq!(s.for_page(page).to_query(), "", "{page}");
        }
    }

    #[test]
    fn paths_key_roundtrips_and_defaults_are_omitted() {
        for n in PATHS_CHOICES {
            let s = ViewState {
                paths: n,
                ..ViewState::default()
            };
            assert_eq!(ViewState::from_query(&s.to_query()), s, "{n}");
        }
        assert_eq!(ViewState::default().to_query(), "");
        let twenty = ViewState {
            paths: 20,
            ..ViewState::default()
        };
        assert_eq!(twenty.to_query(), "", "20 is omitted");
        let fifty = ViewState {
            paths: 50,
            proto: Some("TCP".into()),
            ..ViewState::default()
        };
        assert_eq!(fifty.to_query(), "proto=TCP&n=50");
        assert_eq!(ViewState::from_query("n=10").paths, 10);
        assert_eq!(ViewState::from_query("n=20").paths, 20);
    }

    #[test]
    fn paths_key_rejects_other_values() {
        for q in [
            "n=7",
            "n=0",
            "n=51",
            "n=-10",
            "n=abc",
            "n=",
            "n=1e1",
            "n=%31%30x",
        ] {
            assert_eq!(ViewState::from_query(q).paths, DEFAULT_PATHS, "{q}");
        }
    }

    #[test]
    fn only_the_paths_page_keeps_n() {
        let s = ViewState {
            paths: 50,
            ..ViewState::default()
        };
        assert_eq!(s.for_page("chemins").paths, 50);
        assert_eq!(s.for_page("chemins").to_query(), "n=50");
        for page in ["graphe", "reseaux", "ports", "hotes"] {
            assert_eq!(s.for_page(page).paths, DEFAULT_PATHS, "{page}");
            assert_eq!(s.for_page(page).to_query(), "", "{page}");
        }
    }

    #[test]
    fn defaults_when_query_empty() {
        let s = ViewState::from_query("");
        assert_eq!(s.dataset, "live");
        assert_eq!(s.range, RangeSel::Last(Dur::H1));
        assert_eq!((s.proto, s.port, s.selected), (None, None, None));
        assert_eq!(ViewState::from_query("?"), ViewState::default());
        assert_eq!(ViewState::default().to_query(), "");
    }

    #[test]
    fn invalid_query_values_fall_back() {
        let s = ViewState::from_query("a=banana&port=99999&ds=2026-13-45&de=x");
        assert_eq!(s.range, RangeSel::Last(Dur::H1));
        assert_eq!(s.port, None);
    }

    #[test]
    fn custom_range_over_365_days_falls_back() {
        let ok = ViewState::from_query("ds=2025-12-09T00:00:00.000Z&de=2026-12-09T00:00:00.000Z");
        assert!(matches!(ok.range, RangeSel::Custom { .. }));
        let too_long =
            ViewState::from_query("ds=2025-12-08T00:00:00.000Z&de=2026-12-09T00:00:00.000Z");
        assert_eq!(too_long.range, RangeSel::Last(Dur::H1));
        let t = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        assert!(!custom_range_ok(t, t + Duration::days(366)));
        assert!(custom_range_ok(t, t + Duration::days(365)));
    }

    #[test]
    fn millisecond_bounds_roundtrip() {
        let t1 = Utc.with_ymd_and_hms(2026, 12, 1, 8, 0, 0).unwrap() + Duration::milliseconds(123);
        let t2 = t1 + Duration::milliseconds(877);
        let s = ViewState {
            range: RangeSel::Custom { from: t1, to: t2 },
            ..ViewState::default()
        };
        assert!(s.to_query().contains("ds=2026-12-01T08:00:00.123Z"));
        assert_eq!(ViewState::from_query(&s.to_query()), s);
        assert!(s.api_query(t2).contains("from=2026-12-01T08:00:00.123Z"));
    }

    #[test]
    fn decode_is_byte_safe_and_plus_literal() {
        assert_eq!(decode("%C3%A9"), "é");
        assert_eq!(decode("é%4"), "é%4");
        assert_eq!(decode("%é9"), "%é9");
        assert_eq!(decode("a+b"), "a+b");
        assert_eq!(ViewState::from_query("port=%2B80").port, None);
        assert_eq!(ViewState::from_query("port=+80").port, None);
    }

    #[test]
    fn api_query_resolves_relative_range() {
        let now = Utc.with_ymd_and_hms(2026, 12, 9, 12, 0, 0).unwrap();
        let q = ViewState::default().api_query(now);
        assert_eq!(
            q,
            "dataset=live&from=2026-12-09T11:00:00.000Z&to=2026-12-09T12:00:00.000Z"
        );
    }

    fn ff(dir: FlowDir, peer: Option<&str>, port: Option<u16>, proto: Option<&str>) -> ViewState {
        ViewState {
            flows: FlowFilters {
                dir,
                peer: peer.map(Into::into),
                port,
                proto: proto.map(Into::into),
            },
            ..ViewState::default()
        }
    }

    #[test]
    fn flow_filter_keys_roundtrip_and_defaults_are_omitted() {
        assert_eq!(ViewState::default().to_query(), "");
        let all = ff(FlowDir::Out, Some("10.0.0.2"), Some(443), Some("TCP"));
        assert_eq!(all.to_query(), "fd=out&fp=10.0.0.2&fo=443&fr=TCP");
        for s in [
            all,
            ff(FlowDir::In, None, None, None),
            ff(FlowDir::All, Some("fe80::1"), None, None),
            ff(FlowDir::All, None, Some(0), Some("ICMP")),
            ff(FlowDir::All, Some("a b&c=d"), None, Some("x/y")),
        ] {
            assert_eq!(ViewState::from_query(&s.to_query()), s);
        }
        assert_eq!(ff(FlowDir::In, None, None, None).to_query(), "fd=in");
    }

    #[test]
    fn flow_filter_keys_do_not_clash_with_global_filters() {
        let s = ViewState::from_query("proto=UDP&port=53&fr=TCP&fo=443");
        assert_eq!((s.proto.as_deref(), s.port), (Some("UDP"), Some(53)));
        assert_eq!(
            (s.flows.proto.as_deref(), s.flows.port),
            (Some("TCP"), Some(443))
        );
        let g = ViewState {
            proto: Some("UDP".into()),
            port: Some(53),
            ..ff(FlowDir::Out, None, Some(443), Some("TCP"))
        };
        assert_eq!(ViewState::from_query(&g.to_query()), g);
    }

    #[test]
    fn flow_filter_keys_reject_bad_values() {
        let s = ViewState::from_query("fd=sideways&fo=99999&fp=&fr=");
        assert_eq!(s, ViewState::default());
        assert_eq!(ViewState::from_query("fo=-1").flows.port, None);
        assert_eq!(ViewState::from_query("fd=OUT").flows.dir, FlowDir::All);
    }

    #[test]
    fn only_the_host_page_keeps_flow_filters() {
        let s = ff(FlowDir::In, Some("10.0.0.2"), Some(22), Some("TCP"));
        assert_eq!(s.for_page("hotes").flows, s.flows);
        assert_eq!(
            s.for_page("hotes").to_query(),
            "fd=in&fp=10.0.0.2&fo=22&fr=TCP"
        );
        for page in ["graphe", "reseaux", "chemins", "ports"] {
            assert_eq!(s.for_page(page).flows, FlowFilters::default(), "{page}");
            assert_eq!(s.for_page(page).to_query(), "", "{page}");
        }
    }

    fn ports(src: bool, detail: Option<(&str, u16)>) -> ViewState {
        ViewState {
            port_src: src,
            port_detail: detail.map(|(p, n)| (p.to_string(), n)),
            ..ViewState::default()
        }
    }

    #[test]
    fn ports_keys_roundtrip_and_defaults_are_omitted() {
        assert_eq!(ports(false, None).to_query(), "");
        assert_eq!(ports(true, None).to_query(), "ps=src");
        assert_eq!(ports(false, Some(("tcp", 445))).to_query(), "pd=tcp%2F445");
        assert_eq!(
            ports(true, Some(("udp", 53))).to_query(),
            "ps=src&pd=udp%2F53"
        );
        for s in [
            ports(true, None),
            ports(false, Some(("tcp", 445))),
            ports(true, Some(("ipv6-icmp", 0))),
        ] {
            assert_eq!(ViewState::from_query(&s.to_query()), s);
        }
        assert_eq!(
            ViewState::from_query("pd=TCP/445").port_detail,
            Some(("tcp".into(), 445)),
            "proto is lower-cased, a raw slash is accepted"
        );
        assert!(!ViewState::from_query("ps=dst").port_src);
    }

    #[test]
    fn ports_keys_reject_bad_values() {
        for q in [
            "pd=445",
            "pd=tcp/",
            "pd=/445",
            "pd=tcp/70000",
            "pd=tcp/-1",
            "pd=t cp/1",
            "pd=tcp/1/2",
            "pd=%3Cb%3E/80",
            "pd=",
        ] {
            assert_eq!(ViewState::from_query(q).port_detail, None, "{q}");
        }
        assert!(!ViewState::from_query("ps=SRC").port_src);
        assert!(!ViewState::from_query("ps=1").port_src);
    }

    #[test]
    fn only_the_ports_page_keeps_ps_and_pd() {
        let s = ports(true, Some(("tcp", 445)));
        assert_eq!(s.for_page("ports"), s);
        assert_eq!(s.for_page("ports").to_query(), "ps=src&pd=tcp%2F445");
        for page in ["graphe", "reseaux", "chemins", "hotes"] {
            assert_eq!(s.for_page(page).to_query(), "", "{page}");
        }
    }
}
