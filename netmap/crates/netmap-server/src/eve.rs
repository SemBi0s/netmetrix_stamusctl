//! Parsing of one line of Suricata's `eve.json` into a typed [`Event`].

use std::borrow::Cow;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::net::parse_ip;

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid timestamp {0:?}")]
    Timestamp(String),
    #[error("invalid IP address {0:?}")]
    Ip(String),
    #[error("missing field `{0}`")]
    Missing(&'static str),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Flow(FlowEv),
    Dns(DnsEv),
    Tls(TlsEv),
    Http(HttpEv),
    File(FileEv),
    Arp(ArpEv),
    Alert(AlertEv),
}

impl Event {
    pub fn dataset(&self) -> &str {
        match self {
            Event::Flow(e) => &e.dataset,
            Event::Dns(e) => &e.dataset,
            Event::Tls(e) => &e.dataset,
            Event::Http(e) => &e.dataset,
            Event::File(e) => &e.dataset,
            Event::Arp(e) => &e.dataset,
            Event::Alert(e) => &e.dataset,
        }
    }

    pub fn ts(&self) -> DateTime<Utc> {
        match self {
            Event::Flow(e) => e.ts,
            Event::Dns(e) => e.ts,
            Event::Tls(e) => e.ts,
            Event::Http(e) => e.ts,
            Event::File(e) => e.ts,
            Event::Arp(e) => e.ts,
            Event::Alert(e) => e.ts,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FlowEv {
    pub dataset: String,
    pub ts: DateTime<Utc>,
    pub ts_start: DateTime<Utc>,
    pub ts_end: DateTime<Utc>,
    pub src_ip: u128,
    pub dst_ip: u128,
    pub flow_id: Option<u64>,
    pub src_port: Option<u16>,
    pub dst_port: Option<u16>,
    pub proto: String,
    pub app_proto: Option<String>,
    pub pkts_ts: u64,
    pub pkts_tc: u64,
    pub bytes_ts: u64,
    pub bytes_tc: u64,
    pub state: Option<String>,
    pub reason: Option<String>,
    pub alerted: bool,
    pub community_id: Option<String>,
    pub src_mac: Option<String>,
    pub dst_mac: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DnsEv {
    pub dataset: String,
    pub ts: DateTime<Utc>,
    pub src_ip: u128,
    pub dst_ip: u128,
    pub flow_id: Option<u64>,
    /// `query` or `answer`.
    pub dns_type: Option<String>,
    pub rrname: String,
    pub rrtype: Option<String>,
    pub rcode: Option<String>,
    /// rdata of A / AAAA / CNAME answers.
    pub answers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TlsEv {
    pub dataset: String,
    pub ts: DateTime<Utc>,
    pub src_ip: u128,
    pub dst_ip: u128,
    pub flow_id: Option<u64>,
    pub src_port: Option<u16>,
    pub dst_port: Option<u16>,
    pub sni: Option<String>,
    pub subject: Option<String>,
    pub issuer: Option<String>,
    pub version: Option<String>,
    pub ja3: Option<String>,
    pub ja3s: Option<String>,
    pub ja4: Option<String>,
    pub fingerprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HttpEv {
    pub dataset: String,
    pub ts: DateTime<Utc>,
    pub src_ip: u128,
    pub dst_ip: u128,
    pub flow_id: Option<u64>,
    pub src_port: Option<u16>,
    pub dst_port: Option<u16>,
    pub hostname: Option<String>,
    pub url: Option<String>,
    pub method: Option<String>,
    pub status: Option<u16>,
    pub content_type: Option<String>,
    pub user_agent: Option<String>,
    pub length: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileEv {
    pub dataset: String,
    pub ts: DateTime<Utc>,
    pub src_ip: u128,
    pub dst_ip: u128,
    pub flow_id: Option<u64>,
    pub src_port: Option<u16>,
    pub dst_port: Option<u16>,
    pub app_proto: Option<String>,
    pub filename: Option<String>,
    pub size: Option<u64>,
    pub magic: Option<String>,
    pub md5: Option<String>,
    pub sha256: Option<String>,
    pub state: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArpEv {
    pub dataset: String,
    pub ts: DateTime<Utc>,
    pub ip: u128,
    pub mac: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlertEv {
    pub dataset: String,
    pub ts: DateTime<Utc>,
    pub src_ip: u128,
    pub dst_ip: u128,
    pub flow_id: Option<u64>,
    pub src_port: Option<u16>,
    pub dst_port: Option<u16>,
    pub proto: Option<String>,
    pub app_proto: Option<String>,
    pub community_id: Option<String>,
    pub signature: String,
    pub signature_id: u64,
    pub gid: u64,
    pub rev: u64,
    pub severity: u8,
    pub category: Option<String>,
    pub action: Option<String>,
}

type S<'a> = Option<Cow<'a, str>>;

/// An embedded object, kept as raw JSON: only the one the event type needs
/// is decoded, so a malformed object of another type (an `alert` block on
/// a flow line, say) never rejects the line.
type Obj<'a> = Option<&'a RawValue>;

/// The top-level fields; objects stay raw until [`from_envelope`] decodes
/// the one it uses.
#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow)]
    timestamp: Option<Cow<'a, str>>,
    #[serde(borrow)]
    event_type: Option<Cow<'a, str>>,
    #[serde(borrow)]
    host: S<'a>,
    #[serde(borrow)]
    src_ip: S<'a>,
    #[serde(borrow)]
    dest_ip: S<'a>,
    flow_id: Option<u64>,
    src_port: Option<u16>,
    dest_port: Option<u16>,
    #[serde(borrow)]
    proto: S<'a>,
    #[serde(borrow)]
    app_proto: S<'a>,
    #[serde(borrow)]
    community_id: S<'a>,
    #[serde(borrow)]
    ether: Obj<'a>,
    #[serde(borrow)]
    flow: Obj<'a>,
    #[serde(borrow)]
    dns: Obj<'a>,
    #[serde(borrow)]
    tls: Obj<'a>,
    #[serde(borrow)]
    http: Obj<'a>,
    #[serde(borrow)]
    fileinfo: Obj<'a>,
    #[serde(borrow)]
    arp: Obj<'a>,
    #[serde(borrow)]
    alert: Obj<'a>,
}

/// Decodes the event's own object: missing or malformed rejects the line.
fn obj<'a, T: Deserialize<'a>>(raw: Obj<'a>, name: &'static str) -> Result<T, ParseError> {
    Ok(serde_json::from_str(req(raw, name)?.get())?)
}

/// Decodes an optional extra: malformed is the same as absent.
fn extra<'a, T: Deserialize<'a>>(raw: Obj<'a>) -> Option<T> {
    raw.and_then(|r| serde_json::from_str(r.get()).ok())
}

#[derive(Deserialize)]
struct Ether<'a> {
    #[serde(borrow, default)]
    src_macs: Vec<Cow<'a, str>>,
    #[serde(borrow, default)]
    dest_macs: Vec<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct FlowObj<'a> {
    #[serde(default)]
    pkts_toserver: u64,
    #[serde(default)]
    pkts_toclient: u64,
    #[serde(default)]
    bytes_toserver: u64,
    #[serde(default)]
    bytes_toclient: u64,
    #[serde(borrow)]
    start: S<'a>,
    #[serde(borrow)]
    end: S<'a>,
    #[serde(borrow)]
    state: S<'a>,
    #[serde(borrow)]
    reason: S<'a>,
    #[serde(default)]
    alerted: bool,
}

#[derive(Deserialize)]
struct DnsObj<'a> {
    #[serde(borrow, rename = "type")]
    kind: S<'a>,
    #[serde(borrow)]
    rrname: S<'a>,
    #[serde(borrow)]
    rrtype: S<'a>,
    #[serde(borrow)]
    rcode: S<'a>,
    /// Suricata 8 / DNS v2: one entry per answer record.
    #[serde(borrow, default)]
    answers: Vec<DnsAnswer<'a>>,
    /// Grouped format: record type -> rdata list.
    #[serde(borrow)]
    grouped: Option<DnsGrouped<'a>>,
    /// DNS v1: single answer per event.
    #[serde(borrow)]
    rdata: S<'a>,
}

#[derive(Deserialize)]
struct DnsAnswer<'a> {
    #[serde(borrow)]
    rrtype: S<'a>,
    #[serde(borrow)]
    rdata: S<'a>,
}

#[derive(Deserialize)]
struct DnsGrouped<'a> {
    #[serde(borrow, rename = "A", default)]
    a: Vec<Cow<'a, str>>,
    #[serde(borrow, rename = "AAAA", default)]
    aaaa: Vec<Cow<'a, str>>,
    #[serde(borrow, rename = "CNAME", default)]
    cname: Vec<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct TlsObj<'a> {
    #[serde(borrow)]
    sni: S<'a>,
    #[serde(borrow)]
    subject: S<'a>,
    #[serde(borrow)]
    issuerdn: S<'a>,
    #[serde(borrow)]
    version: S<'a>,
    #[serde(borrow)]
    fingerprint: S<'a>,
    #[serde(borrow)]
    ja3: Option<Hash<'a>>,
    #[serde(borrow)]
    ja3s: Option<Hash<'a>>,
    #[serde(borrow)]
    ja4: S<'a>,
}

#[derive(Deserialize)]
struct Hash<'a> {
    #[serde(borrow)]
    hash: S<'a>,
}

#[derive(Deserialize)]
struct HttpObj<'a> {
    #[serde(borrow)]
    hostname: S<'a>,
    #[serde(borrow)]
    url: S<'a>,
    #[serde(borrow)]
    http_method: S<'a>,
    status: Option<u16>,
    #[serde(borrow)]
    http_content_type: S<'a>,
    #[serde(borrow)]
    http_user_agent: S<'a>,
    length: Option<u64>,
}

#[derive(Deserialize)]
struct FileObj<'a> {
    #[serde(borrow)]
    filename: S<'a>,
    size: Option<u64>,
    #[serde(borrow)]
    magic: S<'a>,
    #[serde(borrow)]
    md5: S<'a>,
    #[serde(borrow)]
    sha256: S<'a>,
    #[serde(borrow)]
    state: S<'a>,
}

#[derive(Deserialize)]
struct ArpObj<'a> {
    #[serde(borrow)]
    src_ip: S<'a>,
    #[serde(borrow)]
    src_mac: S<'a>,
}

#[derive(Deserialize)]
struct AlertObj<'a> {
    #[serde(borrow)]
    signature: S<'a>,
    signature_id: Option<u64>,
    #[serde(default = "one")]
    gid: u64,
    #[serde(default)]
    rev: u64,
    #[serde(default = "three")]
    severity: u8,
    #[serde(borrow)]
    category: S<'a>,
    #[serde(borrow)]
    action: S<'a>,
}

fn one() -> u64 {
    1
}
fn three() -> u8 {
    3
}

fn own(s: &S<'_>) -> Option<String> {
    s.as_deref().map(str::to_owned)
}

fn parse_ts(s: &str) -> Result<DateTime<Utc>, ParseError> {
    DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f%z")
        .map(|d| d.with_timezone(&Utc))
        .map_err(|_| ParseError::Timestamp(s.to_owned()))
}

fn req_ts(s: &S<'_>, name: &'static str) -> Result<DateTime<Utc>, ParseError> {
    parse_ts(s.as_deref().ok_or(ParseError::Missing(name))?)
}

fn req_ip(s: &S<'_>, name: &'static str) -> Result<u128, ParseError> {
    let s = s.as_deref().ok_or(ParseError::Missing(name))?;
    parse_ip(s).ok_or_else(|| ParseError::Ip(s.to_owned()))
}

fn req<T>(v: Option<T>, name: &'static str) -> Result<T, ParseError> {
    v.ok_or(ParseError::Missing(name))
}

/// Parses one `eve.json` line. `Ok(None)` for event types we do not store.
/// `live_sensor` is the sensor name whose events belong to dataset `live`.
pub fn parse_line(line: &[u8], live_sensor: &str) -> Result<Option<Event>, ParseError> {
    parse_line_ts(line, live_sensor).map(|(ev, _)| ev)
}

/// Like [`parse_line`], also returning the line's timestamp when it comes
/// from the live sensor, whatever its type (`stats` included): the
/// collector's ingest lag is measured on every line it reads.
pub fn parse_line_ts(
    line: &[u8],
    live_sensor: &str,
) -> Result<(Option<Event>, Option<DateTime<Utc>>), ParseError> {
    let e: Envelope = serde_json::from_slice(line)?;
    let live = e.host.as_deref().is_none_or(|h| h == live_sensor);
    let ts = if live {
        e.timestamp.as_deref().and_then(|t| parse_ts(t).ok())
    } else {
        None
    };
    Ok((from_envelope(e, live_sensor)?, ts))
}

fn from_envelope(e: Envelope<'_>, live_sensor: &str) -> Result<Option<Event>, ParseError> {
    let kind = req(e.event_type.as_deref(), "event_type")?;
    if !matches!(
        kind,
        "flow" | "dns" | "tls" | "http" | "fileinfo" | "arp" | "alert"
    ) {
        return Ok(None);
    }
    let dataset = match e.host.as_deref() {
        None => "live".to_owned(),
        Some(h) if h == live_sensor => "live".to_owned(),
        Some(h) => h.to_owned(),
    };
    let ts = req_ts(&e.timestamp, "timestamp")?;

    if kind == "arp" {
        let a: ArpObj = obj(e.arp, "arp")?;
        return Ok(Some(Event::Arp(ArpEv {
            dataset,
            ts,
            ip: req_ip(&a.src_ip, "arp.src_ip")?,
            mac: req(own(&a.src_mac), "arp.src_mac")?,
        })));
    }

    let src_ip = req_ip(&e.src_ip, "src_ip")?;
    let dst_ip = req_ip(&e.dest_ip, "dest_ip")?;
    let (flow_id, src_port, dst_port) = (e.flow_id, e.src_port, e.dest_port);

    let ev = match kind {
        "flow" => {
            let f: FlowObj = obj(e.flow, "flow")?;
            let ether: Option<Ether> = extra(e.ether);
            Event::Flow(FlowEv {
                dataset,
                ts,
                ts_start: req_ts(&f.start, "flow.start")?,
                ts_end: req_ts(&f.end, "flow.end")?,
                src_ip,
                dst_ip,
                flow_id,
                src_port,
                dst_port,
                proto: req(own(&e.proto), "proto")?,
                app_proto: own(&e.app_proto),
                pkts_ts: f.pkts_toserver,
                pkts_tc: f.pkts_toclient,
                bytes_ts: f.bytes_toserver,
                bytes_tc: f.bytes_toclient,
                state: own(&f.state),
                reason: own(&f.reason),
                alerted: f.alerted,
                community_id: own(&e.community_id),
                src_mac: ether
                    .as_ref()
                    .and_then(|x| x.src_macs.first())
                    .map(|m| m.to_string()),
                dst_mac: ether
                    .as_ref()
                    .and_then(|x| x.dest_macs.first())
                    .map(|m| m.to_string()),
            })
        }
        "dns" => {
            let d: DnsObj = obj(e.dns, "dns")?;
            let mut answers = Vec::new();
            for a in &d.answers {
                if matches!(a.rrtype.as_deref(), Some("A" | "AAAA" | "CNAME"))
                    && let Some(r) = a.rdata.as_deref()
                {
                    answers.push(r.to_owned());
                }
            }
            // Suricata 7/8 (DNS v2) write the same records in `answers` and
            // `grouped` by default: read `grouped` only without `answers`.
            if d.answers.is_empty()
                && let Some(g) = &d.grouped
            {
                answers.extend(
                    g.a.iter()
                        .chain(&g.aaaa)
                        .chain(&g.cname)
                        .map(|s| s.to_string()),
                );
            }
            if d.answers.is_empty()
                && d.grouped.is_none()
                && matches!(d.rrtype.as_deref(), Some("A" | "AAAA" | "CNAME"))
                && let Some(r) = d.rdata.as_deref()
            {
                answers.push(r.to_owned());
            }
            Event::Dns(DnsEv {
                dataset,
                ts,
                src_ip,
                dst_ip,
                flow_id,
                dns_type: own(&d.kind),
                rrname: own(&d.rrname).unwrap_or_default(),
                rrtype: own(&d.rrtype),
                rcode: own(&d.rcode),
                answers,
            })
        }
        "tls" => {
            let t: TlsObj = obj(e.tls, "tls")?;
            Event::Tls(TlsEv {
                dataset,
                ts,
                src_ip,
                dst_ip,
                flow_id,
                src_port,
                dst_port,
                sni: own(&t.sni),
                subject: own(&t.subject),
                issuer: own(&t.issuerdn),
                version: own(&t.version),
                ja3: t.ja3.as_ref().and_then(|h| own(&h.hash)),
                ja3s: t.ja3s.as_ref().and_then(|h| own(&h.hash)),
                ja4: own(&t.ja4),
                fingerprint: own(&t.fingerprint),
            })
        }
        "http" => {
            let h: HttpObj = obj(e.http, "http")?;
            Event::Http(http_ev(
                dataset, ts, src_ip, dst_ip, flow_id, src_port, dst_port, &h,
            ))
        }
        "fileinfo" => {
            let f: FileObj = obj(e.fileinfo, "fileinfo")?;
            Event::File(FileEv {
                dataset,
                ts,
                src_ip,
                dst_ip,
                flow_id,
                src_port,
                dst_port,
                app_proto: own(&e.app_proto),
                filename: own(&f.filename),
                size: f.size,
                magic: own(&f.magic),
                md5: own(&f.md5),
                sha256: own(&f.sha256),
                state: own(&f.state),
            })
        }
        _ => {
            let a: AlertObj = obj(e.alert, "alert")?;
            Event::Alert(AlertEv {
                dataset,
                ts,
                src_ip,
                dst_ip,
                flow_id,
                src_port,
                dst_port,
                proto: own(&e.proto),
                app_proto: own(&e.app_proto),
                community_id: own(&e.community_id),
                signature: req(own(&a.signature), "alert.signature")?,
                signature_id: req(a.signature_id, "alert.signature_id")?,
                gid: a.gid,
                rev: a.rev,
                severity: a.severity,
                category: own(&a.category),
                action: own(&a.action),
            })
        }
    };
    Ok(Some(ev))
}

#[allow(clippy::too_many_arguments)]
fn http_ev(
    dataset: String,
    ts: DateTime<Utc>,
    src_ip: u128,
    dst_ip: u128,
    flow_id: Option<u64>,
    src_port: Option<u16>,
    dst_port: Option<u16>,
    h: &HttpObj<'_>,
) -> HttpEv {
    HttpEv {
        dataset,
        ts,
        src_ip,
        dst_ip,
        flow_id,
        src_port,
        dst_port,
        hostname: own(&h.hostname),
        url: own(&h.url),
        method: own(&h.http_method),
        status: h.status,
        content_type: own(&h.http_content_type),
        user_agent: own(&h.http_user_agent),
        length: h.length,
    }
}
