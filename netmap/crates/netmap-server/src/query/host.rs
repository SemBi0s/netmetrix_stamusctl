//! Host page queries (spec §5.5 `/hosts/{ip}…`, §5.6 host page).
//!
//! Same rules as the dashboards (see the [module docs](super)): inputs
//! validated first, one read transaction per call, [`scan_sql`] for every
//! table read (rollups and raw), bounded by day and by bucket / timestamp,
//! every user value bound as a parameter.
//!
//! - Totals, timeline, peers, services and neighbours read the rollups
//!   (host rollups when no proto/port filter applies, conversation rollups
//!   otherwise).
//! - Names contacted, alerts, files and flows read the raw tables. On the
//!   live dataset, a range starting more than [`Params::raw_days`] ago
//!   answers [`RawOr::Notice`] instead (the raw rows are gone). Replays keep
//!   their raw rows for their whole life.
//! - The flow table ignores the global `proto` / `port` of [`Params`]: it
//!   has its own [`FlowFilter`] (the web sends the table's filters only).

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

use chrono::{DateTime, DurationRound, SecondsFormat, TimeDelta, Utc};
use duckdb::types::Value;
use duckdb::{Connection, OptionalExt, params, params_from_iter};
use netmap_types::{
    AlertSeen, Dir, FileSeen, FlowPage, FlowRow, GraphEdge, GraphNode, GraphResponse, HostServices,
    HostSummary, NameSeen, Peer, RawNotice, ServiceUse, TimelinePoint, TimelineResponse,
};
use serde::Serialize;

use super::{
    FOLDED_EXTERNAL, FOLDED_EXTERNAL_LABEL, FOLDED_INTERNAL, FOLDED_INTERNAL_LABEL, Family, Grain,
    Params, QResult, QueryError, Span, Sql, alerted, best_names, check_params, check_proto,
    from_micros, internal_pred, ip_val, label_for, proto_pred, rollup_rows, rollup_rows_in,
    service_label, ts,
};
use crate::net::{Networks, ip_text};
use crate::store::scan_sql;

/// Peers returned by [`host_peers`]: 1..=200.
pub const MAX_PEERS: usize = 200;
/// Hosts in [`host_neighbours`]: 10..=300.
pub const MIN_NEIGHBOURS: usize = 10;
pub const MAX_NEIGHBOURS: usize = 300;
/// Names, alerts and files: at most 500 (default 100).
pub const MAX_LIST: usize = 500;
pub const DEFAULT_LIST: usize = 100;
/// Flow page size (fixed; the client never asks for more).
pub const FLOW_PAGE: usize = 200;
/// Rows of one CSV export; a French comment line says when it is cut.
pub const CSV_MAX_ROWS: usize = 1_000_000;
/// Names shown in the summary header.
const SUMMARY_NAMES: usize = 10;
/// Services per peer / neighbour edge.
const PEER_SERVICES: usize = 3;
/// Services listed per side (client / server) in [`host_services`].
const MAX_SERVICES: usize = 100;
/// Top-talker ranks shown (same as the graph's).
const RANKED: u64 = 10;

/// CSV header (French, `;`-separated).
pub const CSV_HEADER: &str = "Début;Fin;Source;Port src;Destination;Port dst;Proto;App;\
                              Paquets →;Paquets ←;Octets →;Octets ←;État";

/// A raw-backed list: its data, or the notice that the raw rows of the range
/// are no longer kept. Serialises as the bare data or as exactly
/// `{"retained_days": n}` (what the web's `Listing` decodes).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum RawOr<T> {
    Data(T),
    Notice(RawNotice),
}

impl<T> RawOr<T> {
    /// The data; panics on a notice (tests).
    pub fn unwrap_data(self) -> T {
        match self {
            RawOr::Data(d) => d,
            RawOr::Notice(n) => panic!("raw notice: {n:?}"),
        }
    }
}

/// Filters of the flow table (web keys `fd`, `fp`, `fo`, `fr`; API keys
/// `dir`, `peer`, `port`, `proto`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FlowFilter {
    /// `Out`: the host is the source; `In`: the destination; `Both` or
    /// `None`: either.
    pub dir: Option<Dir>,
    /// The other end of the flow.
    pub peer: Option<u128>,
    /// Source or destination port.
    pub port: Option<u16>,
    /// Case-insensitive; `ICMP` also matches IPv6-ICMP.
    pub proto: Option<String>,
}

// ---------------------------------------------------------------------------
// Summary.

/// Header and KPIs of `ip`, or `None` if the host was never seen in the
/// dataset (no `hosts` row: the API answers 404).
///
/// - `first_seen` / `last_seen`, MAC and vendor: the host's whole life in
///   the dataset; every other field: the range.
/// - `rank`: its top-talker rank (bytes in + out, ties by IP) when in the
///   top 10, as on the graph.
/// - Deltas: against the previous window of equal length, `None` when that
///   window has no traffic.
/// - `network`: the group label for an internal host (named network, else
///   its /24 or /64), `None` for an external one.
pub fn host_summary(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    nets: &Networks,
    ip: u128,
) -> QResult<Option<HostSummary>> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    let row = tx
        .query_row(
            "SELECT epoch_us(first_seen), epoch_us(last_seen), mac, mac_vendor \
             FROM hosts WHERE dataset = ? AND ip = ?",
            params![p.dataset, ip_val(ip)],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((first, last, mac, mac_vendor)) = row else {
        return Ok(None);
    };

    // Rank and own totals, from every host's totals in the range.
    let mut q = Sql::new("WITH ");
    q.append(&ends(&tx, data_dir, p, None)?);
    q.push(
        ", tot AS (SELECT ip, SUM(o) AS o, SUM(i) AS i, SUM(fo) AS fo, SUM(fi) AS fi \
         FROM x GROUP BY ip) \
         SELECT me.o::UBIGINT, me.i::UBIGINT, me.fo::UBIGINT, me.fi::UBIGINT, \
         (SELECT count(*) FROM tot AS t2 WHERE t2.o + t2.i > me.o + me.i \
          OR (t2.o + t2.i = me.o + me.i AND t2.ip < me.ip))::UBIGINT \
         FROM tot AS me WHERE me.ip = ",
    );
    q.bind(ip_val(ip));
    let cur = q
        .rows(&tx, |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, u64>(1)?,
                r.get::<_, u64>(2)?,
                r.get::<_, u64>(3)?,
                r.get::<_, u64>(4)?,
            ))
        })?
        .into_iter()
        .next();
    let (bytes_out, bytes_in, flows_out, flows_in) =
        cur.map_or((0, 0, 0, 0), |(o, i, fo, fi, _)| (o, i, fo, fi));
    let rank = cur
        .map(|c| c.4 + 1)
        .filter(|r| *r <= RANKED)
        .map(|r| r as u32);

    // The previous window of equal length.
    let prev = Params {
        from: p.from - (p.to - p.from),
        to: p.from,
        ..p.clone()
    };
    let mut q = Sql::new("WITH ");
    q.append(&ends(&tx, data_dir, &prev, Some(ip))?);
    q.push(" SELECT COALESCE(SUM(o), 0)::UBIGINT, COALESCE(SUM(i), 0)::UBIGINT FROM x WHERE ip = ");
    q.bind(ip_val(ip));
    let (prev_out, prev_in) = q
        .rows(&tx, |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?)))?
        .into_iter()
        .next()
        .unwrap_or((0, 0));

    // Distinct peers, internal and external.
    let mut q = Sql::new("WITH s AS (");
    q.append(&rollup_rows(
        &tx,
        data_dir,
        p,
        Family::Conv,
        Some(&host_pred(ip)),
    )?);
    q.push("), pr AS (SELECT DISTINCT CASE WHEN src_ip = ")
        .bind(ip_val(ip));
    q.push(" THEN dst_ip ELSE src_ip END AS peer FROM s) SELECT count(*) FILTER (WHERE ")
        .append(&internal_pred("peer", nets));
    q.push(")::UBIGINT, count(*) FILTER (WHERE NOT ")
        .append(&internal_pred("peer", nets));
    q.push(")::UBIGINT FROM pr WHERE peer <> ").bind(ip_val(ip));
    let (peers_internal, peers_external) = q
        .rows(&tx, |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?)))?
        .into_iter()
        .next()
        .unwrap_or((0, 0));

    // Names this host is known by (most seen first).
    let mut q = Sql::new("SELECT name FROM host_names WHERE dataset = ");
    q.bind(Value::Text(p.dataset.clone()));
    q.push(" AND ip = ").bind(ip_val(ip));
    q.push(" GROUP BY name ORDER BY SUM(count) DESC, max(last_seen) DESC, name LIMIT ");
    q.bind(Value::UBigInt(SUMMARY_NAMES as u64));
    let names = q.rows(&tx, |r| r.get::<_, String>(0))?;
    let label = best_names(&tx, &p.dataset, &[ip])?;

    let internal = nets.is_internal(ip);
    Ok(Some(HostSummary {
        ip: ip_text(ip),
        label: label_for(ip, &label),
        names,
        mac,
        mac_vendor,
        network: internal.then(|| nets.group_for(ip).label()),
        internal,
        first_seen: from_micros(first),
        last_seen: from_micros(last),
        rank,
        bytes_out,
        bytes_in,
        flows_out,
        flows_in,
        peers_internal,
        peers_external,
        delta_out_pct: delta(bytes_out, prev_out),
        delta_in_pct: delta(bytes_in, prev_in),
    }))
}

fn delta(cur: u64, prev: u64) -> Option<f64> {
    (prev > 0).then(|| (cur as f64 - prev as f64) / prev as f64 * 100.0)
}

/// `(src_ip = ? OR dst_ip = ?)`.
fn host_pred(ip: u128) -> Sql {
    let mut s = Sql::new("(src_ip = ");
    s.bind(ip_val(ip)).push(" OR dst_ip = ").bind(ip_val(ip));
    s.push(")");
    s
}

/// CTEs (without `WITH`) ending in `x(ip, o, i, fo, fi, bucket)`: bytes
/// sent / received and flows out / in per host and bucket. Host rollups
/// without a filter, else both ends of the filtered conversations. `only`
/// restricts the reads to one host's rows (the caller still filters `x` on
/// `ip`: the other end of its conversations is in `x` too).
fn ends(c: &Connection, data_dir: &Path, p: &Params, only: Option<u128>) -> QResult<Sql> {
    ends_in(c, data_dir, p, p.reads(), only)
}

fn ends_in(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    reads: Vec<(Grain, Vec<Span>)>,
    only: Option<u128>,
) -> QResult<Sql> {
    let mut q = Sql::default();
    if p.filtered() {
        let extra = only.map(host_pred);
        q.push("s AS (").append(&rollup_rows_in(
            c,
            data_dir,
            p,
            Family::Conv,
            reads,
            extra.as_ref(),
        )?);
        q.push(
            "), x AS (SELECT src_ip AS ip, bytes_ts AS o, bytes_tc AS i, flows AS fo, \
             0::UBIGINT AS fi, bucket FROM s UNION ALL \
             SELECT dst_ip, bytes_tc, bytes_ts, 0::UBIGINT, flows, bucket FROM s)",
        );
    } else {
        let extra = only.map(|ip| {
            let mut s = Sql::new("ip = ");
            s.bind(ip_val(ip));
            s
        });
        q.push(
            "x AS (SELECT ip, bytes_out AS o, bytes_in AS i, flows_out AS fo, \
             flows_in AS fi, bucket FROM (",
        )
        .append(&rollup_rows_in(
            c,
            data_dir,
            p,
            Family::Host,
            reads,
            extra.as_ref(),
        )?);
        q.push("))");
    }
    Ok(q)
}

// ---------------------------------------------------------------------------
// Timeline.

/// Timeline step for a range: 1 min up to 2 h, 5 min up to 24 h, 1 h up to
/// 7 days, 1 day beyond (spec §5.5).
pub fn timeline_step(from: DateTime<Utc>, to: DateTime<Utc>) -> TimeDelta {
    let len = to - from;
    if len <= TimeDelta::hours(2) {
        TimeDelta::minutes(1)
    } else if len <= TimeDelta::hours(24) {
        TimeDelta::minutes(5)
    } else if len <= TimeDelta::days(7) {
        TimeDelta::hours(1)
    } else {
        TimeDelta::days(1)
    }
}

/// Rollup reads: (grain, disjoint bucket ranges).
pub(crate) type Reads = Vec<(Grain, Vec<Span>)>;

/// The timeline grid of `p`: its step ([`timeline_step`], raised to 1 h on
/// the live dataset when `from` is older than the minute retention), the
/// first bucket (`from` truncated to the step) and the rollup reads covering
/// `[first bucket, to)` (minute rollups for sub-hour steps, hours beyond).
pub(crate) fn timeline_grid(p: &Params) -> (TimeDelta, DateTime<Utc>, Reads) {
    let mut step = timeline_step(p.from, p.to);
    let minutes_gone =
        p.dataset == "live" && p.from < p.now - TimeDelta::days(i64::from(p.minute_days));
    if step < TimeDelta::hours(1) && minutes_gone {
        step = TimeDelta::hours(1);
    }
    let start = p.from.duration_trunc(step).unwrap_or(p.from);
    let grain = if step < TimeDelta::hours(1) {
        Grain::Minute
    } else {
        Grain::Hour
    };
    (step, start, vec![(grain, vec![(start, p.to)])])
}

/// Bytes out / in of `ip` per step ([`timeline_step`]), every bucket of the
/// range present (zeros where nothing happened). Buckets are aligned on
/// multiples of the step since the epoch (UTC days for 1 day), from the one
/// holding `from` to the last one starting before `to`.
///
/// Sub-hour steps read the minute rollups only. On the live dataset, when
/// `from` is older than the minute retention, the step becomes 1 h (only
/// hour rollups are left).
pub fn host_timeline(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    ip: u128,
) -> QResult<TimelineResponse> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    let (step, start, reads) = timeline_grid(p);
    let step_us = step.num_microseconds().unwrap_or(60_000_000);
    let mut q = Sql::new("WITH ");
    q.append(&ends_in(&tx, data_dir, p, reads, Some(ip))?);
    q.push(" SELECT epoch_us(bucket) // ")
        .bind(Value::BigInt(step_us));
    q.push(" AS k, SUM(o)::UBIGINT, SUM(i)::UBIGINT FROM x WHERE ip = ")
        .bind(ip_val(ip));
    q.push(" GROUP BY k");
    let sums: HashMap<i64, (u64, u64)> = q
        .rows(&tx, |r| {
            Ok((
                r.get::<_, i64>(0)?,
                (r.get::<_, u64>(1)?, r.get::<_, u64>(2)?),
            ))
        })?
        .into_iter()
        .collect();
    let mut points = Vec::new();
    let mut t = start;
    while t < p.to {
        let k = t.timestamp_micros() / step_us;
        let (bytes_out, bytes_in) = sums.get(&k).copied().unwrap_or((0, 0));
        points.push(TimelinePoint {
            t,
            bytes_out,
            bytes_in,
        });
        t += step;
    }
    Ok(TimelineResponse {
        step_secs: step.num_seconds() as u32,
        points,
    })
}

// ---------------------------------------------------------------------------
// Peers, neighbours, services.

/// One side of the exchanges with a peer (or a folded group of peers).
#[derive(Default)]
struct Side {
    bytes: u64,
    flows: u64,
    /// Bytes per service label.
    services: HashMap<String, u64>,
}

#[derive(Default)]
struct Exchange {
    /// The host is the source.
    out: Side,
    /// The peer is the source.
    inb: Side,
}

impl Exchange {
    fn bytes(&self) -> u64 {
        self.out.bytes + self.inb.bytes
    }
}

/// Top `n` labels of `services` by bytes (ties by label).
fn top_services<'a>(sides: impl IntoIterator<Item = &'a Side>, n: usize) -> Vec<String> {
    let mut by_label: HashMap<&str, u64> = HashMap::new();
    for s in sides {
        for (l, b) in &s.services {
            *by_label.entry(l).or_default() += b;
        }
    }
    let mut v: Vec<(&str, u64)> = by_label.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    v.into_iter().take(n).map(|(l, _)| l.to_owned()).collect()
}

/// The top `limit` peers of `ip` by bytes (ties by IP) with their exchanges,
/// and, with `fold`, the other peers summed per side (internal, external).
#[allow(clippy::type_complexity)]
fn exchanges(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    ip: u128,
    limit: usize,
    fold: Option<&Networks>,
) -> QResult<(Vec<(u128, Exchange)>, [Exchange; 2])> {
    let mut q = Sql::new("WITH s AS (");
    q.append(&rollup_rows(
        c,
        data_dir,
        p,
        Family::Conv,
        Some(&host_pred(ip)),
    )?);
    q.push("), x AS (SELECT CASE WHEN src_ip = ")
        .bind(ip_val(ip));
    q.push(" THEN dst_ip ELSE src_ip END AS peer, src_ip = ")
        .bind(ip_val(ip));
    q.push(
        " AS out, proto, dst_port, app_proto, bytes_ts + bytes_tc AS b, flows \
         FROM s WHERE src_ip <> dst_ip), \
         top AS (SELECT peer FROM x GROUP BY peer ORDER BY SUM(b) DESC, peer LIMIT ",
    );
    q.bind(Value::UBigInt(limit as u64));
    q.push(
        ") SELECT 0 AS tag, x.peer, x.out, x.proto, x.dst_port, x.app_proto, \
         SUM(x.b)::UBIGINT, SUM(x.flows)::UBIGINT FROM x SEMI JOIN top ON x.peer = top.peer \
         GROUP BY x.peer, x.out, x.proto, x.dst_port, x.app_proto",
    );
    if let Some(nets) = fold {
        q.push(" UNION ALL SELECT 1, CASE WHEN ")
            .append(&internal_pred("x.peer", nets));
        q.push(
            " THEN 1 ELSE 0 END::UHUGEINT, x.out, x.proto, x.dst_port, x.app_proto, \
             SUM(x.b)::UBIGINT, SUM(x.flows)::UBIGINT FROM x ANTI JOIN top ON x.peer = top.peer \
             GROUP BY ALL",
        );
    }
    type Row = (
        i32,
        u128,
        bool,
        Option<String>,
        Option<u16>,
        Option<String>,
        u64,
        u64,
    );
    let rows: Vec<Row> = q.rows(c, |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
            r.get(6)?,
            r.get(7)?,
        ))
    })?;
    let mut peers: HashMap<u128, Exchange> = HashMap::new();
    let mut folded: [Exchange; 2] = Default::default();
    for (tag, peer, out, proto, port, app, b, f) in rows {
        let ex = if tag == 0 {
            peers.entry(peer).or_default()
        } else {
            &mut folded[peer as usize]
        };
        let side = if out { &mut ex.out } else { &mut ex.inb };
        side.bytes += b;
        side.flows += f;
        let label = service_label(&proto.unwrap_or_default(), port, app.as_deref());
        *side.services.entry(label).or_default() += b;
    }
    let mut peers: Vec<(u128, Exchange)> = peers.into_iter().collect();
    peers.sort_by(|a, b| b.1.bytes().cmp(&a.1.bytes()).then(a.0.cmp(&b.0)));
    Ok((peers, folded))
}

fn dir_of(ex: &Exchange) -> Dir {
    match (ex.out.flows > 0, ex.inb.flows > 0) {
        (true, true) => Dir::Both,
        (false, true) => Dir::In,
        _ => Dir::Out,
    }
}

/// Top `limit` (clamped to 1..=200) peers of `ip` by bytes exchanged (ties
/// by IP), with the direction and the top 3 services (by summed bytes per
/// label). Self-flows are not peers.
pub fn host_peers(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    ip: u128,
    limit: usize,
) -> QResult<Vec<Peer>> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    let (peers, _) = exchanges(&tx, data_dir, p, ip, limit.clamp(1, MAX_PEERS), None)?;
    let ips: Vec<u128> = peers.iter().map(|(ip, _)| *ip).collect();
    let names = best_names(&tx, &p.dataset, &ips)?;
    Ok(peers
        .into_iter()
        .map(|(peer, ex)| Peer {
            ip: ip_text(peer),
            label: label_for(peer, &names),
            dir: dir_of(&ex),
            services: top_services([&ex.out, &ex.inb], PEER_SERVICES),
            bytes: ex.bytes(),
            flows: ex.out.flows + ex.inb.flows,
        })
        .collect())
}

/// Ego graph of `ip`: the host, its top `limit - 1` peers (`limit` clamped
/// to 10..=300) and the rest folded into `autres:internal` /
/// `autres:external`. Edges are directed (client → server), host ↔ peer
/// only, each with its top 3 services. Node bytes: exchanged with the host
/// (the host's own: its total). No ranks; `alerted` as on the graph.
pub fn host_neighbours(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    nets: &Networks,
    ip: u128,
    limit: usize,
) -> QResult<GraphResponse> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    let limit = limit.clamp(MIN_NEIGHBOURS, MAX_NEIGHBOURS);
    let (peers, folded) = exchanges(&tx, data_dir, p, ip, limit - 1, Some(nets))?;
    let mut ips: Vec<u128> = peers.iter().map(|(ip, _)| *ip).collect();
    ips.push(ip);
    let names = best_names(&tx, &p.dataset, &ips)?;
    let alerts = alerted(&tx, data_dir, p, &ips)?;
    let me = ip_text(ip);
    let total: u64 = peers.iter().map(|(_, e)| e.bytes()).sum::<u64>()
        + folded.iter().map(Exchange::bytes).sum::<u64>();
    let mut nodes = vec![GraphNode {
        id: me.clone(),
        label: label_for(ip, &names),
        bytes: total,
        rank: None,
        internal: nets.is_internal(ip),
        alerted: alerts.contains(&ip),
    }];
    let mut edges = Vec::new();
    let mut add_edges = |id: &str, ex: &Exchange| {
        for (side, out) in [(&ex.out, true), (&ex.inb, false)] {
            if side.flows == 0 && side.bytes == 0 {
                continue;
            }
            let (src, dst) = if out {
                (me.clone(), id.to_owned())
            } else {
                (id.to_owned(), me.clone())
            };
            edges.push(GraphEdge {
                src,
                dst,
                bytes: side.bytes,
                flows: side.flows,
                services: top_services([side], PEER_SERVICES),
            });
        }
    };
    for (peer, ex) in &peers {
        let id = ip_text(*peer);
        add_edges(&id, ex);
        nodes.push(GraphNode {
            id,
            label: label_for(*peer, &names),
            bytes: ex.bytes(),
            rank: None,
            internal: nets.is_internal(*peer),
            alerted: alerts.contains(peer),
        });
    }
    for (internal, ex) in [(true, &folded[1]), (false, &folded[0])] {
        if ex.out.flows + ex.inb.flows == 0 && ex.bytes() == 0 {
            continue;
        }
        let (id, label) = if internal {
            (FOLDED_INTERNAL, FOLDED_INTERNAL_LABEL)
        } else {
            (FOLDED_EXTERNAL, FOLDED_EXTERNAL_LABEL)
        };
        add_edges(id, ex);
        nodes.push(GraphNode {
            id: id.into(),
            label: label.into(),
            bytes: ex.bytes(),
            rank: None,
            internal,
            alerted: false,
        });
    }
    edges.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| (&a.src, &a.dst).cmp(&(&b.src, &b.dst)))
    });
    Ok(GraphResponse {
        nodes,
        edges_total: edges.len() as u64,
        edges,
        edges_truncated: false,
    })
}

/// Services `ip` used as a client (it is the source) and answered as a
/// server (it is the destination), by label, bytes descending; at most 100
/// per side. Ranked in SQL on `(proto, dst_port, app_proto)` rows first
/// (300 per side), so a label split over many rows beyond that cut (a port
/// scan) is approximate.
pub fn host_services(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    ip: u128,
) -> QResult<HostServices> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    let mut q = Sql::new("WITH s AS (");
    q.append(&rollup_rows(
        &tx,
        data_dir,
        p,
        Family::Conv,
        Some(&host_pred(ip)),
    )?);
    q.push("), g AS (SELECT src_ip = ").bind(ip_val(ip));
    q.push(
        " AS client, proto, dst_port, app_proto, bytes_ts + bytes_tc AS b, flows \
         FROM s WHERE src_ip <> dst_ip) \
         SELECT client, proto, dst_port, app_proto, SUM(b)::UBIGINT AS b, SUM(flows)::UBIGINT \
         FROM g GROUP BY client, proto, dst_port, app_proto \
         QUALIFY row_number() OVER (PARTITION BY client ORDER BY SUM(b) DESC, proto, dst_port) \
         <= 300",
    );
    let rows = q.rows(&tx, |r| {
        Ok((
            r.get::<_, bool>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<u16>>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, u64>(4)?,
            r.get::<_, u64>(5)?,
        ))
    })?;
    let mut sides: [HashMap<String, (u64, u64)>; 2] = Default::default();
    for (client, proto, port, app, b, f) in rows {
        let e = sides[usize::from(client)]
            .entry(service_label(&proto, port, app.as_deref()))
            .or_default();
        e.0 += b;
        e.1 += f;
    }
    let list = |m: HashMap<String, (u64, u64)>| {
        let mut v: Vec<ServiceUse> = m
            .into_iter()
            .map(|(service, (bytes, flows))| ServiceUse {
                service,
                bytes,
                flows,
            })
            .collect();
        v.sort_by(|a, b| {
            b.bytes
                .cmp(&a.bytes)
                .then_with(|| a.service.cmp(&b.service))
        });
        v.truncate(MAX_SERVICES);
        v
    };
    let [server, client] = sides;
    Ok(HostServices {
        as_client: list(client),
        as_server: list(server),
    })
}

// ---------------------------------------------------------------------------
// Raw-backed lists.

/// The notice when the range starts beyond the live raw retention, with one
/// day of grace: a range exactly as long as the retention (`-30d`, `now`
/// read a moment later) keeps its data; the oldest rows are simply gone.
fn raw_notice(p: &Params) -> Option<RawNotice> {
    let limit = TimeDelta::days(i64::from(p.raw_days) + 1);
    (p.dataset == "live" && p.from < p.now - limit).then_some(RawNotice {
        retained_days: p.raw_days,
    })
}

/// `SELECT <cols> FROM <raw table scan> WHERE <ts_col> in [from, to) AND
/// <pred>`, the scan bounded by the days of `[from, to)`.
#[allow(clippy::too_many_arguments)]
fn raw_rows(
    c: &Connection,
    data_dir: &Path,
    dataset: &str,
    table: &str,
    ts_col: &str,
    cols: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    pred: &Sql,
) -> QResult<Sql> {
    let day_to = (to - TimeDelta::microseconds(1)).date_naive();
    let (scan, params) = scan_sql(c, data_dir, table, dataset, from.date_naive(), day_to)?;
    let mut s = Sql {
        text: format!("SELECT {cols} FROM ({scan}) AS r WHERE {ts_col} >= "),
        params,
    };
    s.bind(ts(from))
        .push(&format!(" AND {ts_col} < "))
        .bind(ts(to));
    s.push(" AND ").append(pred);
    Ok(s)
}

fn list_limit(limit: Option<usize>) -> u64 {
    limit.unwrap_or(DEFAULT_LIST).clamp(1, MAX_LIST) as u64
}

/// Names `ip` contacted in the range: DNS names it asked (queries it sent;
/// answers it received count only for names with no logged query), TLS SNI
/// and HTTP hostnames where it is the client. Names are normalised
/// (trimmed, lower case, no final dot) and de-duplicated per (name,
/// source) with their counts; most counted first, at most `limit` (default
/// 100, ≤ 500).
pub fn host_names(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    ip: u128,
    limit: Option<usize>,
) -> QResult<RawOr<Vec<NameSeen>>> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    if let Some(n) = raw_notice(p) {
        return Ok(RawOr::Notice(n));
    }
    let ipv = || ip_val(ip);
    let mut dns = Sql::new("((type = 'query' AND src_ip = ");
    dns.bind(ipv())
        .push(") OR (type = 'answer' AND dst_ip = ")
        .bind(ipv());
    dns.push("))");
    let mut tls = Sql::new("sni IS NOT NULL AND src_ip = ");
    tls.bind(ipv());
    let mut http = Sql::new("hostname IS NOT NULL AND src_ip = ");
    http.bind(ipv());
    let mut q = Sql::new("WITH n AS (");
    q.append(&raw_rows(
        &tx,
        data_dir,
        &p.dataset,
        "dns",
        "ts",
        "'dns' AS source, rrname AS name, ts, type = 'query' AS q",
        p.from,
        p.to,
        &dns,
    )?);
    q.push(" UNION ALL ").append(&raw_rows(
        &tx,
        data_dir,
        &p.dataset,
        "tls",
        "ts",
        "'tls', sni, ts, true",
        p.from,
        p.to,
        &tls,
    )?);
    q.push(" UNION ALL ").append(&raw_rows(
        &tx,
        data_dir,
        &p.dataset,
        "http",
        "ts",
        "'http', hostname, ts, true",
        p.from,
        p.to,
        &http,
    )?);
    q.push(
        "), m AS (SELECT source, rtrim(lower(trim(name)), '.') AS name, ts, q FROM n) \
         SELECT name, source, \
         (CASE WHEN count(*) FILTER (WHERE q) > 0 THEN count(*) FILTER (WHERE q) \
          ELSE count(*) END)::UBIGINT AS cnt, epoch_us(max(ts)) AS last_ts \
         FROM m WHERE name <> '' GROUP BY name, source \
         ORDER BY cnt DESC, last_ts DESC, name, source LIMIT ",
    );
    q.bind(Value::UBigInt(list_limit(limit)));
    let rows = q.rows(&tx, |r| {
        Ok(NameSeen {
            name: r.get(0)?,
            source: r.get(1)?,
            count: r.get(2)?,
            last: from_micros(r.get(3)?),
        })
    })?;
    Ok(RawOr::Data(rows))
}

/// Alerts where `ip` is the source or the destination, per signature:
/// most severe first (1 = highest), then latest; at most `limit` (default
/// 100, ≤ 500).
pub fn host_alerts(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    ip: u128,
    limit: Option<usize>,
) -> QResult<RawOr<Vec<AlertSeen>>> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    if let Some(n) = raw_notice(p) {
        return Ok(RawOr::Notice(n));
    }
    let mut q = raw_rows(
        &tx,
        data_dir,
        &p.dataset,
        "alerts",
        "ts",
        "signature_id, signature, severity, ts",
        p.from,
        p.to,
        &host_pred(ip),
    )?;
    q = {
        let mut w = Sql::new("WITH a AS (");
        w.append(&q);
        w.push(
            ") SELECT signature_id, signature, severity, count(*)::UBIGINT, \
             epoch_us(max(ts)) AS last_ts FROM a GROUP BY signature_id, signature, severity \
             ORDER BY severity, last_ts DESC, signature_id LIMIT ",
        );
        w.bind(Value::UBigInt(list_limit(limit)));
        w
    };
    let rows = q.rows(&tx, |r| {
        Ok(AlertSeen {
            signature_id: r.get(0)?,
            signature: r.get(1)?,
            severity: r.get(2)?,
            count: r.get(3)?,
            last: from_micros(r.get(4)?),
        })
    })?;
    Ok(RawOr::Data(rows))
}

/// Files seen in transfers of `ip`, newest first, at most `limit` (default
/// 100, ≤ 500). `dir`: `Out` when the host is the event's source, `In` when
/// it is the destination; `peer` is the other end.
pub fn host_files(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    ip: u128,
    limit: Option<usize>,
) -> QResult<RawOr<Vec<FileSeen>>> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    if let Some(n) = raw_notice(p) {
        return Ok(RawOr::Notice(n));
    }
    let mut q = raw_rows(
        &tx,
        data_dir,
        &p.dataset,
        "files",
        "ts",
        "epoch_us(ts), filename, app_proto, src_ip, dst_ip, size",
        p.from,
        p.to,
        &host_pred(ip),
    )?;
    q.push(" ORDER BY ts DESC, filename LIMIT ")
        .bind(Value::UBigInt(list_limit(limit)));
    let rows = q.rows(&tx, |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, u128>(3)?,
            r.get::<_, u128>(4)?,
            r.get::<_, Option<u64>>(5)?,
        ))
    })?;
    Ok(RawOr::Data(
        rows.into_iter()
            .map(|(t, filename, app, src, dst, size)| {
                let (dir, peer) = match (src == ip, dst == ip) {
                    (true, true) => (Dir::Both, ip),
                    (true, false) => (Dir::Out, dst),
                    _ => (Dir::In, src),
                };
                FileSeen {
                    ts: from_micros(t),
                    filename: filename.unwrap_or_default(),
                    app_proto: app.unwrap_or_default(),
                    peer: ip_text(peer),
                    dir,
                    size: size.unwrap_or(0),
                }
            })
            .collect(),
    ))
}

// ---------------------------------------------------------------------------
// Flows.

/// Keyset position: the last row of a page, in the flow order (newest
/// first): `ts_end`, then `flow_id` (NULL as 0), `src_ip`, `dst_ip`,
/// `src_port`, `dst_port` (NULL as -1), all descending. `(ts_end, flow_id)`
/// alone may repeat (no flow id, or the same one in two flows), the rest
/// makes ties practically impossible.
///
/// `proto` is left out on purpose: two flows with the same end instant (to
/// the microsecond), flow id and 4-tuple but different protocols would tie,
/// and a page cut between them could skip one. That needs a TCP and a UDP
/// flow with equal ports and `flow_id` (Suricata's flow hash includes the
/// protocol), so a shorter cursor is worth it.
///
/// `ts_end` must lie in [`MIN_CURSOR_US`]..=[`MAX_CURSOR_US`]
/// (1970-01-01 to 9999-12-31), so arithmetic on it cannot overflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FlowKey {
    ts_end: i64,
    flow_id: u64,
    src: u128,
    dst: u128,
    sport: i32,
    dport: i32,
}

const CURSOR_VERSION: u8 = 1;
/// Accepted cursor `ts_end`: 1970-01-01T00:00:00Z ..= 9999-12-31T23:59:59.999999Z.
const MIN_CURSOR_US: i64 = 0;
const MAX_CURSOR_US: i64 = 253_402_300_799_999_999;
const CURSOR_LEN: usize = 1 + 8 + 8 + 16 + 16 + 4 + 4;

impl FlowKey {
    fn encode(&self) -> String {
        let mut b = Vec::with_capacity(CURSOR_LEN);
        b.push(CURSOR_VERSION);
        b.extend_from_slice(&self.ts_end.to_be_bytes());
        b.extend_from_slice(&self.flow_id.to_be_bytes());
        b.extend_from_slice(&self.src.to_be_bytes());
        b.extend_from_slice(&self.dst.to_be_bytes());
        b.extend_from_slice(&self.sport.to_be_bytes());
        b.extend_from_slice(&self.dport.to_be_bytes());
        b64url_encode(&b)
    }

    /// Strict: canonical base64url without padding, exact length, known
    /// version, ports in -1..=65535.
    fn decode(s: &str) -> QResult<FlowKey> {
        let bad = || QueryError::Invalid("curseur de pagination invalide".into());
        if s.len() > 2 * CURSOR_LEN {
            return Err(bad());
        }
        let b = b64url_decode(s).ok_or_else(bad)?;
        if b.len() != CURSOR_LEN || b[0] != CURSOR_VERSION || b64url_encode(&b) != s {
            return Err(bad());
        }
        let i64_at = |o: usize| i64::from_be_bytes(b[o..o + 8].try_into().expect("8 bytes"));
        let u64_at = |o: usize| u64::from_be_bytes(b[o..o + 8].try_into().expect("8 bytes"));
        let u128_at = |o: usize| u128::from_be_bytes(b[o..o + 16].try_into().expect("16 bytes"));
        let i32_at = |o: usize| i32::from_be_bytes(b[o..o + 4].try_into().expect("4 bytes"));
        let k = FlowKey {
            ts_end: i64_at(1),
            flow_id: u64_at(9),
            src: u128_at(17),
            dst: u128_at(33),
            sport: i32_at(49),
            dport: i32_at(53),
        };
        let port_ok = |p: i32| (-1..=65_535).contains(&p);
        if !port_ok(k.sport)
            || !port_ok(k.dport)
            || !(MIN_CURSOR_US..=MAX_CURSOR_US).contains(&k.ts_end)
        {
            return Err(bad());
        }
        Ok(k)
    }

    /// The exclusive upper bound of the rows after this key (`ts_end` +
    /// 1 µs); checked, an overflow is [`QueryError::Invalid`].
    fn end_bound(&self) -> QResult<DateTime<Utc>> {
        DateTime::from_timestamp_micros(self.ts_end)
            .and_then(|t| t.checked_add_signed(TimeDelta::microseconds(1)))
            .ok_or_else(|| QueryError::Invalid("curseur de pagination invalide".into()))
    }

    /// `(key) < (self)` in the flow order, expanded lexicographically.
    fn before_pred(&self) -> Sql {
        let cols: [(&str, Value); 6] = [
            ("ts_end", ts(from_micros(self.ts_end))),
            ("COALESCE(flow_id, 0)", Value::UBigInt(self.flow_id)),
            ("src_ip", ip_val(self.src)),
            ("dst_ip", ip_val(self.dst)),
            ("COALESCE(src_port::INTEGER, -1)", Value::Int(self.sport)),
            ("COALESCE(dst_port::INTEGER, -1)", Value::Int(self.dport)),
        ];
        let mut s = Sql::new("(");
        for i in 0..cols.len() {
            if i > 0 {
                s.push(" OR ");
            }
            s.push("(");
            for (col, v) in &cols[..i] {
                s.push(col).push(" = ").bind(v.clone()).push(" AND ");
            }
            s.push(cols[i].0).push(" < ").bind(cols[i].1.clone());
            s.push(")");
        }
        s.push(")");
        s
    }
}

const FLOW_ORDER: &str = " ORDER BY ts_end DESC, COALESCE(flow_id, 0) DESC, src_ip DESC, \
                          dst_ip DESC, COALESCE(src_port::INTEGER, -1) DESC, \
                          COALESCE(dst_port::INTEGER, -1) DESC";

const FLOW_COLS: &str = "epoch_us(ts_start), epoch_us(ts_end), src_ip, src_port, dst_ip, \
                         dst_port, proto, app_proto, pkts_ts, pkts_tc, bytes_ts, bytes_tc, \
                         state, COALESCE(flow_id, 0)";

/// The flow filter of `ip` as a predicate on raw `flows`.
fn flow_pred(ip: u128, f: &FlowFilter) -> QResult<Sql> {
    let ipv = || ip_val(ip);
    let mut s = match f.dir {
        Some(Dir::Out) => {
            let mut s = Sql::new("src_ip = ");
            s.bind(ipv());
            s
        }
        Some(Dir::In) => {
            let mut s = Sql::new("dst_ip = ");
            s.bind(ipv());
            s
        }
        _ => host_pred(ip),
    };
    if let Some(peer) = f.peer {
        s.push(" AND ((src_ip = ").bind(ipv());
        s.push(" AND dst_ip = ").bind(ip_val(peer));
        s.push(") OR (src_ip = ").bind(ip_val(peer));
        s.push(" AND dst_ip = ").bind(ipv()).push("))");
    }
    if let Some(port) = f.port {
        s.push(" AND (src_port = ").bind(Value::USmallInt(port));
        s.push(" OR dst_port = ")
            .bind(Value::USmallInt(port))
            .push(")");
    }
    if let Some(proto) = &f.proto {
        check_proto(proto)?;
        s.push(" AND ").append(&proto_pred(proto));
    }
    Ok(s)
}

type FlowTuple = (FlowRow, FlowKey);

fn flow_row(r: &duckdb::Row<'_>) -> duckdb::Result<FlowTuple> {
    let src: u128 = r.get(2)?;
    let dst: u128 = r.get(4)?;
    let sport: Option<u16> = r.get(3)?;
    let dport: Option<u16> = r.get(5)?;
    let ts_end: i64 = r.get(1)?;
    let row = FlowRow {
        ts_start: from_micros(r.get(0)?),
        ts_end: from_micros(ts_end),
        src_ip: ip_text(src),
        src_port: sport,
        dst_ip: ip_text(dst),
        dst_port: dport,
        proto: r.get(6)?,
        app_proto: r.get(7)?,
        pkts_ts: r.get(8)?,
        pkts_tc: r.get(9)?,
        bytes_ts: r.get(10)?,
        bytes_tc: r.get(11)?,
        state: r.get(12)?,
    };
    let key = FlowKey {
        ts_end,
        flow_id: r.get(13)?,
        src,
        dst,
        sport: sport.map_or(-1, i32::from),
        dport: dport.map_or(-1, i32::from),
    };
    Ok((row, key))
}

/// One page of `ip`'s raw flows ending in the range, newest first (keyset
/// pagination, `page` clamped to 1..=200). `cursor` is the previous page's
/// `next_cursor` (untrusted: a malformed one is [`QueryError::Invalid`]);
/// `next_cursor` is `None` on the last page. `total` counts every flow
/// matching the filter in the range. The global `proto` / `port` of `p`
/// are not applied (the table has its own `f`).
pub fn host_flows(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    ip: u128,
    f: &FlowFilter,
    cursor: Option<&str>,
    page: usize,
) -> QResult<RawOr<FlowPage>> {
    let after = cursor.map(FlowKey::decode).transpose()?;
    let pred = flow_pred(ip, f)?;
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    if let Some(n) = raw_notice(p) {
        return Ok(RawOr::Notice(n));
    }
    let page = page.clamp(1, FLOW_PAGE);

    let mut q = Sql::new("SELECT count(*)::UBIGINT FROM (");
    q.append(&raw_rows(
        &tx, data_dir, &p.dataset, "flows", "ts_end", "1", p.from, p.to, &pred,
    )?);
    q.push(")");
    let total = q
        .rows(&tx, |r| r.get::<_, u64>(0))?
        .into_iter()
        .next()
        .unwrap_or(0);

    // After a cursor, nothing ends later than it: narrow the day range too.
    let (to, pred) = match &after {
        Some(k) => {
            let mut s = pred.clone();
            s.push(" AND ").append(&k.before_pred());
            let to = k.end_bound()?.min(p.to);
            (to, s)
        }
        None => (p.to, pred),
    };
    let mut rows = if to <= p.from {
        Vec::new()
    } else {
        let mut q = raw_rows(
            &tx, data_dir, &p.dataset, "flows", "ts_end", FLOW_COLS, p.from, to, &pred,
        )?;
        q.push(FLOW_ORDER).push(" LIMIT ");
        q.bind(Value::UBigInt(page as u64 + 1));
        q.rows(&tx, flow_row)?
    };
    let more = rows.len() > page;
    rows.truncate(page);
    let next_cursor = more.then(|| rows.last().map(|(_, k)| k.encode())).flatten();
    Ok(RawOr::Data(FlowPage {
        rows: rows.into_iter().map(|(r, _)| r).collect(),
        next_cursor,
        total,
    }))
}

/// Streams every flow of [`host_flows`] (same filter and order, no
/// pagination) as French CSV ([`CSV_HEADER`], `;`), at most
/// [`CSV_MAX_ROWS`] rows then a `#` comment line saying the export was cut.
/// Returns the notice, writing nothing, beyond the live raw retention.
pub fn host_flows_csv(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    ip: u128,
    f: &FlowFilter,
    out: impl Write,
) -> QResult<Option<RawNotice>> {
    host_flows_csv_capped(c, data_dir, p, ip, f, out, CSV_MAX_ROWS)
}

/// [`host_flows_csv`] with an explicit row cap (tests).
#[doc(hidden)]
pub fn host_flows_csv_capped(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    ip: u128,
    f: &FlowFilter,
    mut out: impl Write,
    max_rows: usize,
) -> QResult<Option<RawNotice>> {
    let pred = flow_pred(ip, f)?;
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    if let Some(n) = raw_notice(p) {
        return Ok(Some(n));
    }
    let io = |e: std::io::Error| QueryError::Internal(anyhow::Error::from(e).context("export CSV"));
    let mut q = raw_rows(
        &tx, data_dir, &p.dataset, "flows", "ts_end", FLOW_COLS, p.from, p.to, &pred,
    )?;
    q.push(FLOW_ORDER).push(" LIMIT ");
    q.bind(Value::UBigInt(max_rows as u64 + 1));
    // Prepared before anything is written: a failing query leaves `out`
    // empty (the API can still answer a JSON error).
    let mut st = tx.prepare(&q.text)?;
    writeln!(out, "{CSV_HEADER}").map_err(io)?;
    let mut rows = st.query(params_from_iter(q.params.iter()))?;
    let mut n = 0usize;
    let time = |t: DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::Secs, true);
    let opt = |v: Option<u16>| v.map(|v| v.to_string()).unwrap_or_default();
    while let Some(r) = rows.next()? {
        if n == max_rows {
            writeln!(
                out,
                "# Export tronqué : {} lignes au plus. Réduisez la période ou ajoutez des filtres.",
                fmt_thousands(max_rows as u64)
            )
            .map_err(io)?;
            break;
        }
        let (row, _) = flow_row(r)?;
        let cells: [Cow<'_, str>; 13] = [
            time(row.ts_start).into(),
            time(row.ts_end).into(),
            row.src_ip.as_str().into(),
            opt(row.src_port).into(),
            row.dst_ip.as_str().into(),
            opt(row.dst_port).into(),
            row.proto.as_str().into(),
            row.app_proto.as_deref().unwrap_or("").into(),
            row.pkts_ts.to_string().into(),
            row.pkts_tc.to_string().into(),
            row.bytes_ts.to_string().into(),
            row.bytes_tc.to_string().into(),
            row.state.as_deref().unwrap_or("").into(),
        ];
        let line: Vec<Cow<'_, str>> = cells.iter().map(|c| csv_cell(c)).collect();
        writeln!(out, "{}", line.join(";")).map_err(io)?;
        n += 1;
    }
    out.flush().map_err(io)?;
    Ok(None)
}

/// One CSV cell: a leading `= + - @ TAB CR`, or `= + - @` after blanks, gets
/// a `'` (no formula in a spreadsheet); a cell holding `;`, `"` or a line
/// break is quoted, inner quotes doubled.
pub fn csv_cell(s: &str) -> Cow<'_, str> {
    let mut v: Cow<'_, str> = s.into();
    if s.starts_with(['\t', '\r']) || s.trim_start().starts_with(['=', '+', '-', '@']) {
        v = format!("'{s}").into();
    }
    if v.contains([';', '"', '\n', '\r']) {
        v = format!("\"{}\"", v.replace('"', "\"\"")).into();
    }
    v
}

/// `1000000` -> `1 000 000`.
fn fmt_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

// ---------------------------------------------------------------------------
// base64url (RFC 4648 §5, no padding) for the flow cursor.

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn b64url_encode(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for chunk in b.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, x)| n | u32::from(*x) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    if s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.as_bytes().chunks(4) {
        let mut n = 0u32;
        for (i, ch) in chunk.iter().enumerate() {
            let v = B64.iter().position(|b| b == ch)? as u32;
            n |= v << (18 - 6 * i);
        }
        for i in 0..chunk.len() - 1 {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b64url_roundtrip_and_strict() {
        // Unused low bits set: decodes, but is not the canonical form.
        assert_eq!(b64url_decode("AB").unwrap(), b64url_decode("AA").unwrap());
        assert_ne!(b64url_encode(&b64url_decode("AB").unwrap()), "AB");
        for len in 0..10 {
            let b: Vec<u8> = (0..len).map(|i| (i * 37 + 250) as u8).collect();
            let s = b64url_encode(&b);
            assert!(!s.contains(['=', '+', '/']));
            assert_eq!(b64url_decode(&s).unwrap(), b);
        }
        assert!(b64url_decode("a").is_none());
        assert!(b64url_decode("ab=c").is_none());
        assert!(b64url_decode("a+bc").is_none());
    }

    #[test]
    fn cursor_ts_end_out_of_range_is_invalid() {
        let key = |ts_end| FlowKey {
            ts_end,
            flow_id: 1,
            src: 1,
            dst: 2,
            sport: 1,
            dport: 2,
        };
        let max = DateTime::<Utc>::MAX_UTC.timestamp_micros();
        let min = DateTime::<Utc>::MIN_UTC.timestamp_micros();
        for ts in [max, min, -1, i64::MIN, 253_402_300_800_000_000] {
            assert!(
                matches!(
                    FlowKey::decode(&key(ts).encode()),
                    Err(QueryError::Invalid(_))
                ),
                "{ts}"
            );
        }
        // The edges of the accepted range decode, and their next instant is
        // computed without overflow.
        for ts in [0, 253_402_300_799_999_999] {
            let k = FlowKey::decode(&key(ts).encode()).unwrap();
            assert!(k.end_bound().is_ok());
        }
    }

    #[test]
    fn cursor_roundtrip_and_rejects() {
        let k = FlowKey {
            ts_end: 1_765_000_000_123_456,
            flow_id: u64::MAX,
            src: u128::MAX - 3,
            dst: 7,
            sport: -1,
            dport: 65_535,
        };
        let s = k.encode();
        assert_eq!(FlowKey::decode(&s).unwrap(), k);
        let bad = |s: &str| matches!(FlowKey::decode(s), Err(QueryError::Invalid(_)));
        assert!(bad(""));
        assert!(bad("not a cursor"));
        assert!(bad(&s[..s.len() - 1]));
        assert!(bad(&format!("{s}A")));
        assert!(bad(&format!("{s}==")));
        // Wrong version, out-of-range port.
        let mut b = b64url_decode(&s).unwrap();
        b[0] = 2;
        assert!(bad(&b64url_encode(&b)));
        let mut b = b64url_decode(&s).unwrap();
        b[49..53].copy_from_slice(&70_000i32.to_be_bytes());
        assert!(bad(&b64url_encode(&b)));
        assert!(bad(&"A".repeat(10_000)));
    }

    #[test]
    fn csv_cells_neutralised() {
        assert_eq!(csv_cell("10.0.0.1"), "10.0.0.1");
        assert_eq!(csv_cell("=1+1"), "'=1+1");
        assert_eq!(csv_cell("+33"), "'+33");
        assert_eq!(csv_cell("-2"), "'-2");
        assert_eq!(csv_cell("@SUM(A1)"), "'@SUM(A1)");
        assert_eq!(csv_cell("\tx"), "'\tx");
        assert_eq!(csv_cell("  =1+1"), "'  =1+1");
        assert_eq!(csv_cell("\u{a0}@x"), "'\u{a0}@x");
        assert_eq!(csv_cell(" plain"), " plain");
        assert_eq!(csv_cell("a;b"), "\"a;b\"");
        assert_eq!(csv_cell("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_cell("a\nb"), "\"a\nb\"");
        assert_eq!(csv_cell("\rx"), "\"'\rx\"");
        assert_eq!(fmt_thousands(1_000_000), "1 000 000");
        assert_eq!(fmt_thousands(999), "999");
    }

    #[test]
    fn steps_follow_the_range() {
        let t = |h: i64| DateTime::from_timestamp(h * 3600, 0).unwrap();
        assert_eq!(timeline_step(t(0), t(1)), TimeDelta::minutes(1));
        assert_eq!(timeline_step(t(0), t(2)), TimeDelta::minutes(1));
        assert_eq!(timeline_step(t(0), t(3)), TimeDelta::minutes(5));
        assert_eq!(timeline_step(t(0), t(24)), TimeDelta::minutes(5));
        assert_eq!(timeline_step(t(0), t(25)), TimeDelta::hours(1));
        assert_eq!(timeline_step(t(0), t(168)), TimeDelta::hours(1));
        assert_eq!(timeline_step(t(0), t(169)), TimeDelta::days(1));
    }
}
