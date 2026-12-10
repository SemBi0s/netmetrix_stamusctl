//! The three dashboards (graph, networks, paths), top talkers and search
//! (spec §5.5). See the module docs of [`crate::query`] for the rules every
//! query follows.
//!
//! Bytes of a host are its bytes in + out (`bytes_ts + bytes_tc` of every
//! conversation it is an end of), so the bytes of all nodes add up to the
//! `host_1m` / `host_1h` total of the range. Edges are directed
//! client → server (the flow's `src` → `dst`); their services are the
//! top 3 `(proto, dst_port)` by bytes, labelled by [`service_label`] with the
//! pair's dominant `app_proto`.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use duckdb::Connection;
use duckdb::types::Value;
use netmap_types::{
    FlowPath, GraphEdge, GraphNode, GraphResponse, GroupEdge, NetGroup, NetworksResponse,
    PathsResponse, SearchHit, TopTalker,
};

use super::{
    FOLDED_EXTERNAL, FOLDED_EXTERNAL_LABEL, FOLDED_INTERNAL, FOLDED_INTERNAL_LABEL, Family,
    MAX_QUERY_CHARS, MAX_SEARCH_HITS, Params, QResult, QueryError, Sql, alerted, best_names,
    check_params, conv_rows, from_micros, internal_pred, ip_val, label_for, ranges_pred,
    rollup_rows, service_label, ts,
};
use crate::net::{Cidr, GroupKey, Networks, ip_text, parse_ip};

/// Hosts ranked (`rank`) in a graph.
const RANKED: u64 = 10;
/// Hosts shown in a network drill-down.
const GROUP_HOSTS: usize = 300;
/// Services listed per edge.
const EDGE_SERVICES: usize = 3;
/// Default edge cap of [`graph`] (`NETMAP_GRAPH_MAX_EDGES`).
pub const GRAPH_MAX_EDGES: usize = 2500;

/// Top `limit` hosts by bytes (clamped to 10..=1000), the edges among them,
/// and every other host folded into [`FOLDED_INTERNAL`] / [`FOLDED_EXTERNAL`]
/// (which keep their edges, aggregated). The top 10 get `rank`; `alerted`
/// means an alert involved the host in the range. Edges are capped by
/// [`cap_edges`] to `max_edges` (plus the ones it always keeps);
/// `edges_total` / `edges_truncated` tell the web what was left out.
pub fn graph(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    nets: &Networks,
    limit: usize,
    max_edges: usize,
) -> QResult<GraphResponse> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    let mut g = host_graph(&tx, data_dir, p, nets, graph_limit(limit), None)?;
    g.edges = cap_edges(std::mem::take(&mut g.edges), max_edges);
    g.edges_truncated = (g.edges.len() as u64) < g.edges_total;
    Ok(g)
}

/// The node limit [`graph`] applies: `limit` clamped to 10..=1000.
pub fn graph_limit(limit: usize) -> usize {
    limit.clamp(10, 1000)
}

/// The heaviest `max` edges, by bytes then `(src, dst)`, plus, whatever
/// `max`, every edge touching a fold and the heaviest edge of every node
/// (so no node that has an edge is left without one). Returned in that
/// order. A 24 h graph has ~20 k edges among 302 nodes (Task 19): the full
/// set costs 2 MB of JSON and draws as a hairball.
pub fn cap_edges(mut edges: Vec<GraphEdge>, max: usize) -> Vec<GraphEdge> {
    edges.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| (&a.src, &a.dst).cmp(&(&b.src, &b.dst)))
    });
    if edges.len() <= max {
        return edges;
    }
    let mut keep: Vec<bool> = {
        let mut seen: HashSet<&str> = HashSet::new();
        edges
            .iter()
            .map(|e| {
                let fold = [&e.src, &e.dst]
                    .iter()
                    .any(|id| *id == FOLDED_INTERNAL || *id == FOLDED_EXTERNAL);
                let first_src = seen.insert(&e.src);
                let first_dst = seen.insert(&e.dst);
                fold || first_src || first_dst
            })
            .collect()
    };
    let mut room = max.saturating_sub(keep.iter().filter(|k| **k).count());
    for k in keep.iter_mut().filter(|k| !**k) {
        if room == 0 {
            break;
        }
        *k = true;
        room -= 1;
    }
    edges
        .into_iter()
        .zip(keep)
        .filter_map(|(e, k)| k.then_some(e))
        .collect()
}

/// A network group as the SQL group expressions encode it: `kind` 0 = named
/// (`key` = index in [`named_groups`]), 1 = internal subnet (`key` = its
/// first address), 2 = Internet (`key` = 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct GroupSel {
    kind: u8,
    key: u128,
}

/// Distinct names of the named networks (a name may cover several CIDRs),
/// in [`Networks::named`] order, with their CIDRs.
fn named_groups(nets: &Networks) -> Vec<(String, Vec<Cidr>)> {
    let mut out: Vec<(String, Vec<Cidr>)> = Vec::new();
    for (cidr, name) in nets.named() {
        match out.iter_mut().find(|(n, _)| n == name) {
            Some((_, v)) => v.push(*cidr),
            None => out.push((name.clone(), vec![*cidr])),
        }
    }
    out
}

/// SQL `(kind, key)` of the group of `col`, mirroring [`Networks::group_for`]:
/// named networks (most specific first), then internal /24 (IPv4) or /64
/// (IPv6), then Internet.
fn group_exprs(col: &str, nets: &Networks) -> (Sql, Sql) {
    let named = named_groups(nets);
    let mut kind = Sql::new("(CASE");
    let mut key = Sql::new("(CASE");
    for (cidr, name) in nets.named() {
        let idx = named.iter().position(|(n, _)| n == name).unwrap_or(0) as u128;
        for s in [&mut kind, &mut key] {
            s.push(&format!(" WHEN {col} BETWEEN "))
                .bind(ip_val(cidr.start))
                .push(" AND ")
                .bind(ip_val(cidr.end))
                .push(" THEN ");
        }
        kind.push("0");
        key.bind(ip_val(idx));
    }
    let internal = internal_pred(col, nets);
    kind.push(" WHEN ")
        .append(&internal)
        .push(" THEN 1 ELSE 2 END)");
    key.push(" WHEN ").append(&internal).push(&format!(
        " THEN (CASE WHEN {col} >> 32 = 65535 THEN ({col} >> 8) << 8 \
         ELSE ({col} >> 64) << 64 END) ELSE 0::UHUGEINT END)"
    ));
    (kind, key)
}

/// `(kind = ? AND key = ?)` for `col`.
fn member_pred(col: &str, nets: &Networks, g: GroupSel) -> Sql {
    let (kind, key) = group_exprs(col, nets);
    let mut s = Sql::new("(");
    s.append(&kind).push(" = ").bind(Value::UTinyInt(g.kind));
    s.push(" AND ").append(&key).push(" = ").bind(ip_val(g.key));
    s.push(")");
    s
}

/// Id, name, CIDR text and internal flag of a group.
fn group_info(nets: &Networks, named: &[(String, Vec<Cidr>)], g: GroupSel) -> NetGroup {
    let (id, name, cidr, internal) = match g.kind {
        0 => {
            let (name, cidrs) = &named[g.key as usize];
            let text = cidrs.iter().map(Cidr::text).collect::<Vec<_>>().join(",");
            let internal = cidrs.iter().any(|c| nets.is_internal(c.start));
            (name.clone(), name.clone(), Some(text), internal)
        }
        1 => {
            let len = if g.key >> 32 == 0xffff { 24 } else { 64 };
            let cidr = format!("{}/{len}", ip_text(g.key));
            (cidr.clone(), cidr.clone(), Some(cidr), true)
        }
        _ => {
            let k = GroupKey::Internet;
            (k.id(), k.label(), None, false)
        }
    };
    NetGroup {
        id,
        name,
        cidr,
        internal,
        host_count: 0,
        bytes: 0,
    }
}

/// Parses a group id as sent by the web (percent-decoded): a network name,
/// `internet`, or the exact CIDR text of an internal subnet group.
fn parse_group(nets: &Networks, id: &str) -> QResult<GroupSel> {
    let unknown = || {
        QueryError::Invalid(format!(
            "groupe inconnu : « {} »",
            id.chars().take(64).collect::<String>()
        ))
    };
    if id == GroupKey::Internet.id() {
        return Ok(GroupSel { kind: 2, key: 0 });
    }
    if let Some(i) = named_groups(nets).iter().position(|(n, _)| n == id) {
        return Ok(GroupSel {
            kind: 0,
            key: i as u128,
        });
    }
    let cidr = Cidr::parse(id).map_err(|_| unknown())?;
    if nets.group_for(cidr.start) == GroupKey::Subnet(id.to_owned()) {
        return Ok(GroupSel {
            kind: 1,
            key: cidr.start,
        });
    }
    Err(unknown())
}

/// Address ranges that contain every host of group `g` (a superset: named
/// networks ignore more specific names inside them), or `None` for
/// Internet. Pushed into the drill-down scans; `member_pred` stays exact.
fn group_ranges(nets: &Networks, g: GroupSel) -> Option<Vec<(u128, u128)>> {
    match g.kind {
        0 => named_groups(nets)
            .get(g.key as usize)
            .map(|(_, cidrs)| cidrs.iter().map(|c| (c.start, c.end)).collect()),
        1 => {
            let bits = if g.key >> 32 == 0xffff { 8 } else { 64 };
            Some(vec![(g.key, g.key | ((1u128 << bits) - 1))])
        }
        _ => None,
    }
}

/// `s`: the conversation rollup rows of the range (`src_ip, dst_ip, proto,
/// dst_port, app_proto`, `b` = bytes both ways, `flows`). Not pre-aggregated
/// over buckets: with few repeated conversations that doubles the cost. With `group` (drill-down), only rows
/// with an end inside the group's ranges.
fn conv_bytes(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    nets: &Networks,
    group: Option<GroupSel>,
) -> QResult<Sql> {
    let extra = group.and_then(|g| group_ranges(nets, g)).map(|r| {
        let mut e = Sql::new("(");
        e.append(&ranges_pred("src_ip", &r)).push(" OR ");
        e.append(&ranges_pred("dst_ip", &r)).push(")");
        e
    });
    let mut s = Sql::new(
        "SELECT src_ip, dst_ip, proto, dst_port, app_proto, bytes_ts + bytes_tc AS b, \
         flows FROM (",
    );
    s.append(&rollup_rows(c, data_dir, p, Family::Conv, extra.as_ref())?);
    s.push(")");
    Ok(s)
}

/// `h`: bytes (in + out) per host, optionally only hosts of `group`. Read
/// from the host rollups (fewer rows) unless a proto / port filter applies,
/// then summed over both ends of the CTE `s`.
fn hosts_cte(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    nets: &Networks,
    group: Option<GroupSel>,
) -> QResult<Sql> {
    let mut s = if p.filtered() {
        Sql::new(
            "h AS (SELECT ip, SUM(b) AS bytes FROM (\
             SELECT src_ip AS ip, b FROM s UNION ALL SELECT dst_ip, b FROM s) GROUP BY ip",
        )
    } else {
        let extra = group
            .and_then(|g| group_ranges(nets, g))
            .map(|r| ranges_pred("ip", &r));
        let mut s = Sql::new("h AS (SELECT ip, SUM(bytes_out + bytes_in) AS bytes FROM (");
        s.append(&rollup_rows(c, data_dir, p, Family::Host, extra.as_ref())?);
        s.push(") GROUP BY ip");
        s
    };
    if let Some(g) = group {
        s.push(" HAVING ").append(&member_pred("ip", nets, g));
    }
    s.push(")");
    Ok(s)
}

/// Endpoint id of an edge row: the host, or its side's fold.
fn end_id(ip: Option<u128>, internal: bool) -> String {
    match ip {
        Some(ip) => ip_text(ip),
        None if internal => FOLDED_INTERNAL.into(),
        None => FOLDED_EXTERNAL.into(),
    }
}

/// Top-`limit` host graph shared by [`graph`] and the [`networks`]
/// drill-down (`group`: only that group's hosts and the edges inside it).
fn host_graph(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    nets: &Networks,
    limit: usize,
    group: Option<GroupSel>,
) -> QResult<GraphResponse> {
    // One statement: nodes come out tagged 0 and per-edge services tagged 1.
    // `r` (bytes, rank and side per host) is materialised once; `s` (the
    // conversation rows) only when `h` also reads it (with a proto / port
    // filter), otherwise it streams straight into the joins. Each host gets a small integer key `k` (its rank
    // within the limit, -1 / -2 for the internal / external fold), so edges
    // are grouped on integers rather than 128-bit IPs. Edges inner-join `r`
    // on both ends: in a drill-down (where `h` only has the group's hosts)
    // only the edges inside the group remain.
    let mut q = Sql::new(if p.filtered() {
        "WITH s AS MATERIALIZED ("
    } else {
        "WITH s AS NOT MATERIALIZED ("
    });
    q.append(&conv_bytes(c, data_dir, p, nets, group)?)
        .push("), ");
    q.append(&hosts_cte(c, data_dir, p, nets, group)?);
    q.push(", r AS MATERIALIZED (SELECT *, CASE WHEN rk <= ");
    q.bind(Value::BigInt(limit as i64));
    q.push(
        " THEN rk WHEN inside THEN -1 ELSE -2 END AS k FROM (SELECT ip, bytes, \
         row_number() OVER (ORDER BY bytes DESC, ip) AS rk, ",
    );
    q.append(&internal_pred("ip", nets));
    q.push(
        " AS inside FROM h)), \
         nodes AS (SELECT k, CASE WHEN k > 0 THEN any_value(ip) END AS ip, \
         any_value(inside) AS inside, SUM(bytes) AS bytes, MIN(rk) AS rk FROM r GROUP BY k), ",
    );
    if group.is_none() {
        // Every conversation end is a host of `h` here, so an end outside
        // the top `limit` is a fold whose side is the internal predicate:
        // probing a `limit`-row table instead of every host (tens of
        // thousands with a scanner) halves the join cost (Task 19 profile).
        q.push(
            "t AS (SELECT ip, k FROM r WHERE k > 0), \
             e AS (SELECT COALESCE(t1.k, CASE WHEN ",
        );
        q.append(&internal_pred("s.src_ip", nets));
        q.push(" THEN -1 ELSE -2 END) AS sk, COALESCE(t2.k, CASE WHEN ");
        q.append(&internal_pred("s.dst_ip", nets));
        q.push(
            " THEN -1 ELSE -2 END) AS dk, s.proto, s.dst_port, s.app_proto, s.b, s.flows \
             FROM s LEFT JOIN t t1 ON s.src_ip = t1.ip LEFT JOIN t t2 ON s.dst_ip = t2.ip",
        );
    } else {
        q.push(
            "e AS (SELECT r1.k AS sk, r2.k AS dk, s.proto, s.dst_port, s.app_proto, s.b, s.flows \
             FROM s JOIN r r1 ON s.src_ip = r1.ip JOIN r r2 ON s.dst_ip = r2.ip",
        );
    }
    q.push(
        "), v AS (SELECT sk, dk, proto, dst_port, app_proto, SUM(b) AS b, SUM(flows) AS flows \
         FROM e GROUP BY sk, dk, proto, dst_port, app_proto) \
         SELECT 0 AS tag, k, ip, inside, NULL::BIGINT, NULL::VARCHAR, NULL::USMALLINT, \
         NULL::VARCHAR, bytes::UBIGINT, rk::UBIGINT FROM nodes \
         UNION ALL \
         SELECT 1, sk, NULL, NULL, dk, proto, dst_port, app_proto, b::UBIGINT, \
         flows::UBIGINT FROM v",
    );
    // The dominant app of each (edge, proto, port) is picked in Rust below,
    // like `arg_max(app_proto, b)` did (NULL apps never win over a named
    // one): a second GROUP BY in SQL cost about as much as the first,
    // since almost every (edge, proto, port) has one app (Task 19 profile).
    type Out = (
        i32,
        i64,
        Option<u128>,
        Option<bool>,
        Option<i64>,
        Option<String>,
        Option<u16>,
        Option<String>,
        u64,
        u64,
    );
    let out: Vec<Out> = q.rows(c, |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
            r.get(6)?,
            r.get(7)?,
            r.get(8)?,
            r.get(9)?,
        ))
    })?;
    let (node_rows, edge_rows): (Vec<Out>, Vec<Out>) = out.into_iter().partition(|r| r.0 == 0);
    // (key, ip or fold, internal, bytes, best rank), by best rank: hosts by
    // bytes, then the folds.
    let mut node_rows: Vec<(i64, Option<u128>, bool, u64, u64)> = node_rows
        .into_iter()
        .map(|r| (r.1, r.2, r.3.unwrap_or(false), r.8, r.9))
        .collect();
    node_rows.sort_by_key(|r| r.4);
    let ids: HashMap<i64, String> = node_rows
        .iter()
        .map(|&(k, ip, inside, _, _)| (k, end_id(ip, inside)))
        .collect();
    let top: Vec<u128> = node_rows.iter().filter_map(|r| r.1).collect();
    let names = best_names(c, &p.dataset, &top)?;
    let alerts = alerted(c, data_dir, p, &top)?;
    let nodes: Vec<GraphNode> = node_rows
        .iter()
        .map(|&(_, ip, internal, bytes, rk)| match ip {
            Some(ip) => GraphNode {
                id: ip_text(ip),
                label: label_for(ip, &names),
                bytes,
                rank: (rk <= RANKED).then_some(rk as u32),
                internal: nets.is_internal(ip),
                alerted: alerts.contains(&ip),
            },
            None => GraphNode {
                id: end_id(None, internal),
                label: if internal {
                    FOLDED_INTERNAL_LABEL
                } else {
                    FOLDED_EXTERNAL_LABEL
                }
                .into(),
                bytes,
                rank: None,
                internal,
                alerted: false,
            },
        })
        .collect();

    // Rows sorted by (edge, proto, port), then one linear pass: per
    // (edge, proto, port) the bytes, flows and dominant app (by bytes), and
    // per edge the bytes of each service label (TCP/53 and UDP/53 are one
    // `DNS/53`), top 3 kept. Hash maps here cost more than the SQL saved.
    type SvcRow = (
        i64,
        i64,
        Option<String>,
        Option<u16>,
        Option<String>,
        u64,
        u64,
    );
    let mut rows: Vec<SvcRow> = edge_rows
        .into_iter()
        .filter_map(|(_, sk, _, _, dk, proto, port, app, b, flows)| {
            let dk = dk?;
            (sk != dk && ids.contains_key(&sk) && ids.contains_key(&dk))
                .then_some((sk, dk, proto, port, app, b, flows))
        })
        .collect();
    rows.sort_unstable_by(|a, b| (a.0, a.1, &a.2, a.3).cmp(&(b.0, b.1, &b.2, b.3)));
    let mut edges: Vec<GraphEdge> = Vec::new();
    let mut labels: Vec<(u64, String)> = Vec::new();
    let mut i = 0;
    while i < rows.len() {
        let (sk, dk) = (rows[i].0, rows[i].1);
        let (mut bytes, mut flows) = (0u64, 0u64);
        labels.clear();
        while i < rows.len() && (rows[i].0, rows[i].1) == (sk, dk) {
            // One (proto, port) of this edge.
            let (proto, port) = (rows[i].2.clone(), rows[i].3);
            let (mut b, mut best): (u64, Option<(u64, &str)>) = (0, None);
            while i < rows.len()
                && (rows[i].0, rows[i].1, &rows[i].2, rows[i].3) == (sk, dk, &proto, port)
            {
                let r = &rows[i];
                b += r.5;
                flows += r.6;
                if let Some(app) = r.4.as_deref()
                    && best.is_none_or(|(bb, ba)| r.5 > bb || (r.5 == bb && app < ba))
                {
                    best = Some((r.5, app));
                }
                i += 1;
            }
            bytes += b;
            let label = service_label(proto.as_deref().unwrap_or(""), port, best.map(|x| x.1));
            match labels.iter_mut().find(|(_, l)| *l == label) {
                Some(x) => x.0 += b,
                None => labels.push((b, label)),
            }
        }
        labels.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        edges.push(GraphEdge {
            src: ids[&sk].clone(),
            dst: ids[&dk].clone(),
            bytes,
            flows,
            services: labels
                .iter()
                .take(EDGE_SERVICES)
                .map(|(_, l)| l.clone())
                .collect(),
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

/// Network groups (named networks, internal /24 or /64, Internet) with their
/// host count and bytes, and the edges between groups. With `group`, only
/// that group's hosts (top 300 by bytes, the rest folded) and the edges
/// inside it: `groups` and `edges` are then empty, since the web takes them
/// from its overview call (this halves the drill-down, Task 19 profile).
pub fn networks(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    nets: &Networks,
    group: Option<&str>,
) -> QResult<NetworksResponse> {
    let sel = group.map(|g| parse_group(nets, g)).transpose()?;
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    if let Some(g) = sel {
        let r = host_graph(&tx, data_dir, p, nets, GROUP_HOSTS, Some(g))?;
        return Ok(NetworksResponse {
            groups: Vec::new(),
            edges: Vec::new(),
            hosts: r.nodes,
            host_edges: r.edges,
        });
    }
    let (kind, key) = group_exprs("ip", nets);

    // One pass: group totals (tag 0) and inter-group edges (tag 1).
    // `s` streams into the edge join unless `h` also reads it (filtered).
    let mut q = Sql::new(if p.filtered() {
        "WITH s AS MATERIALIZED ("
    } else {
        "WITH s AS NOT MATERIALIZED ("
    });
    q.append(&conv_bytes(&tx, data_dir, p, nets, None)?)
        .push("), ")
        .append(&hosts_cte(&tx, data_dir, p, nets, None)?);
    q.push(", g AS MATERIALIZED (SELECT ip, bytes, ")
        .append(&kind);
    q.push(" AS gk, ").append(&key).push(
        " AS gv FROM h) \
         SELECT 0 AS tag, gk, gv, NULL::UTINYINT, NULL::UHUGEINT, COUNT(*)::UBIGINT, \
         SUM(bytes)::UBIGINT FROM g GROUP BY gk, gv \
         UNION ALL \
         SELECT 1, a.gk, a.gv, b.gk, b.gv, SUM(s.flows)::UBIGINT, \
         SUM(s.b)::UBIGINT \
         FROM s JOIN g a ON s.src_ip = a.ip JOIN g b ON s.dst_ip = b.ip \
         WHERE a.gk <> b.gk OR a.gv <> b.gv GROUP BY a.gk, a.gv, b.gk, b.gv",
    );
    let out = q.rows(&tx, |r| {
        Ok((
            r.get::<_, i32>(0)?,
            GroupSel {
                kind: r.get(1)?,
                key: r.get(2)?,
            },
            match r.get::<_, Option<u8>>(3)? {
                Some(kind) => Some(GroupSel {
                    kind,
                    key: r.get(4)?,
                }),
                None => None,
            },
            r.get::<_, u64>(5)?,
            r.get::<_, u64>(6)?,
        ))
    })?;
    let named = named_groups(nets);
    let mut groups = Vec::new();
    let mut edges = Vec::new();
    for (tag, a, b, n, bytes) in out {
        if tag == 0 {
            groups.push(NetGroup {
                host_count: n,
                bytes,
                ..group_info(nets, &named, a)
            });
        } else if let Some(b) = b {
            edges.push(GroupEdge {
                src: group_info(nets, &named, a).id,
                dst: group_info(nets, &named, b).id,
                bytes,
                flows: n,
            });
        }
    }
    groups.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.id.cmp(&b.id)));
    edges.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| (&a.src, &a.dst).cmp(&(&b.src, &b.dst)))
    });

    Ok(NetworksResponse {
        groups,
        edges,
        hosts: Vec::new(),
        host_edges: Vec::new(),
    })
}

/// Top `limit` (clamped to 1..=100) source → service → destination paths by
/// bytes. Rows with the same service label (e.g. DNS over TCP and UDP) are
/// merged.
///
/// Approximation at the over-fetch boundary: SQL ranks the unmerged
/// `(src, dst, proto, dst_port)` rows and keeps `3 × limit` (at most 300)
/// before the merge. A path whose label is split over several rows that
/// each fall below that cut is missed, or its merged total is too low when
/// only some of its rows made the cut, so the last few paths of the list
/// can be slightly off. The first paths, which stand far above the cut,
/// are exact. `first` / `last` are the first and last rollup buckets seen:
/// minute precision at the edges of the range, hour precision in its whole
/// hours (see [`Params::reads`](super::Params)).
pub fn paths(c: &Connection, data_dir: &Path, p: &Params, limit: usize) -> QResult<PathsResponse> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    // Rank on sums only, then find the dominant `app_proto` of the top paths
    // alone (a second, cheap scan joined to at most 300 rows): `arg_max` on
    // strings over every row costs more than the scan.
    let mut q = Sql::new("WITH s AS NOT MATERIALIZED (");
    q.append(&conv_rows(&tx, data_dir, p)?);
    q.push(
        "), t AS (SELECT src_ip, dst_ip, proto, dst_port, \
         SUM(bytes_ts + bytes_tc) AS bytes, SUM(flows) AS flows, \
         MIN(bucket) AS first, MAX(bucket) AS last \
         FROM s GROUP BY src_ip, dst_ip, proto, dst_port \
         ORDER BY bytes DESC, src_ip, dst_ip, proto, dst_port LIMIT ",
    );
    // Over-fetch: rows that share a label (TCP/53 and UDP/53 are both
    // `DNS/53`) are merged below, which can pull later rows into the top.
    let limit = limit.clamp(1, 100);
    q.bind(Value::UBigInt((limit * 3).min(300) as u64));
    q.push(
        "), a AS (SELECT t.src_ip, t.dst_ip, t.proto, t.dst_port, \
         arg_max(s.app_proto, s.bytes_ts + s.bytes_tc) AS app \
         FROM s JOIN t ON s.src_ip = t.src_ip AND s.dst_ip = t.dst_ip \
         AND s.proto = t.proto AND s.dst_port IS NOT DISTINCT FROM t.dst_port \
         GROUP BY t.src_ip, t.dst_ip, t.proto, t.dst_port) \
         SELECT t.src_ip, t.dst_ip, t.proto, t.dst_port, a.app, t.bytes::UBIGINT, \
         t.flows::UBIGINT, epoch_us(t.first), epoch_us(t.last) \
         FROM t LEFT JOIN a ON a.src_ip = t.src_ip AND a.dst_ip = t.dst_ip \
         AND a.proto = t.proto AND a.dst_port IS NOT DISTINCT FROM t.dst_port \
         ORDER BY t.bytes DESC, t.src_ip, t.dst_ip, t.proto, t.dst_port",
    );
    let rows: Vec<FlowPath> = q.rows(&tx, |r| {
        Ok(FlowPath {
            src: ip_text(r.get(0)?),
            dst: ip_text(r.get(1)?),
            service: service_label(
                &r.get::<_, String>(2)?,
                r.get(3)?,
                r.get::<_, Option<String>>(4)?.as_deref(),
            ),
            bytes: r.get(5)?,
            flows: r.get(6)?,
            first: from_micros(r.get(7)?),
            last: from_micros(r.get(8)?),
        })
    })?;
    // Merge by (src, service, dst): the web keys paths by that triple.
    let mut merged: Vec<FlowPath> = Vec::with_capacity(rows.len());
    let mut at: HashMap<(String, String, String), usize> = HashMap::new();
    for r in rows {
        let key = (r.src.clone(), r.service.clone(), r.dst.clone());
        match at.get(&key) {
            Some(&i) => {
                let m = &mut merged[i];
                m.bytes += r.bytes;
                m.flows += r.flows;
                m.first = m.first.min(r.first);
                m.last = m.last.max(r.last);
            }
            None => {
                at.insert(key, merged.len());
                merged.push(r);
            }
        }
    }
    merged.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| (&a.src, &a.service, &a.dst).cmp(&(&b.src, &b.service, &b.dst)))
    });
    merged.truncate(limit);
    Ok(PathsResponse { paths: merged })
}

/// Top `limit` (clamped to 1..=100) hosts by bytes in + out, ranked from 1.
pub fn top_talkers(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    limit: usize,
) -> QResult<Vec<TopTalker>> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    // Host rollups when no filter applies (fewer rows); otherwise both ends
    // of the filtered conversations.
    let mut q = if p.filtered() {
        let mut q = Sql::new("WITH s AS (");
        q.append(&conv_rows(&tx, data_dir, p)?);
        q.push(
            "), x AS (SELECT src_ip AS ip, bytes_ts AS o, bytes_tc AS i FROM s UNION ALL \
             SELECT dst_ip, bytes_tc, bytes_ts FROM s)",
        );
        q
    } else {
        let mut q = Sql::new("WITH x AS (SELECT ip, bytes_out AS o, bytes_in AS i FROM (");
        q.append(&rollup_rows(&tx, data_dir, p, Family::Host, None)?);
        q.push("))");
        q
    };
    q.push(
        " SELECT ip, SUM(o)::UBIGINT, SUM(i)::UBIGINT FROM x \
         GROUP BY ip ORDER BY SUM(o) + SUM(i) DESC, ip LIMIT ",
    );
    q.bind(Value::UBigInt(limit.clamp(1, 100) as u64));
    let rows = q.rows(&tx, |r| {
        Ok((
            r.get::<_, u128>(0)?,
            r.get::<_, u64>(1)?,
            r.get::<_, u64>(2)?,
        ))
    })?;
    let ips: Vec<u128> = rows.iter().map(|r| r.0).collect();
    let names = best_names(&tx, &p.dataset, &ips)?;
    Ok(rows
        .into_iter()
        .enumerate()
        .map(|(i, (ip, bytes_out, bytes_in))| TopTalker {
            ip: ip_text(ip),
            label: label_for(ip, &names),
            rank: i as u32 + 1,
            bytes_out,
            bytes_in,
        })
        .collect())
}

/// Hosts of the dataset seen in the range, by exact IP, CIDR, IP prefix
/// (`10.0.1.`, `10.0.1.1`, `fe80::`), MAC prefix (any separators or case)
/// or name substring; at most 20, deduplicated, in that order of kinds.
/// Text over 100 characters is refused; empty text finds nothing.
pub fn search(c: &Connection, data_dir: &Path, p: &Params, q: &str) -> QResult<Vec<SearchHit>> {
    let _ = data_dir; // hosts / host_names are not archived
    if q.chars().count() > MAX_QUERY_CHARS {
        return Err(QueryError::Invalid(format!(
            "recherche trop longue : {MAX_QUERY_CHARS} caractères au plus"
        )));
    }
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    let q = q.trim();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let mut hits: Vec<(u128, String, &str)> = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |found: Vec<(u128, String)>, kind: &'static str, hits: &mut Vec<_>| {
        for (ip, matched) in found {
            if hits.len() < MAX_SEARCH_HITS && seen.insert(ip) {
                hits.push((ip, matched, kind));
            }
        }
    };

    if q.contains('/') {
        if let Ok(cidr) = Cidr::parse(q) {
            let found = hosts_in(&tx, p, &[(cidr.start, cidr.end)])?;
            let text = cidr.text();
            add(
                found.into_iter().map(|ip| (ip, text.clone())).collect(),
                "cidr",
                &mut hits,
            );
        }
    } else {
        // IPv4 text is always a prefix (`10.0.1.1` also finds `10.0.1.10`);
        // a complete IPv6 address is exact.
        let ranges = match parse_ip(q) {
            Some(v) if q.contains(':') && !q.ends_with("::") => vec![(v, v)],
            _ => ip_prefix_ranges(q),
        };
        if !ranges.is_empty() {
            let found = hosts_in(&tx, p, &ranges)?;
            add(
                found.into_iter().map(|ip| (ip, ip_text(ip))).collect(),
                "ip",
                &mut hits,
            );
        }
        if hits.len() < MAX_SEARCH_HITS
            && let Some(hex) = mac_prefix(q)
        {
            add(hosts_by_mac(&tx, p, &hex)?, "mac", &mut hits);
        }
        if hits.len() < MAX_SEARCH_HITS {
            add(hosts_by_name(&tx, p, q)?, "name", &mut hits);
        }
    }

    let ips: Vec<u128> = hits.iter().map(|h| h.0).collect();
    let names = best_names(&tx, &p.dataset, &ips)?;
    Ok(hits
        .into_iter()
        .map(|(ip, matched, kind)| SearchHit {
            ip: ip_text(ip),
            label: label_for(ip, &names),
            matched,
            kind: kind.into(),
        })
        .collect())
}

/// `hosts` of the dataset active in the range (`last_seen >= from`,
/// `first_seen < to`).
fn hosts_active(p: &Params) -> Sql {
    let mut s = Sql::new("dataset = ");
    s.bind(Value::Text(p.dataset.clone()));
    s.push(" AND last_seen >= ").bind(ts(p.from));
    s.push(" AND first_seen < ").bind(ts(p.to));
    s
}

fn hosts_in(c: &Connection, p: &Params, ranges: &[(u128, u128)]) -> QResult<Vec<u128>> {
    let mut s = Sql::new("SELECT ip FROM hosts WHERE ");
    s.append(&hosts_active(p))
        .push(" AND ")
        .append(&ranges_pred("ip", ranges));
    s.push(" ORDER BY ip LIMIT ")
        .bind(Value::UBigInt(MAX_SEARCH_HITS as u64));
    s.rows(c, |r| r.get::<_, u128>(0))
}

fn hosts_by_mac(c: &Connection, p: &Params, hex: &str) -> QResult<Vec<(u128, String)>> {
    let mut s = Sql::new("SELECT ip, mac FROM hosts WHERE ");
    s.append(&hosts_active(p));
    s.push(
        " AND mac IS NOT NULL AND \
         replace(replace(replace(lower(mac), ':', ''), '-', ''), '.', '') LIKE ",
    );
    // `hex` is only [0-9a-f]: no LIKE wildcard to escape.
    s.bind(Value::Text(format!("{hex}%")));
    s.push(" ORDER BY ip LIMIT ")
        .bind(Value::UBigInt(MAX_SEARCH_HITS as u64));
    s.rows(c, |r| Ok((r.get(0)?, r.get(1)?)))
}

fn hosts_by_name(c: &Connection, p: &Params, q: &str) -> QResult<Vec<(u128, String)>> {
    let pattern = format!("%{}%", like_escape(&q.to_lowercase()));
    let mut s = Sql::new("SELECT ip, name FROM host_names WHERE dataset = ");
    s.bind(Value::Text(p.dataset.clone()));
    s.push(" AND last_seen >= ").bind(ts(p.from));
    s.push(" AND first_seen < ").bind(ts(p.to));
    s.push(" AND lower(name) LIKE ").bind(Value::Text(pattern));
    s.push(
        " ESCAPE '\\' QUALIFY row_number() OVER (PARTITION BY ip ORDER BY count DESC, name) = 1 \
         ORDER BY count DESC, ip LIMIT ",
    );
    s.bind(Value::UBigInt(MAX_SEARCH_HITS as u64));
    s.rows(c, |r| Ok((r.get(0)?, r.get(1)?)))
}

/// Escapes `\`, `%` and `_` for `LIKE … ESCAPE '\'`.
fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Lower-case hex digits of a MAC prefix (`00:50:56`, `00-50-56-AA`,
/// `3C22FB`), or `None` if `q` does not look like one.
fn mac_prefix(q: &str) -> Option<String> {
    if !q
        .chars()
        .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '-')
    {
        return None;
    }
    let hex: String = q
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let separated = q.contains(':') || q.contains('-');
    let ok = hex.len() <= 12 && (hex.len() >= 4 || (separated && hex.len() >= 2));
    ok.then_some(hex)
}

/// Contiguous runs of the values in `0..=max` whose text (no leading zeros,
/// radix 10 or 16) starts with `partial`.
fn text_prefix_runs(partial: &str, radix: u32, max: u32) -> Vec<(u32, u32)> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for v in 0..=max {
        let text = if radix == 16 {
            format!("{v:x}")
        } else {
            v.to_string()
        };
        if text.starts_with(partial) {
            match runs.last_mut() {
                Some((_, hi)) if *hi + 1 == v => *hi = v,
                _ => runs.push((v, v)),
            }
        }
    }
    runs
}

/// IP ranges matching a typed IP prefix: IPv4 `10.0.1.` / `10.0.1.1` (needs
/// a dot), IPv6 `fe80::` / `2001:db8:` / `2001:db` (needs a colon, no
/// inner `::`). Empty if `q` is not such a prefix.
fn ip_prefix_ranges(q: &str) -> Vec<(u128, u128)> {
    let q = q.to_ascii_lowercase();
    if q.contains('.') && !q.contains(':') {
        prefix_ranges(&q, '.', 10, 8, 4)
            .into_iter()
            .map(|(lo, hi)| {
                let mapped = 0xffff_u128 << 32;
                (mapped | lo, mapped | hi)
            })
            .collect()
    } else if q.contains(':') && !q.contains('.') {
        let trimmed = q.trim_end_matches(':');
        if trimmed.is_empty() || trimmed.contains("::") || q.ends_with(":::") {
            return Vec::new();
        }
        // `fe80::` and `fe80:` both mean "the groups typed so far".
        let normal = if q.ends_with(':') {
            format!("{trimmed}:")
        } else {
            q.clone()
        };
        prefix_ranges(&normal, ':', 16, 16, 8)
    } else {
        Vec::new()
    }
}

/// Ranges for `parts` complete fields of `bits` each (out of `fields`)
/// separated by `sep`, the last one possibly partial. Values are relative to
/// a `fields * bits`-bit address.
fn prefix_ranges(q: &str, sep: char, radix: u32, bits: u32, fields: usize) -> Vec<(u128, u128)> {
    let parts: Vec<&str> = q.split(sep).collect();
    let (complete, partial) = parts.split_at(parts.len() - 1);
    let partial = partial[0];
    let max = (1u32 << bits) - 1;
    let digits = if radix == 16 { 4 } else { 3 };
    let field = |s: &str| -> Option<u32> {
        if s.is_empty() || s.len() > digits {
            return None;
        }
        u32::from_str_radix(s, radix).ok().filter(|v| *v <= max)
    };
    let Some(values) = complete
        .iter()
        .map(|s| field(s))
        .collect::<Option<Vec<u32>>>()
    else {
        return Vec::new();
    };
    if values.len() >= fields || (!partial.is_empty() && values.len() + 1 > fields) {
        return Vec::new();
    }
    if !partial.is_empty() && (partial.len() > digits || field(partial).is_none()) {
        return Vec::new();
    }
    let total = bits * fields as u32;
    let mut base: u128 = 0;
    for v in &values {
        base = (base << bits) | u128::from(*v);
    }
    let shift = |n: usize| total - bits * n as u32;
    let low_mask = |s: u32| if s == 0 { 0 } else { (1u128 << s) - 1 };
    if partial.is_empty() {
        let s = shift(values.len());
        let lo = base << s;
        return vec![(lo, lo | low_mask(s))];
    }
    let s = shift(values.len() + 1);
    text_prefix_runs(partial, radix, max)
        .into_iter()
        .map(|(a, b)| {
            let lo = ((base << bits) | u128::from(a)) << s;
            let hi = (((base << bits) | u128::from(b)) << s) | low_mask(s);
            (lo, hi)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(s: &str) -> u128 {
        parse_ip(s).unwrap()
    }

    #[test]
    fn ipv4_prefix_ranges() {
        assert_eq!(
            ip_prefix_ranges("10.0.1."),
            vec![(v4("10.0.1.0"), v4("10.0.1.255"))]
        );
        assert_eq!(
            ip_prefix_ranges("10.0.1.1"),
            vec![
                (v4("10.0.1.1"), v4("10.0.1.1")),
                (v4("10.0.1.10"), v4("10.0.1.19")),
                (v4("10.0.1.100"), v4("10.0.1.199")),
            ]
        );
        assert_eq!(
            ip_prefix_ranges("10.2"),
            vec![
                (v4("10.2.0.0"), v4("10.2.255.255")),
                (v4("10.20.0.0"), v4("10.29.255.255")),
                (v4("10.200.0.0"), v4("10.255.255.255")),
            ]
        );
        assert!(ip_prefix_ranges("10.0.1.256").is_empty());
        assert!(ip_prefix_ranges("1.2.3.4.").is_empty());
        assert!(ip_prefix_ranges("a.b").is_empty());
        assert!(ip_prefix_ranges("10").is_empty());
    }

    #[test]
    fn ipv6_prefix_ranges() {
        assert_eq!(
            ip_prefix_ranges("fe80::"),
            vec![(v4("fe80::"), v4("fe80:ffff:ffff:ffff:ffff:ffff:ffff:ffff"))]
        );
        assert_eq!(
            ip_prefix_ranges("2001:DB8:"),
            vec![(
                v4("2001:db8::"),
                v4("2001:db8:ffff:ffff:ffff:ffff:ffff:ffff")
            )]
        );
        assert_eq!(ip_prefix_ranges("2001:db").len(), 3);
        assert!(ip_prefix_ranges("2001::1:").is_empty());
        assert!(ip_prefix_ranges("::").is_empty());
    }

    #[test]
    fn mac_prefixes() {
        assert_eq!(mac_prefix("00:50:56").as_deref(), Some("005056"));
        assert_eq!(mac_prefix("00-50-56-AA").as_deref(), Some("005056aa"));
        assert_eq!(mac_prefix("3C22FB").as_deref(), Some("3c22fb"));
        assert_eq!(mac_prefix("abc"), None);
        assert_eq!(mac_prefix("10.0.1."), None);
        assert_eq!(mac_prefix("example"), None);
    }

    #[test]
    fn like_escaping() {
        assert_eq!(like_escape(r"a%b_c\d"), r"a\%b\_c\\d");
    }
}
