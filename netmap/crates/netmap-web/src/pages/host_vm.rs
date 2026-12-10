//! Pure view-model of the Host page: no web-sys, native tests.

use crate::api::{ApiError, BASE};
use crate::i18n::{fmt_bytes, fmt_count, fmt_time_local};
use crate::state::ViewState;
use chrono::{DateTime, Utc};
use netmap_types::{Dir, FlowPage, FlowRow, TimelinePoint};
use nmx_ds::{BadgeVariant, Tone, Trend};
use serde::de::DeserializeOwned;

pub use super::graphe_vm::{cache_key, encode_segment, fetch_state, host_path};

/// Neighbours requested for the compact graph.
pub const NEIGHBOURS_LIMIT: u32 = 30;
/// Peers requested for the table.
pub const PEERS_LIMIT: u32 = 50;

/// `fe80%3A%3A1`, `fe80:0:0:0:0:0:0:1`, `[::1]`, `::ffff:10.0.0.1` -> the form the
/// server renders (`fe80::1`, `::1`, `10.0.0.1`). `None` when not an IP.
pub fn parse_host_param(raw: &str) -> Option<String> {
    let t = crate::state::decode(raw);
    let t = t.trim();
    let t = t
        .strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(t);
    Some(match t.parse::<std::net::IpAddr>().ok()? {
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => v6.to_string(),
        },
        ip => ip.to_string(),
    })
}

/// `/hosts/<ip><suffix>`, the IP percent-encoded.
pub fn host_api(ip: &str, suffix: &str) -> String {
    format!("/hosts/{}{suffix}", encode_segment(ip))
}

/// State of one independently fetched card.
#[derive(Clone, Debug, PartialEq)]
pub enum Load<T> {
    Loading,
    /// 404 `{"error"}`: the host was never seen in this dataset.
    NotFound,
    Error(String),
    Ready(T),
}

impl<T> Load<T> {
    pub fn from_result(r: Result<T, ApiError>) -> Load<T> {
        match r {
            Ok(v) => Load::Ready(v),
            Err(ApiError::NotFound(_)) => Load::NotFound,
            Err(e) => Load::Error(e.message()),
        }
    }
}

impl Load<serde_json::Value> {
    /// Decodes a raw body into `T`; an unreadable one becomes this card's error.
    pub fn and_then<U>(self, f: impl FnOnce(serde_json::Value) -> Result<U, ApiError>) -> Load<U> {
        match self {
            Load::Ready(v) => Load::from_result(f(v)),
            Load::Loading => Load::Loading,
            Load::NotFound => Load::NotFound,
            Load::Error(e) => Load::Error(e),
        }
    }
}

/// `Value` -> `T`, with the card-level error for an unreadable body.
pub fn decode<T: DeserializeOwned>(v: serde_json::Value) -> Result<T, ApiError> {
    serde_json::from_value(v).map_err(|_| ApiError::Message(UNREADABLE.into()))
}

pub fn decode_list<T: DeserializeOwned>(v: serde_json::Value) -> Result<Listing<T>, ApiError> {
    Listing::from_value(v)
}

const UNREADABLE: &str = "La réponse du serveur est illisible.";

/// KPI delta against the previous period: arrow trend and `38 % vs période préc.`.
pub fn fmt_delta(pct: Option<f64>) -> Option<(Trend, String)> {
    let r = pct.filter(|p| p.is_finite())?.round();
    let trend = if r > 0.0 {
        Trend::Up
    } else if r < 0.0 {
        Trend::Down
    } else {
        Trend::Flat
    };
    Some((
        trend,
        format!("{} % vs période préc.", fmt_count(r.abs() as u64)),
    ))
}

pub const TL_W: f32 = 640.0;
pub const TL_H: f32 = 140.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Bar {
    /// Slot (hover/keyboard hit area) and bar, in viewBox units.
    pub sx: f32,
    pub sw: f32,
    pub x: f32,
    pub w: f32,
    /// Height of the sent bar (up) and of the received bar (down).
    pub up: f32,
    pub down: f32,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct TlGeom {
    /// Y of the baseline.
    pub mid: f32,
    /// One entry per point, same order.
    pub bars: Vec<Bar>,
}

pub fn timeline_geom(points: &[TimelinePoint], step_secs: u32) -> TlGeom {
    const PAD: f32 = 4.0;
    const SLOTS_MAX: usize = 2000;
    let Some(first) = points.first() else {
        return TlGeom::default();
    };
    let step = i64::from(step_secs.max(1));
    let mut idx: Vec<usize> = points
        .iter()
        .map(|p| ((p.t - first.t).num_seconds().max(0) / step) as usize)
        .collect();
    let mut slots = idx.iter().copied().max().unwrap_or(0) + 1;
    if slots > SLOTS_MAX {
        // Absurdly sparse series: fall back to one slot per point.
        idx = (0..points.len()).collect();
        slots = points.len();
    }
    let half = TL_H / 2.0 - PAD;
    let max = points
        .iter()
        .map(|p| p.bytes_out.max(p.bytes_in))
        .max()
        .unwrap_or(0)
        .max(1) as f64;
    let h = |v: u64| -> f32 {
        if v == 0 {
            0.0
        } else {
            ((v as f64 / max) as f32 * half).max(1.0)
        }
    };
    let sw = TL_W / slots as f32;
    let w = (sw * 0.8).clamp(0.5, 24.0).min(sw);
    TlGeom {
        mid: TL_H / 2.0,
        bars: points
            .iter()
            .zip(idx)
            .map(|(p, i)| {
                let sx = i as f32 * sw;
                Bar {
                    sx,
                    sw,
                    x: sx + (sw - w) / 2.0,
                    w,
                    up: h(p.bytes_out),
                    down: h(p.bytes_in),
                }
            })
            .collect(),
    }
}

/// SVG path of one series: sent (`up`, above the baseline) or received.
pub fn bars_path(g: &TlGeom, up: bool) -> String {
    use std::fmt::Write;
    let mut d = String::new();
    for b in &g.bars {
        let (y, h) = if up {
            (g.mid - b.up, b.up)
        } else {
            (g.mid, b.down)
        };
        if h > 0.0 {
            let _ = write!(d, "M{:.1} {:.1}h{:.1}v{:.1}h-{:.1}z", b.x, y, b.w, h, b.w);
        }
    }
    d
}

/// The bar under a pointer at `frac` (0..1) of the chart width: the nearest one.
pub fn slot_at(g: &TlGeom, frac: f32) -> Option<usize> {
    if frac.is_nan() || g.bars.is_empty() {
        return None;
    }
    let x = frac.clamp(0.0, 1.0) * TL_W;
    let centre = |i: usize| g.bars[i].sx + g.bars[i].sw / 2.0;
    let i = g.bars.partition_point(|b| b.sx + b.sw / 2.0 < x);
    let prev = i.checked_sub(1);
    let next = (i < g.bars.len()).then_some(i);
    match (prev, next) {
        (Some(p), Some(n)) => Some(if x - centre(p) <= centre(n) - x { p } else { n }),
        (p, n) => p.or(n),
    }
}

/// Arrow-key navigation of the timeline: next active point, `None` to clear.
pub fn step_index(cur: Option<usize>, key: &str, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let last = len - 1;
    match key {
        "ArrowRight" => Some(cur.map_or(0, |c| (c + 1).min(last))),
        "ArrowLeft" => Some(cur.map_or(last, |c| c.min(last).saturating_sub(1))),
        "Home" => Some(0),
        "End" => Some(last),
        "Escape" => None,
        _ => cur,
    }
}

/// `09/12/2026 10:05 · envoyé 1,00 Ko · reçu 2,00 Ko`.
pub fn tip_text(p: &TimelinePoint) -> String {
    format!(
        "{} · envoyé {} · reçu {}",
        fmt_time_local(p.t),
        fmt_bytes(p.bytes_out),
        fmt_bytes(p.bytes_in)
    )
}

/// Severity badge: crit=1, warn=2, info=3, text `Sévérité N`.
pub fn severity(n: u8) -> (Tone, String) {
    let tone = match n {
        1 => Tone::Crit,
        2 => Tone::Warn,
        3 => Tone::Info,
        _ => Tone::Neutral,
    };
    (tone, format!("Sévérité {n}"))
}

/// A list endpoint answer: data, or the notice that raw detail is no longer kept.
#[derive(Clone, Debug, PartialEq)]
pub enum Listing<T> {
    Data(T),
    Raw(u32),
}

impl<T: DeserializeOwned> Listing<T> {
    /// Exactly `{"retained_days": n}` (a `RawNotice`, no other key) is the
    /// raw-retention notice; anything else is the data.
    pub fn from_value(v: serde_json::Value) -> Result<Listing<T>, ApiError> {
        if v.as_object().is_some_and(|o| o.len() == 1)
            && let Ok(n) = serde_json::from_value::<netmap_types::RawNotice>(v.clone())
        {
            return Ok(Listing::Raw(n.retained_days));
        }
        serde_json::from_value(v)
            .map(Listing::Data)
            .map_err(|_| ApiError::Message(UNREADABLE.into()))
    }
}

pub fn raw_text(days: u32) -> String {
    if days == 1 {
        "Détail conservé 1 jour".into()
    } else {
        format!("Détail conservé {days} jours")
    }
}

/// Query of the first flow page: window, then the host-page filters. The
/// global `proto`/`port` are not sent (the table has its own `fd/fp/fo/fr`).
pub fn flows_query(st: &ViewState, now: DateTime<Utc>) -> String {
    let st = ViewState {
        proto: None,
        port: None,
        ..st.clone()
    };
    let mut q = st.api_query(now);
    let f = &st.flows;
    if let Some(d) = f.dir.key() {
        q.push_str(&format!("&dir={d}"));
    }
    if let Some(p) = &f.peer {
        q.push_str(&format!("&peer={}", encode_segment(p)));
    }
    if let Some(p) = f.port {
        q.push_str(&format!("&port={p}"));
    }
    if let Some(p) = &f.proto {
        q.push_str(&format!("&proto={}", encode_segment(p)));
    }
    q
}

/// `/hosts/<ip>/flows?<base>[&cursor=<c>]`.
pub fn flows_path(ip: &str, base: &str, cursor: Option<&str>) -> String {
    let mut s = format!("/flows?{base}");
    if let Some(c) = cursor {
        s.push_str(&format!("&cursor={}", encode_segment(c)));
    }
    host_api(ip, &s)
}

/// Absolute CSV link of a first-page query (`base`): same window, same filters.
pub fn flows_csv_for(ip: &str, base: &str) -> String {
    format!("{BASE}{}&format=csv", flows_path(ip, base, None))
}

/// Same, for a state and a clock (before the table has a window of its own).
pub fn flows_csv_url(ip: &str, st: &ViewState, now: DateTime<Utc>) -> String {
    flows_csv_for(ip, &flows_query(st, now))
}

/// Peer filter draft: empty = no filter, an IP in any form = its canonical text.
#[allow(clippy::result_unit_err)] // Err means "draft not valid yet"; no detail is shown
pub fn parse_peer_draft(s: &str) -> Result<Option<String>, ()> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    parse_host_param(s).map(Some).ok_or(())
}

/// Port filter draft: empty = no filter, otherwise 0..=65535.
#[allow(clippy::result_unit_err)] // Err means "draft not valid yet"; no detail is shown
pub fn parse_port_draft(s: &str) -> Result<Option<u16>, ()> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    s.parse().map(Some).map_err(|_| ())
}

/// Protocol filter draft: trimmed, empty = no filter.
pub fn parse_proto_draft(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// A table cell. Tables are built as one escaped HTML string (a single DOM
/// write, no per-row view code); host links are caught by one delegated click.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Text(String),
    Mono(String),
    /// The host's own side of a flow.
    Strong(String),
    /// Right-aligned number.
    Num(String),
    /// Link to a host: `(ip, shown text, optional second line)`.
    Host(String, String, Option<String>),
    /// `(tone, text, with a status dot)`.
    Badge(Tone, String, bool),
    /// Direction glyph with its spoken word.
    Dir(&'static str, &'static str),
    /// `PROTO ← peer`.
    Exchange(String, (&'static str, &'static str), String),
    /// Button that opens an item: `(data-pd key, shown text, selected)`.
    Pick(String, String, bool),
}

/// HTML-escapes text for element content and double-quoted attributes.
pub fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

/// `cols` are `(title, right-aligned)`. Host links point at the host page
/// (`href`, so a new tab works) and carry `data-ip` for the delegated click.
pub fn html_table(
    class: &str,
    cols: &[(&str, bool)],
    rows: &[Vec<Cell>],
    st: &ViewState,
) -> String {
    use std::fmt::Write;
    let mut h = format!("<table class=\"{}\"><thead><tr>", esc(class));
    for (t, right) in cols {
        let c = if *right { " class=\"r\"" } else { "" };
        let _ = write!(h, "<th scope=\"col\"{c}>{}</th>", esc(t));
    }
    h.push_str("</tr></thead><tbody>");
    let host = |h: &mut String, ip: &str, text: &str| {
        // The canonical IP, never the raw text, goes into the attributes.
        if let Some(ip) = parse_host_param(ip) {
            let _ = write!(
                h,
                "<a class=\"host-link mono\" href=\"{}{}\" data-ip=\"{}\">{}</a>",
                crate::shell::BASE_PATH,
                esc(&host_path(&ip, st)),
                esc(&ip),
                esc(text)
            );
        } else {
            let _ = write!(h, "<span class=\"mono\">{}</span>", esc(text));
        }
    };
    let dir = |h: &mut String, (g, w): (&str, &str)| {
        let _ = write!(
            h,
            "<span aria-hidden=\"true\">{g}</span><span class=\"sr-only\">{w}</span>"
        );
    };
    for row in rows {
        h.push_str("<tr>");
        for c in row {
            match c {
                Cell::Text(t) => {
                    let _ = write!(h, "<td>{}</td>", esc(t));
                }
                Cell::Mono(t) => {
                    let _ = write!(h, "<td class=\"mono\">{}</td>", esc(t));
                }
                Cell::Strong(t) => {
                    let _ = write!(h, "<td class=\"mono flow-self\">{}</td>", esc(t));
                }
                Cell::Num(t) => {
                    let _ = write!(h, "<td class=\"r mono\">{}</td>", esc(t));
                }
                Cell::Host(ip, text, sub) => {
                    h.push_str("<td>");
                    host(&mut h, ip, text);
                    if let Some(n) = sub {
                        let _ = write!(h, "<span class=\"tbl__sub\">{}</span>", esc(n));
                    }
                    h.push_str("</td>");
                }
                Cell::Badge(tone, t, dot) => {
                    let dot = if *dot {
                        "<span class=\"nmx-badge__dot\"></span>"
                    } else {
                        ""
                    };
                    let _ = write!(
                        h,
                        "<td><span class=\"nmx-badge nmx-badge--{} nmx-badge--{}\">{dot}{}</span></td>",
                        tone.class(),
                        BadgeVariant::Soft.class(),
                        esc(t)
                    );
                }
                Cell::Dir(g, w) => {
                    h.push_str("<td>");
                    dir(&mut h, (g, w));
                    h.push_str("</td>");
                }
                Cell::Pick(key, text, on) => {
                    let _ = write!(
                        h,
                        "<td><button type=\"button\" class=\"tbl__pick mono\" data-pd=\"{}\" aria-pressed=\"{on}\">{}</button></td>",
                        esc(key),
                        esc(text)
                    );
                }
                Cell::Exchange(proto, d, ip) => {
                    let _ = write!(h, "<td>{} ", esc(proto));
                    dir(&mut h, *d);
                    h.push(' ');
                    host(&mut h, ip, ip);
                    h.push_str("</td>");
                }
            }
        }
        h.push_str("</tr>");
    }
    h.push_str("</tbody></table>");
    h
}

/// One flow row as table cells; the host's own side is plain text, the other
/// side links to its page.
pub fn flow_cells(r: &FlowRow, host: &str) -> Vec<Cell> {
    let side = |ip: &str, port: Option<u16>| {
        let text = fmt_endpoint(ip, port);
        if ip == host {
            Cell::Strong(text)
        } else {
            Cell::Host(ip.to_string(), text, None)
        }
    };
    vec![
        Cell::Mono(crate::i18n::fmt_time_local_secs(r.ts_start)),
        Cell::Mono(fmt_duration(r.ts_start, r.ts_end)),
        side(&r.src_ip, r.src_port),
        side(&r.dst_ip, r.dst_port),
        Cell::Text(r.proto.clone()),
        Cell::Text(r.app_proto.clone().unwrap_or_default()),
        Cell::Num(format!(
            "{} / {}",
            fmt_count(r.pkts_ts),
            fmt_count(r.pkts_tc)
        )),
        Cell::Num(format!(
            "{} / {}",
            fmt_bytes(r.bytes_ts),
            fmt_bytes(r.bytes_tc)
        )),
        Cell::Text(r.state.clone().unwrap_or_default()),
    ]
}

/// Identity of a flow row, to never show one twice.
pub type FlowKey = (i64, i64, String, Option<u16>, String, Option<u16>, String);

pub fn flow_key(r: &FlowRow) -> FlowKey {
    (
        r.ts_start.timestamp_micros(),
        r.ts_end.timestamp_micros(),
        r.src_ip.clone(),
        r.src_port,
        r.dst_ip.clone(),
        r.dst_port,
        r.proto.clone(),
    )
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct FlowsList {
    /// Query of the first page: later pages reuse it, a stale answer is dropped.
    pub base: String,
    pub rows: Vec<FlowRow>,
    pub next_cursor: Option<String>,
    pub total: u64,
    pub raw: Option<u32>,
}

impl FlowsList {
    /// A new first page: replaces everything, cursor included.
    pub fn first(base: String, l: Listing<FlowPage>) -> FlowsList {
        let mut out = FlowsList {
            base,
            ..FlowsList::default()
        };
        match l {
            Listing::Raw(d) => out.raw = Some(d),
            Listing::Data(p) => {
                let base = out.base.clone();
                out.next_cursor = p.next_cursor.clone();
                out.append(&base, p);
            }
        }
        out
    }

    /// Appends a later page, skipping rows already shown. `None` when `base`
    /// is no longer the list's (filters changed meanwhile): nothing is touched.
    pub fn append(&mut self, base: &str, page: FlowPage) -> Option<usize> {
        if self.base != base {
            return None;
        }
        let prev = self.next_cursor.take();
        let mut seen: std::collections::HashSet<FlowKey> = self.rows.iter().map(flow_key).collect();
        let mut added = 0;
        for r in page.rows {
            if seen.insert(flow_key(&r)) {
                self.rows.push(r);
                added += 1;
            }
        }
        self.total = page.total;
        // A page that brings nothing new and points to the same place would loop.
        self.next_cursor = if added == 0 && page.next_cursor == prev {
            None
        } else {
            page.next_cursor
        };
        Some(added)
    }
}

/// `10.0.0.1:443`, `[fe80::1]:53`, `10.0.0.1` when the flow has no port.
pub fn fmt_endpoint(ip: &str, port: Option<u16>) -> String {
    match port {
        Some(p) if ip.contains(':') => format!("[{ip}]:{p}"),
        Some(p) => format!("{ip}:{p}"),
        None => ip.to_string(),
    }
}

/// `41 s`, `2 min 5 s`, `1 h 02 min`, `< 1 s`.
pub fn fmt_duration(a: DateTime<Utc>, b: DateTime<Utc>) -> String {
    let ms = (b - a).num_milliseconds();
    let s = ms / 1000;
    if ms < 1000 {
        "< 1 s".into()
    } else if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min {:02} s", s / 60, s % 60)
    } else {
        format!("{} h {:02} min", s / 3600, s % 3600 / 60)
    }
}

/// Glyph and spoken word of a peer direction.
pub fn dir_label(d: &Dir) -> (&'static str, &'static str) {
    match d {
        Dir::Out => ("→", "sortant"),
        Dir::In => ("←", "entrant"),
        Dir::Both => ("↔", "les deux sens"),
    }
}

/// Source badge of a contacted name.
pub fn source_tone(source: &str) -> Tone {
    match source.to_ascii_lowercase().as_str() {
        "dns" => Tone::Info,
        "tls" => Tone::Ok,
        "http" => Tone::Accent,
        _ => Tone::Neutral,
    }
}

pub fn neighbours_cache_key(ip: &str, st: &ViewState) -> String {
    format!("hote|{ip}|{}", cache_key(st))
}

/// Everything the host page shows, for the `/_ds` gallery (never in release).
#[cfg(any(test, feature = "dev-gallery"))]
pub struct Fixture {
    pub summary: netmap_types::HostSummary,
    pub timeline: netmap_types::TimelineResponse,
    pub peers: Vec<netmap_types::Peer>,
    pub services: netmap_types::HostServices,
    pub names: Vec<netmap_types::NameSeen>,
    pub alerts: Vec<netmap_types::AlertSeen>,
    pub files: Vec<netmap_types::FileSeen>,
    pub neighbours: netmap_types::GraphResponse,
    pub flows: FlowsList,
}

#[cfg(any(test, feature = "dev-gallery"))]
pub const FIXTURE_IP: &str = "10.0.1.42";

#[cfg(any(test, feature = "dev-gallery"))]
pub fn fixture() -> Fixture {
    use netmap_types::*;
    let now = DateTime::parse_from_rfc3339("2026-12-09T10:00:00Z")
        .unwrap()
        .to_utc();
    let ago = |m: i64| now - chrono::Duration::minutes(m);
    let summary = HostSummary {
        ip: FIXTURE_IP.into(),
        label: "ws-compta-03".into(),
        names: vec!["ws-compta-03.corp.local".into()],
        mac: Some("52:54:00:3a:91:0c".into()),
        mac_vendor: Some("QEMU".into()),
        network: Some("10.0.2.0/24 Postes".into()),
        internal: true,
        first_seen: ago(60 * 24 * 25),
        last_seen: ago(2),
        rank: Some(2),
        bytes_out: 1_847_000_000,
        bytes_in: 224_000_000,
        flows_out: 17_900,
        flows_in: 520,
        peers_internal: 11,
        peers_external: 52,
        delta_out_pct: Some(38.0),
        delta_in_pct: Some(-12.4),
    };
    let points = (0..96)
        .map(|i| {
            let wave = ((i as f64 / 9.0).sin().abs() * 1e8) as u64;
            TimelinePoint {
                t: ago((96 - i) * 5),
                bytes_out: if i % 17 == 3 {
                    0
                } else {
                    wave + 5_000 * i as u64
                },
                bytes_in: wave / 7 + 800,
            }
        })
        .collect();
    let peer = |ip: &str, label: &str, dir: Dir, svc: &[&str], bytes: u64, flows: u64| Peer {
        ip: ip.into(),
        label: label.into(),
        dir,
        services: svc.iter().map(|s| s.to_string()).collect(),
        bytes,
        flows,
    };
    let peers = vec![
        peer(
            "10.0.1.10",
            "fileserver",
            Dir::Out,
            &["SMB/445"],
            1_600_000_000,
            2310,
        ),
        peer(
            "142.250.74.110",
            "142.250.74.110",
            Dir::Out,
            &["HTTPS/443"],
            88_000_000,
            410,
        ),
        peer(
            "10.0.1.1",
            "gw",
            Dir::Out,
            &["DNS/53", "NTP/123"],
            12_000_000,
            9800,
        ),
        peer(
            "10.0.2.15",
            "10.0.2.15",
            Dir::In,
            &["RDP/3389"],
            41_000_000,
            6,
        ),
        peer("fe80::1", "fe80::1", Dir::Both, &["ICMPv6"], 2_000, 12),
    ];
    let su = |s: &str, bytes, flows| ServiceUse {
        service: s.into(),
        bytes,
        flows,
    };
    let services = HostServices {
        as_client: vec![
            su("SMB/445", 1_600_000_000, 2310),
            su("HTTPS/443", 96_000_000, 520),
            su("DNS/53", 9_000_000, 9700),
        ],
        as_server: vec![su("RDP/3389", 41_000_000, 6)],
    };
    let names = vec![
        NameSeen {
            name: "www.google.com".into(),
            source: "tls".into(),
            count: 410,
            last: ago(3),
        },
        NameSeen {
            name: "update.microsoft.com".into(),
            source: "dns".into(),
            count: 96,
            last: ago(40),
        },
        NameSeen {
            name: "intranet.corp.local".into(),
            source: "http".into(),
            count: 33,
            last: ago(90),
        },
    ];
    let alerts = vec![
        AlertSeen {
            signature_id: 2_001_219,
            signature: "ET POLICY SMB executable transfer".into(),
            severity: 1,
            count: 3,
            last: ago(30),
        },
        AlertSeen {
            signature_id: 2_010_935,
            signature: "ET INFO Possible RDP brute force".into(),
            severity: 2,
            count: 1,
            last: ago(300),
        },
        AlertSeen {
            signature_id: 2_027_865,
            signature: "ET INFO Observed DNS over HTTPS".into(),
            severity: 3,
            count: 8,
            last: ago(600),
        },
    ];
    let files = vec![
        FileSeen {
            ts: ago(20),
            filename: "setup.exe".into(),
            app_proto: "smb".into(),
            peer: "10.0.1.10".into(),
            dir: Dir::In,
            size: 4_300_000,
        },
        FileSeen {
            ts: ago(50),
            filename: "rapport.pdf".into(),
            app_proto: "http".into(),
            peer: "fe80::1".into(),
            dir: Dir::Out,
            size: 225_000,
        },
    ];
    let node = |id: &str, bytes, rank: Option<u32>, internal| GraphNode {
        id: id.into(),
        label: id.into(),
        bytes,
        rank,
        internal,
        alerted: false,
    };
    let neighbours = GraphResponse {
        nodes: vec![
            node(FIXTURE_IP, 2_000_000_000, Some(2), true),
            node("10.0.1.10", 1_600_000_000, Some(1), true),
            node("10.0.1.1", 12_000_000, None, true),
            node("142.250.74.110", 88_000_000, None, false),
            node("10.0.2.15", 41_000_000, None, true),
        ],
        edges: ["10.0.1.10", "10.0.1.1", "142.250.74.110", "10.0.2.15"]
            .iter()
            .map(|d| GraphEdge {
                src: FIXTURE_IP.into(),
                dst: (*d).into(),
                bytes: 1_000_000,
                flows: 10,
                services: vec![],
            })
            .collect(),
        ..Default::default()
    };
    let rows = (0..30u32)
        .map(|i| {
            let out = i % 4 != 3;
            let (src, dst) = if out {
                (FIXTURE_IP, "10.0.1.10")
            } else {
                ("10.0.2.15", FIXTURE_IP)
            };
            FlowRow {
                ts_start: now - chrono::Duration::seconds(i64::from(i) * 47),
                ts_end: now - chrono::Duration::seconds(i64::from(i) * 47 - 5 - i64::from(i)),
                src_ip: src.into(),
                src_port: Some(50_000 + i as u16),
                dst_ip: dst.into(),
                dst_port: Some(if out { 445 } else { 3389 }),
                proto: "TCP".into(),
                app_proto: Some(if out { "smb" } else { "rdp" }.into()),
                pkts_ts: 10 + u64::from(i),
                pkts_tc: 8,
                bytes_ts: 7_200 * u64::from(i + 1),
                bytes_tc: 1_800,
                state: Some("closed".into()),
            }
        })
        .collect();
    let flows = FlowsList::first(
        "fixture".into(),
        Listing::Data(FlowPage {
            rows,
            next_cursor: None,
            total: 30,
        }),
    );
    Fixture {
        summary,
        timeline: TimelineResponse {
            step_secs: 300,
            points,
        },
        peers,
        services,
        names,
        alerts,
        files,
        neighbours,
        flows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{FlowDir, FlowFilters, RangeSel};
    use chrono::{Duration, TimeZone};
    use netmap_types::{AlertSeen, HostServices, Peer};

    fn t(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 9, h, m, s).unwrap()
    }

    fn row(sec: u32, src: &str, sp: u16, dst: &str, dp: u16) -> FlowRow {
        FlowRow {
            ts_start: t(10, 0, sec),
            ts_end: t(10, 0, sec + 1),
            src_ip: src.into(),
            src_port: Some(sp),
            dst_ip: dst.into(),
            dst_port: Some(dp),
            proto: "TCP".into(),
            app_proto: None,
            pkts_ts: 1,
            pkts_tc: 1,
            bytes_ts: 10,
            bytes_tc: 20,
            state: None,
        }
    }

    fn page(rows: Vec<FlowRow>, next: Option<&str>) -> FlowPage {
        FlowPage {
            total: 500,
            rows,
            next_cursor: next.map(Into::into),
        }
    }

    // --- IP parameter ---------------------------------------------------------

    #[test]
    fn host_param_decodes_percent_and_normalises_ipv6() {
        for raw in [
            "fe80%3A%3A1",
            "fe80%3a%3a1",
            "fe80::1",
            "FE80::1",
            "fe80:0000:0000:0000:0000:0000:0000:0001",
            "fe80%3A0000%3A0%3A0%3A0%3A0%3A0%3A0001",
            "[fe80::1]",
            "%5Bfe80%3A%3A1%5D",
            " fe80::1 ",
        ] {
            assert_eq!(parse_host_param(raw).as_deref(), Some("fe80::1"), "{raw}");
        }
        assert_eq!(
            parse_host_param("2001:0DB8:0:0:0:0:0:42").as_deref(),
            Some("2001:db8::42")
        );
        assert_eq!(parse_host_param("::1").as_deref(), Some("::1"));
    }

    #[test]
    fn host_param_maps_ipv4_forms_to_dotted() {
        assert_eq!(parse_host_param("10.0.0.1").as_deref(), Some("10.0.0.1"));
        assert_eq!(
            parse_host_param("::ffff:10.0.0.1").as_deref(),
            Some("10.0.0.1")
        );
        assert_eq!(
            parse_host_param("%3A%3Affff%3A10.0.0.1").as_deref(),
            Some("10.0.0.1")
        );
        assert_eq!(
            parse_host_param("0:0:0:0:0:ffff:a00:1").as_deref(),
            Some("10.0.0.1")
        );
    }

    #[test]
    fn host_param_rejects_junk() {
        for raw in [
            "",
            "banana",
            "10.0.0",
            "10.0.0.256",
            "fe80::1%eth0",
            "1.2.3.4/8",
            "::g",
        ] {
            assert_eq!(parse_host_param(raw), None, "{raw}");
        }
    }

    #[test]
    fn host_api_encodes_the_ip_segment() {
        assert_eq!(host_api("10.0.0.1", ""), "/hosts/10.0.0.1");
        assert_eq!(
            host_api("fe80::1", "/peers?limit=50"),
            "/hosts/fe80%3A%3A1/peers?limit=50"
        );
    }

    // --- load state and 404 ---------------------------------------------------

    #[test]
    fn load_classifies_unknown_host_apart_from_errors() {
        assert_eq!(Load::from_result(Ok(3)), Load::Ready(3));
        assert_eq!(
            Load::<u8>::from_result(Err(ApiError::NotFound("Hôte inconnu".into()))),
            Load::NotFound
        );
        assert_eq!(
            Load::<u8>::from_result(Err(ApiError::Message("Base indisponible".into()))),
            Load::Error("Base indisponible".into())
        );
        assert!(matches!(
            Load::<u8>::from_result(Err(ApiError::Unauthenticated)),
            Load::Error(_)
        ));
    }

    // --- deltas ---------------------------------------------------------------

    #[test]
    fn delta_text_and_trend() {
        assert_eq!(
            fmt_delta(Some(38.0)),
            Some((Trend::Up, "38 % vs période préc.".into()))
        );
        assert_eq!(
            fmt_delta(Some(-12.6)),
            Some((Trend::Down, "13 % vs période préc.".into()))
        );
        assert_eq!(
            fmt_delta(Some(0.2)),
            Some((Trend::Flat, "0 % vs période préc.".into()))
        );
        assert_eq!(fmt_delta(None), None);
        assert_eq!(fmt_delta(Some(f64::NAN)), None);
        assert_eq!(
            fmt_delta(Some(12_500.0)),
            Some((Trend::Up, "12\u{202f}500 % vs période préc.".into()))
        );
    }

    // --- timeline -------------------------------------------------------------

    fn pt(min: i64, out: u64, inn: u64) -> TimelinePoint {
        TimelinePoint {
            t: t(10, 0, 0) + Duration::minutes(min),
            bytes_out: out,
            bytes_in: inn,
        }
    }

    #[test]
    fn timeline_geometry_is_symmetric_and_in_bounds() {
        let pts = [pt(0, 100, 0), pt(1, 50, 200), pt(2, 0, 0), pt(3, 1, 1)];
        let g = timeline_geom(&pts, 60);
        assert_eq!(g.bars.len(), 4);
        assert_eq!(g.mid, TL_H / 2.0);
        // The largest value (200 received) fills the half height, margins apart.
        let half = g.bars[1].down;
        assert!(half > 0.0 && half <= TL_H / 2.0);
        assert_eq!(g.bars[0].up, half / 2.0);
        assert_eq!(g.bars[0].down, 0.0);
        assert_eq!(g.bars[1].up, half / 4.0);
        // Zero stays zero; tiny non-zero stays visible.
        assert_eq!((g.bars[2].up, g.bars[2].down), (0.0, 0.0));
        assert!(g.bars[3].up >= 1.0 && g.bars[3].down >= 1.0);
        for (i, b) in g.bars.iter().enumerate() {
            assert!(b.x >= b.sx && b.x + b.w <= b.sx + b.sw + 0.001, "{i}");
            assert!(b.sx >= 0.0 && b.sx + b.sw <= TL_W + 0.001, "{i}");
            assert!(b.w > 0.0);
            if i > 0 {
                assert!(b.x > g.bars[i - 1].x, "left to right");
            }
        }
    }

    #[test]
    fn timeline_geometry_places_gaps_by_time() {
        // 0, 1 and 4 minutes at a 60 s step: slots 0, 1 and 4 of 5.
        let g = timeline_geom(&[pt(0, 1, 1), pt(1, 1, 1), pt(4, 1, 1)], 60);
        let slot = TL_W / 5.0;
        assert!((g.bars[2].sx - 4.0 * slot).abs() < 0.01);
        assert!((g.bars[1].sx - slot).abs() < 0.01);
    }

    #[test]
    fn timeline_geometry_edge_cases() {
        assert_eq!(timeline_geom(&[], 60), TlGeom::default());
        let one = timeline_geom(&[pt(0, 0, 0)], 60);
        assert_eq!(one.bars.len(), 1);
        assert_eq!((one.bars[0].up, one.bars[0].down), (0.0, 0.0));
        // A zero step must not divide by zero.
        let z = timeline_geom(&[pt(0, 5, 5), pt(1, 5, 5)], 0);
        assert_eq!(z.bars.len(), 2);
        // Huge values do not overflow or exceed the box.
        let big = timeline_geom(&[pt(0, u64::MAX, u64::MAX)], 60);
        assert!(big.bars[0].up <= TL_H / 2.0);
    }

    #[test]
    fn timeline_paths_draw_one_rect_per_non_zero_bar() {
        let g = timeline_geom(&[pt(0, 100, 0), pt(1, 0, 50), pt(2, 100, 50)], 60);
        let up = bars_path(&g, true);
        let down = bars_path(&g, false);
        assert_eq!(up.matches('M').count(), 2);
        assert_eq!(down.matches('M').count(), 2);
        assert!(up.starts_with("M"), "{up}");
        assert!(up.ends_with('z'));
        assert_eq!(bars_path(&TlGeom::default(), true), "");
        // Sent bars end on the baseline (y + h = mid), received ones start on it.
        let b = &g.bars[0];
        assert!(up.starts_with(&format!(
            "M{:.1} {:.1}h{:.1}v{:.1}",
            b.x,
            g.mid - b.up,
            b.w,
            b.up
        )));
        let b = &g.bars[1];
        assert!(down.starts_with(&format!(
            "M{:.1} {:.1}h{:.1}v{:.1}",
            b.x, g.mid, b.w, b.down
        )));
    }

    #[test]
    fn pointer_picks_the_nearest_bar() {
        let g = timeline_geom(&[pt(0, 1, 1), pt(1, 1, 1), pt(4, 1, 1)], 60);
        assert_eq!(slot_at(&g, 0.0), Some(0));
        assert_eq!(slot_at(&g, 0.25), Some(1));
        assert_eq!(slot_at(&g, 0.7), Some(2));
        assert_eq!(slot_at(&g, 1.0), Some(2));
        assert_eq!(slot_at(&g, -3.0), Some(0));
        assert_eq!(slot_at(&g, f32::NAN), None);
        assert_eq!(slot_at(&TlGeom::default(), 0.5), None);
    }

    #[test]
    fn timeline_keyboard_navigation() {
        assert_eq!(step_index(None, "ArrowRight", 5), Some(0));
        assert_eq!(step_index(None, "ArrowLeft", 5), Some(4));
        assert_eq!(step_index(Some(1), "ArrowRight", 5), Some(2));
        assert_eq!(step_index(Some(4), "ArrowRight", 5), Some(4));
        assert_eq!(step_index(Some(0), "ArrowLeft", 5), Some(0));
        assert_eq!(step_index(Some(2), "Home", 5), Some(0));
        assert_eq!(step_index(Some(2), "End", 5), Some(4));
        assert_eq!(step_index(Some(2), "Escape", 5), None);
        assert_eq!(step_index(Some(2), "a", 5), Some(2));
        assert_eq!(step_index(Some(9), "ArrowLeft", 5), Some(3));
        assert_eq!(step_index(None, "ArrowRight", 0), None);
    }

    #[test]
    fn tip_has_local_time_and_both_values() {
        let s = tip_text(&pt(5, 1024, 2048));
        assert_eq!(s, "09/12/2026 10:05 · envoyé 1,00 Ko · reçu 2,00 Ko");
    }

    // --- severity -------------------------------------------------------------

    #[test]
    fn severity_maps_levels_and_always_has_text() {
        assert_eq!(severity(1), (Tone::Crit, "Sévérité 1".into()));
        assert_eq!(severity(2), (Tone::Warn, "Sévérité 2".into()));
        assert_eq!(severity(3), (Tone::Info, "Sévérité 3".into()));
        assert_eq!(severity(4), (Tone::Neutral, "Sévérité 4".into()));
        assert_eq!(severity(0), (Tone::Neutral, "Sévérité 0".into()));
    }

    #[test]
    fn source_badges() {
        assert_eq!(source_tone("dns"), Tone::Info);
        assert_eq!(source_tone("TLS"), Tone::Ok);
        assert_eq!(source_tone("http"), Tone::Accent);
        assert_eq!(source_tone("autre"), Tone::Neutral);
    }

    // --- raw notice -----------------------------------------------------------

    #[test]
    fn raw_notice_replaces_the_table() {
        let v = serde_json::json!({"retained_days": 30});
        assert_eq!(
            Listing::<FlowPage>::from_value(v).unwrap(),
            Listing::Raw(30)
        );
        // Only the exact notice counts: other shapes are data (or unreadable).
        for v in [
            serde_json::json!({"notice": {"retained_days": 30}}),
            serde_json::json!({"retained_days": 30, "rows": []}),
            serde_json::json!({"retained_days": "30"}),
        ] {
            assert!(Listing::<FlowPage>::from_value(v).is_err());
        }
        let v = serde_json::json!({"retained_days": 30});
        assert_eq!(
            Listing::<HostServices>::from_value(v.clone()).unwrap(),
            Listing::Raw(30)
        );
        assert_eq!(
            Listing::<Vec<Peer>>::from_value(v).unwrap(),
            Listing::Raw(30)
        );
        assert_eq!(raw_text(30), "Détail conservé 30 jours");
        assert_eq!(raw_text(1), "Détail conservé 1 jour");
        let l = FlowsList::first("q".into(), Listing::Raw(30));
        assert_eq!(l.raw, Some(30));
        assert!(l.rows.is_empty());
    }

    #[test]
    fn listing_data_passes_through() {
        let v = serde_json::json!([]);
        assert_eq!(
            Listing::<Vec<AlertSeen>>::from_value(v).unwrap(),
            Listing::Data(vec![])
        );
        let p = page(vec![row(0, "10.0.0.1", 1, "10.0.0.2", 80)], Some("c1"));
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(
            Listing::<FlowPage>::from_value(v).unwrap(),
            Listing::Data(p)
        );
        assert!(Listing::<FlowPage>::from_value(serde_json::json!({"x": 1})).is_err());
    }

    // --- flows URL, CSV, pagination --------------------------------------------

    fn st_with(f: FlowFilters) -> ViewState {
        ViewState {
            flows: f,
            range: RangeSel::Custom {
                from: t(8, 0, 0),
                to: t(9, 0, 0),
            },
            ..ViewState::default()
        }
    }

    const WIN: &str = "dataset=live&from=2026-12-09T08:00:00.000Z&to=2026-12-09T09:00:00.000Z";

    #[test]
    fn flows_url_carries_window_and_filters_but_not_global_ones() {
        let now = t(12, 0, 0);
        assert_eq!(flows_query(&st_with(FlowFilters::default()), now), WIN);
        let st = ViewState {
            proto: Some("UDP".into()),
            port: Some(53),
            ..st_with(FlowFilters {
                dir: FlowDir::In,
                peer: Some("fe80::1".into()),
                port: Some(443),
                proto: Some("TCP".into()),
            })
        };
        let base = flows_query(&st, now);
        assert_eq!(
            base,
            format!("{WIN}&dir=in&peer=fe80%3A%3A1&port=443&proto=TCP")
        );
        assert_eq!(
            flows_path("10.0.0.1", &base, None),
            format!("/hosts/10.0.0.1/flows?{base}")
        );
        assert_eq!(
            flows_path("10.0.0.1", WIN, Some("ab+/=")),
            format!("/hosts/10.0.0.1/flows?{WIN}&cursor=ab%2B%2F%3D")
        );
    }

    #[test]
    fn csv_url_has_the_same_filters_and_format() {
        let now = t(12, 0, 0);
        let st = st_with(FlowFilters {
            dir: FlowDir::Out,
            peer: None,
            port: Some(22),
            proto: None,
        });
        assert_eq!(
            flows_csv_url("fe80::1", &st, now),
            format!("{BASE}/hosts/fe80%3A%3A1/flows?{WIN}&dir=out&port=22&format=csv")
        );
        // The link of a loaded table reuses the table's own window, not a new clock.
        assert_eq!(
            flows_csv_for("10.0.0.1", "dataset=live&from=A&to=B&port=22"),
            format!("{BASE}/hosts/10.0.0.1/flows?dataset=live&from=A&to=B&port=22&format=csv")
        );
        let csv = flows_csv_url("10.0.0.1", &st_with(FlowFilters::default()), now);
        assert!(!csv.contains("cursor"));
        assert!(csv.ends_with("&format=csv"));
    }

    #[test]
    fn relative_window_follows_now() {
        let st = ViewState::default();
        let q = flows_query(&st, t(12, 0, 0));
        assert!(q.contains("from=2026-12-09T11:00:00.000Z"), "{q}");
    }

    #[test]
    fn load_more_appends_without_duplicates() {
        let a = row(0, "10.0.0.1", 1000, "10.0.0.2", 80);
        let b = row(1, "10.0.0.1", 1001, "10.0.0.2", 80);
        let c = row(2, "10.0.0.1", 1002, "10.0.0.2", 80);
        let mut l = FlowsList::first(
            "q".into(),
            Listing::Data(page(vec![a.clone(), b.clone()], Some("c1"))),
        );
        assert_eq!(l.next_cursor.as_deref(), Some("c1"));
        // The next page overlaps on `b` (same keyset boundary) and repeats `c` twice.
        let added = l.append("q", page(vec![b.clone(), c.clone(), c.clone()], Some("c2")));
        assert_eq!(added, Some(1));
        assert_eq!(l.rows, vec![a.clone(), b.clone(), c.clone()]);
        assert_eq!(l.next_cursor.as_deref(), Some("c2"));
        // The last page ends the list.
        assert_eq!(l.append("q", page(vec![], None)), Some(0));
        assert_eq!(l.next_cursor, None);
        // Same 5-tuple but another start time is another flow.
        let mut again = a.clone();
        again.ts_start = t(10, 5, 0);
        assert_ne!(flow_key(&a), flow_key(&again));
    }

    #[test]
    fn load_more_never_loops_on_a_repeated_cursor() {
        let a = row(0, "10.0.0.1", 1, "10.0.0.2", 80);
        let mut l = FlowsList::first("q".into(), Listing::Data(page(vec![a.clone()], Some("c1"))));
        assert_eq!(l.append("q", page(vec![a], Some("c1"))), Some(0));
        assert_eq!(l.next_cursor, None, "no progress: stop offering more");
    }

    #[test]
    fn a_stale_page_is_dropped_and_a_filter_change_resets_the_cursor() {
        let a = row(0, "10.0.0.1", 1, "10.0.0.2", 80);
        let b = row(1, "10.0.0.1", 2, "10.0.0.2", 80);
        let mut l = FlowsList::first(
            "tcp".into(),
            Listing::Data(page(vec![a.clone()], Some("c1"))),
        );
        // Filters changed while a "load more" was in flight.
        let new = FlowsList::first("udp".into(), Listing::Data(page(vec![b.clone()], None)));
        assert_eq!(new.next_cursor, None, "first page: no inherited cursor");
        assert_eq!(new.rows, vec![b.clone()]);
        // The late answer of the old query must not touch the new list.
        let mut cur = new.clone();
        assert_eq!(cur.append("tcp", page(vec![a.clone()], Some("c2"))), None);
        assert_eq!(cur, new);
        // And the old list is unchanged by the failed call.
        assert_eq!(l.append("tcp", page(vec![], None)), Some(0));
    }

    // --- row formatting ---------------------------------------------------------

    #[test]
    fn flow_cells_link_only_the_other_side() {
        let r = row(0, "10.0.1.42", 5000, "10.0.1.10", 445);
        let c = flow_cells(&r, "10.0.1.42");
        assert_eq!(c.len(), 9);
        assert_eq!(c[2], Cell::Strong("10.0.1.42:5000".into()));
        assert_eq!(
            c[3],
            Cell::Host("10.0.1.10".into(), "10.0.1.10:445".into(), None)
        );
        assert_eq!(c[6], Cell::Num("1 / 1".into()));
        assert_eq!(c[7], Cell::Num("10 o / 20 o".into()));
    }

    #[test]
    fn endpoints_bracket_ipv6_and_skip_missing_ports() {
        assert_eq!(fmt_endpoint("10.0.0.1", Some(443)), "10.0.0.1:443");
        assert_eq!(fmt_endpoint("fe80::1", Some(53)), "[fe80::1]:53");
        assert_eq!(fmt_endpoint("fe80::1", None), "fe80::1");
        assert_eq!(fmt_endpoint("10.0.0.1", None), "10.0.0.1");
    }

    #[test]
    fn durations_read_naturally() {
        let a = t(10, 0, 0);
        assert_eq!(fmt_duration(a, a), "< 1 s");
        assert_eq!(fmt_duration(a, a + Duration::seconds(41)), "41 s");
        assert_eq!(fmt_duration(a, a + Duration::seconds(125)), "2 min 05 s");
        assert_eq!(fmt_duration(a, a + Duration::seconds(3720)), "1 h 02 min");
        assert_eq!(fmt_duration(a + Duration::seconds(5), a), "< 1 s");
    }

    #[test]
    fn directions_have_glyph_and_word() {
        assert_eq!(dir_label(&Dir::Out), ("→", "sortant"));
        assert_eq!(dir_label(&Dir::In), ("←", "entrant"));
        assert_eq!(dir_label(&Dir::Both), ("↔", "les deux sens"));
    }

    #[test]
    fn neighbours_positions_are_cached_per_host() {
        let st = ViewState::default();
        assert_ne!(
            neighbours_cache_key("10.0.0.1", &st),
            neighbours_cache_key("10.0.0.2", &st)
        );
        assert!(neighbours_cache_key("10.0.0.1", &st).starts_with("hote|10.0.0.1|"));
    }

    #[test]
    fn fixture_is_a_valid_full_page() {
        let f = fixture();
        assert_eq!(parse_host_param(FIXTURE_IP).as_deref(), Some(FIXTURE_IP));
        let g = timeline_geom(&f.timeline.points, f.timeline.step_secs);
        assert_eq!(g.bars.len(), f.timeline.points.len());
        let keys: std::collections::HashSet<_> = f.flows.rows.iter().map(flow_key).collect();
        assert_eq!(keys.len(), f.flows.rows.len(), "unique flows");
        assert!(f.neighbours.nodes.len() > 1);
        assert!(
            f.alerts
                .iter()
                .map(|a| a.severity)
                .collect::<std::collections::HashSet<_>>()
                .len()
                == 3
        );
    }

    #[test]
    fn filter_drafts_are_validated_and_normalised() {
        assert_eq!(parse_peer_draft(""), Ok(None));
        assert_eq!(parse_peer_draft("  "), Ok(None));
        assert_eq!(parse_peer_draft("10.0.0.2"), Ok(Some("10.0.0.2".into())));
        assert_eq!(
            parse_peer_draft(" FE80:0:0:0:0:0:0:1 "),
            Ok(Some("fe80::1".into()))
        );
        assert_eq!(
            parse_peer_draft("::ffff:10.0.0.2"),
            Ok(Some("10.0.0.2".into()))
        );
        assert_eq!(parse_peer_draft("10.0.0"), Err(()));
        assert_eq!(parse_peer_draft("web"), Err(()));
        assert_eq!(parse_port_draft(""), Ok(None));
        assert_eq!(parse_port_draft(" 443 "), Ok(Some(443)));
        assert_eq!(parse_port_draft("0"), Ok(Some(0)));
        assert_eq!(parse_port_draft("65536"), Err(()));
        assert_eq!(parse_port_draft("-1"), Err(()));
        assert_eq!(parse_port_draft("80a"), Err(()));
        assert_eq!(parse_proto_draft(" TCP "), Some("TCP".into()));
        assert_eq!(parse_proto_draft("  "), None);
    }

    #[test]
    fn html_escapes_everything_untrusted() {
        assert_eq!(
            esc(r#"<a href="x">&'"#),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#39;"
        );
        let evil = r#"<img src=x onerror=alert(1)>"#;
        let h = html_table(
            "tbl",
            &[("Nom", false)],
            &[vec![Cell::Mono(evil.into())]],
            &ViewState::default(),
        );
        assert!(!h.contains("<img"), "{h}");
        assert!(h.contains("&lt;img"));
    }

    #[test]
    fn html_table_structure_links_and_alignment() {
        let st = ViewState::default();
        let rows = vec![vec![
            Cell::Host("fe80::1".into(), "[fe80::1]:53".into(), Some("gw".into())),
            Cell::Host("pas une ip".into(), "pas une ip".into(), None),
            Cell::Strong("10.0.0.1:1".into()),
            Cell::Badge(Tone::Crit, "Sévérité 1".into(), true),
            Cell::Dir("→", "sortant"),
            Cell::Exchange("SMB".into(), ("←", "entrant"), "10.0.0.9".into()),
            Cell::Num("1,00 Ko".into()),
            Cell::Text("a".into()),
        ]];
        let h = html_table("tbl x", &[("Pair", false), ("Octets", true)], &rows, &st);
        assert!(h.starts_with(r#"<table class="tbl x"><thead><tr><th scope="col">Pair</th><th scope="col" class="r">Octets</th></tr></thead><tbody><tr>"#), "{h}");
        assert!(h.ends_with("</tr></tbody></table>"));
        assert!(h.contains(r#"<a class="host-link mono" href="/netmap/hotes/fe80%3A%3A1" data-ip="fe80::1">[fe80::1]:53</a><span class="tbl__sub">gw</span>"#), "{h}");
        assert!(h.contains(r#"<span class="mono">pas une ip</span>"#));
        assert!(h.contains(r#"<td class="mono flow-self">10.0.0.1:1</td>"#));
        assert!(h.contains(r#"nmx-badge nmx-badge--crit nmx-badge--soft"><span class="nmx-badge__dot"></span>Sévérité 1</span>"#));
        assert!(
            h.contains(r#"<span aria-hidden="true">→</span><span class="sr-only">sortant</span>"#)
        );
        assert!(h.contains(r#"SMB <span aria-hidden="true">←</span>"#));
        assert!(h.contains(r#"<td class="r mono">1,00 Ko</td>"#));
        assert!(h.contains("<td>a</td>"));
        // Dataset and range ride along in host links.
        let st = ViewState {
            dataset: "rejeu".into(),
            ..ViewState::default()
        };
        let h = html_table(
            "t",
            &[("x", false)],
            &[vec![Cell::Host("10.0.0.1".into(), "10.0.0.1".into(), None)]],
            &st,
        );
        assert!(
            h.contains(r#"href="/netmap/hotes/10.0.0.1?d=rejeu""#),
            "{h}"
        );
    }

    #[test]
    fn host_links_use_the_canonical_ip() {
        let st = ViewState::default();
        let h = html_table(
            "t",
            &[("x", false)],
            &[vec![Cell::Host(
                "FE80:0:0:0:0:0:0:1".into(),
                "FE80:0:0:0:0:0:0:1".into(),
                None,
            )]],
            &st,
        );
        assert!(
            h.contains(r#"href="/netmap/hotes/fe80%3A%3A1" data-ip="fe80::1""#),
            "{h}"
        );
        let h = html_table(
            "t",
            &[("x", false)],
            &[vec![Cell::Host("::ffff:10.0.0.1".into(), "x".into(), None)]],
            &st,
        );
        assert!(h.contains(r#"data-ip="10.0.0.1""#), "{h}");
    }

    #[test]
    fn hostile_text_never_breaks_out_of_tags_or_attributes() {
        let payloads = [
            r#" onmouseover=x "#,
            r#"'><img src=x onerror=alert(1)>"#,
            r#"</td><script>x</script>"#,
            r#"" onmouseover="x"#,
        ];
        let st = ViewState::default();
        for p in payloads {
            let p = p.to_string();
            let cells = vec![
                Cell::Host("10.0.0.1".into(), p.clone(), Some(p.clone())),
                Cell::Host(p.clone(), p.clone(), Some(p.clone())),
                Cell::Text(p.clone()),
                Cell::Mono(p.clone()),
                Cell::Strong(p.clone()),
                Cell::Num(p.clone()),
                Cell::Badge(Tone::Warn, p.clone(), true),
                Cell::Exchange(p.clone(), ("→", "x"), p.clone()),
                Cell::Exchange("TCP".into(), ("→", "x"), "10.0.0.2".into()),
            ];
            let h = html_table("tbl", &[(p.as_str(), false)], &[cells], &st);
            for bad in ["<img", "<script", "</td><script"] {
                assert!(!h.contains(bad), "{bad} in {h}");
            }
            // Every `<` starts a known tag, and no tag holds a raw quote
            // other than the delimiters of our own attributes.
            let mut rest = h.as_str();
            while let Some(i) = rest.find('<') {
                rest = &rest[i + 1..];
                let end = rest.find('>').expect("closed tag");
                let tag = &rest[..end];
                let name: String = tag
                    .trim_start_matches('/')
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .collect();
                assert!(
                    ["table", "thead", "tbody", "tr", "th", "td", "a", "span"]
                        .contains(&name.as_str()),
                    "unexpected tag {tag} in {h}"
                );
                assert_eq!(
                    tag.matches('"').count() % 2,
                    0,
                    "odd quotes in <{tag}> of {h}"
                );
                assert!(!tag.contains('\''), "{tag}");
                rest = &rest[end + 1..];
            }
        }
    }

    #[test]
    fn raw_cards_decode_or_fail_on_their_own() {
        let ok: Load<Vec<u8>> = Load::Ready(serde_json::json!([1, 2])).and_then(decode);
        assert_eq!(ok, Load::Ready(vec![1, 2]));
        let bad: Load<Vec<u8>> = Load::Ready(serde_json::json!({"x": 1})).and_then(decode);
        assert!(matches!(bad, Load::Error(_)));
        let nf: Load<Vec<u8>> = Load::NotFound.and_then(decode);
        assert_eq!(nf, Load::NotFound);
        let l: Load<Listing<Vec<u8>>> =
            Load::Ready(serde_json::json!({"retained_days": 30})).and_then(decode_list);
        assert_eq!(l, Load::Ready(Listing::Raw(30)));
        let e: Load<Vec<u8>> = Load::Error("boom".into()).and_then(decode);
        assert_eq!(e, Load::Error("boom".into()));
    }
}
