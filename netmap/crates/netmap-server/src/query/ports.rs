//! Ports and protocols dashboard (Task 21, `/ports`).
//!
//! Every query reads the conversation rollups only, through
//! [`rollup_rows`] / [`rollup_rows_in`] (one read transaction, bounded by day
//! and bucket, the shared `proto` / `port` filters applied), never raw flows.
//!
//! - **Ports** are `(proto, port)` pairs of flows that have ports (port-less
//!   ICMP / IPv6-ICMP flows are left out). The destination side groups by
//!   `dst_port`; the source side by the kept `src_port`
//!   ([`kept_src_port`](super::kept_src_port)), every other source port
//!   folding into **one** "éphémère" row (`port: None`) whatever its
//!   protocol (its `proto` lists them, `TCP/UDP`).
//! - `servers` count the distinct hosts that own the port (the ones using
//!   it), `clients` their peers: on the destination side and on the
//!   éphémère row, servers = destinations and clients = sources; for a kept
//!   source port (a DNS server answering from 53), servers = sources and
//!   clients = destinations.
//! - `service` is the bare name of [`service_label`] (`SMB`, `DNS`), empty
//!   when the port has no name; the dominant `app_proto` (by flows) decides.
//! - **New** (`is_new`): the pair is absent from the rollups of the previous
//!   window `[start - min(to - from, 7 d), start)` on the same side and
//!   dataset, `start` being the first bucket read for the range (so the two
//!   windows never overlap). The éphémère row is never new.

use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use duckdb::Connection;
use duckdb::types::Value;
use netmap_types::{PortHeatmap, PortStat, PortTalker, PortsKpis, ProtoStat};

use super::host::{Reads, timeline_grid};
use super::{
    Family, Grain, Params, QResult, Span, Sql, best_names, check_params, check_proto, from_micros,
    label_for, proto_pred, rollup_rows, rollup_rows_in, service_label,
};
use crate::net::ip_text;

/// Which port of the flows the list groups by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortSide {
    Dst,
    Src,
}

impl PortSide {
    /// `dst` or `src`; anything else is a French error.
    pub fn parse(s: &str) -> QResult<PortSide> {
        match s {
            "dst" => Ok(PortSide::Dst),
            "src" => Ok(PortSide::Src),
            _ => super::invalid(format!(
                "paramètre « by » invalide : « {} » (dst ou src attendu)",
                s.chars().take(16).collect::<String>()
            )),
        }
    }

    fn col(self) -> &'static str {
        match self {
            PortSide::Dst => "dst_port",
            PortSide::Src => "src_port",
        }
    }
}

/// Predicate keeping flows with ports.
const HAS_PORTS: &str = "dst_port IS NOT NULL";
/// Predicate keeping usable application protocols.
const HAS_APP: &str =
    "app_proto IS NOT NULL AND trim(app_proto) <> '' AND lower(trim(app_proto)) <> 'failed'";

/// The service name of a port: [`service_label`] without its `/port`, empty
/// when that is just the protocol (`TCP/8443`).
fn service_name(proto: &str, port: u16, app: Option<&str>) -> String {
    let label = service_label(proto, Some(port), app);
    let name = label
        .strip_suffix(&format!("/{port}"))
        .unwrap_or(&label)
        .to_owned();
    if name.eq_ignore_ascii_case(proto) {
        String::new()
    } else {
        name
    }
}

/// The params of the window before `p` (see the module docs) and its rollup
/// reads. When that window is read in hours but `start` is mid-hour (a
/// minute-grain range whose previous window begins beyond the minute
/// retention), the hour reads stop at the hour holding `start` and the rest
/// of that hour, `[floor_hour(start), start)`, is read in minutes (within
/// retention: it is adjacent to the current range), so the windows never
/// overlap.
fn previous(p: &Params) -> (Params, Reads) {
    let start = p
        .reads()
        .iter()
        .flat_map(|(_, spans)| spans.iter().map(|s| s.0))
        .min()
        .unwrap_or(p.from);
    let span = (p.to - p.from).min(TimeDelta::days(7));
    let pv = Params {
        from: start - span,
        to: start,
        ..p.clone()
    };
    let mut reads = pv.reads();
    let hour = start.duration_trunc(TimeDelta::hours(1)).unwrap_or(start);
    if pv.grain() == Grain::Hour && hour < start {
        let hours: Vec<Span> = reads
            .iter()
            .flat_map(|(_, spans)| spans.iter().copied())
            .filter_map(|(a, b)| (a < hour).then_some((a, b.min(hour))))
            .collect();
        reads = Vec::new();
        if !hours.is_empty() {
            reads.push((Grain::Hour, hours));
        }
        reads.push((Grain::Minute, vec![(hour, start)]));
    }
    (pv, reads)
}

/// Top `limit` (clamped to 1..=200) ports of one side, by bytes (in + out)
/// then flows; see the module docs for the éphémère row and `is_new`.
pub fn ports(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    by: PortSide,
    limit: usize,
) -> QResult<Vec<PortStat>> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    let col = by.col();
    // The host that owns the port is its server: the source for a kept
    // source port, else (destination side, éphémère row) the destination.
    let (cl, sv) = match by {
        PortSide::Dst => ("src_ip", "dst_ip"),
        PortSide::Src => (
            "CASE WHEN src_port IS NULL THEN src_ip ELSE dst_ip END",
            "CASE WHEN src_port IS NULL THEN dst_ip ELSE src_ip END",
        ),
    };
    let has = Sql::new(HAS_PORTS);
    let mut q = Sql::new("WITH s AS NOT MATERIALIZED (");
    q.append(&rollup_rows(&tx, data_dir, p, Family::Conv, Some(&has))?);
    q.push("), pv AS (");
    q.append(&{
        let (pv, reads) = previous(p);
        rollup_rows_in(&tx, data_dir, &pv, Family::Conv, reads, Some(&has))?
    });
    // The key's proto is NULL on the éphémère row (one row for all protos).
    q.push(&format!(
        "), g AS (SELECT CASE WHEN {col} IS NULL THEN NULL ELSE upper(proto) END AS kp, \
         {col} AS port, \
         array_to_string(list_sort(list_distinct(list(upper(proto)))), '/') AS pr, \
         SUM(flows)::UBIGINT AS f, SUM(bytes_ts + bytes_tc)::UBIGINT AS b, \
         count(DISTINCT {cl})::UBIGINT AS cl, count(DISTINCT {sv})::UBIGINT AS sv \
         FROM s GROUP BY kp, port ORDER BY b DESC, f DESC, kp, port LIMIT "
    ));
    q.bind(Value::UBigInt(limit.clamp(1, 200) as u64));
    q.push(&format!(
        "), a AS (SELECT g.kp, g.port, arg_max(s.app_proto, s.flows) AS app \
         FROM s JOIN g ON upper(s.proto) = g.kp AND s.{col} = g.port WHERE {HAS_APP} \
         GROUP BY g.kp, g.port), \
         o AS (SELECT DISTINCT upper(pv.proto) AS kp, pv.{col} AS port FROM pv \
         SEMI JOIN g ON upper(pv.proto) = g.kp AND pv.{col} = g.port) \
         SELECT g.pr, g.port, a.app, g.f, g.b, g.cl, g.sv, \
         (g.port IS NOT NULL AND o.port IS NULL) AS new \
         FROM g LEFT JOIN a ON a.kp = g.kp AND a.port = g.port \
         LEFT JOIN o ON o.kp = g.kp AND o.port = g.port \
         ORDER BY g.b DESC, g.f DESC, g.kp, g.port"
    ));
    q.rows(&tx, |r| {
        let proto: String = r.get(0)?;
        let port: Option<u16> = r.get(1)?;
        let app: Option<String> = r.get(2)?;
        Ok(PortStat {
            service: port.map_or_else(String::new, |n| service_name(&proto, n, app.as_deref())),
            port,
            proto,
            flows: r.get(3)?,
            bytes: r.get(4)?,
            clients: r.get(5)?,
            servers: r.get(6)?,
            is_new: r.get(7)?,
        })
    })
}

/// Transport protocols (`TCP`, `UDP`, `ICMP` — IPv6-ICMP folded into ICMP —
/// and any other, upper-case) and application protocols (`app_proto`,
/// lower-case, empty and `failed` left out), busiest first per layer.
/// `hosts` counts the distinct sources and destinations. The transport
/// layer's flows add up to every flow of the range; the application layer's
/// may add up to less (flows without a recognised `app_proto`).
pub fn protocols(c: &Connection, data_dir: &Path, p: &Params) -> QResult<Vec<ProtoStat>> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    let mut q = Sql::new("WITH s AS NOT MATERIALIZED (");
    q.append(&rollup_rows(&tx, data_dir, p, Family::Conv, None)?);
    q.push(&format!(
        "), t AS NOT MATERIALIZED (SELECT CASE WHEN upper(proto) IN ('ICMP', 'IPV6-ICMP') \
         THEN 'ICMP' ELSE upper(proto) END AS name, 'transport' AS layer, \
         src_ip, dst_ip, flows, bytes_ts + bytes_tc AS b FROM s \
         UNION ALL SELECT lower(trim(app_proto)), 'application', src_ip, dst_ip, flows, \
         bytes_ts + bytes_tc FROM s WHERE {HAS_APP}), \
         sums AS (SELECT name, layer, SUM(flows)::UBIGINT AS f, SUM(b)::UBIGINT AS b \
         FROM t GROUP BY name, layer), \
         h AS (SELECT name, layer, count(DISTINCT ip)::UBIGINT AS n FROM \
         (SELECT name, layer, src_ip AS ip FROM t UNION ALL SELECT name, layer, dst_ip FROM t) \
         GROUP BY name, layer) \
         SELECT sums.name, sums.layer, sums.f, sums.b, h.n FROM sums \
         JOIN h ON h.name = sums.name AND h.layer = sums.layer \
         ORDER BY sums.layer DESC, sums.f DESC, sums.name"
    ));
    q.rows(&tx, |r| {
        Ok(ProtoStat {
            name: r.get(0)?,
            layer: r.get(1)?,
            flows: r.get(2)?,
            bytes: r.get(3)?,
            hosts: r.get(4)?,
        })
    })
}

/// Top `limit` (clamped to 1..=100) client → server pairs of a port, by
/// bytes. Always keyed by the **destination** port (`dst_port == port`, the
/// server being the destination), whichever side the user browsed from.
/// `proto` is case-insensitive (`ICMP` also matches IPv6-ICMP). `first` /
/// `last` are the start of the first / last rollup bucket with traffic.
pub fn port_talkers(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    proto: &str,
    port: u16,
    limit: usize,
) -> QResult<Vec<PortTalker>> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    check_proto(proto)?;
    let mut pred = Sql::new("dst_port = ");
    pred.bind(Value::USmallInt(port))
        .push(" AND ")
        .append(&proto_pred(proto));
    let mut q = Sql::new("WITH s AS (");
    q.append(&rollup_rows(&tx, data_dir, p, Family::Conv, Some(&pred))?);
    q.push(
        ") SELECT src_ip, dst_ip, SUM(bytes_ts + bytes_tc)::UBIGINT AS b, \
         SUM(flows)::UBIGINT, epoch_us(MIN(bucket)), epoch_us(MAX(bucket)) FROM s \
         GROUP BY src_ip, dst_ip ORDER BY b DESC, src_ip, dst_ip LIMIT ",
    );
    q.bind(Value::UBigInt(limit.clamp(1, 100) as u64));
    let rows = q.rows(&tx, |r| {
        Ok((
            r.get::<_, u128>(0)?,
            r.get::<_, u128>(1)?,
            r.get::<_, u64>(2)?,
            r.get::<_, u64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)?,
        ))
    })?;
    let mut ips: Vec<u128> = rows.iter().flat_map(|r| [r.0, r.1]).collect();
    ips.sort_unstable();
    ips.dedup();
    let names = best_names(&tx, &p.dataset, &ips)?;
    Ok(rows
        .into_iter()
        .map(|(src, dst, bytes, flows, first, last)| PortTalker {
            client: ip_text(src),
            client_label: label_for(src, &names),
            server: ip_text(dst),
            server_label: label_for(dst, &names),
            bytes,
            flows,
            first: from_micros(first),
            last: from_micros(last),
        })
        .collect())
}

/// Flows per step of the top `limit` (clamped to 1..=24) destination ports
/// by flows, on the host timeline's grid (Task 8 step rule, every bucket
/// present, zeros where nothing happened). Rows are labelled with
/// [`service_label`] (`SMB/445`, `TCP/4444`); ports sharing a label (TCP and
/// UDP 53 are both `DNS/53`) are one row.
pub fn port_heatmap(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    limit: usize,
) -> QResult<PortHeatmap> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    let limit = limit.clamp(1, 24);
    let (step, start, reads) = timeline_grid(p);
    let step_us = step.num_microseconds().unwrap_or(60_000_000);
    let mut buckets: Vec<DateTime<Utc>> = Vec::new();
    let mut t = start;
    while t < p.to {
        buckets.push(t);
        t += step;
    }
    let has = Sql::new(HAS_PORTS);
    let mut q = Sql::new("WITH s AS NOT MATERIALIZED (");
    q.append(&rollup_rows_in(
        &tx,
        data_dir,
        p,
        Family::Conv,
        reads,
        Some(&has),
    )?);
    // Over-fetch: rows sharing a label merge below.
    q.push(
        "), top AS (SELECT upper(proto) AS pr, dst_port AS port, SUM(flows) AS f FROM s \
         GROUP BY pr, port ORDER BY f DESC, pr, port LIMIT ",
    );
    q.bind(Value::UBigInt(2 * limit as u64));
    q.push(&format!(
        "), a AS (SELECT top.pr, top.port, arg_max(s.app_proto, s.flows) AS app \
         FROM s JOIN top ON upper(s.proto) = top.pr AND s.dst_port = top.port \
         WHERE {HAS_APP} GROUP BY top.pr, top.port), \
         c AS (SELECT upper(s.proto) AS pr, s.dst_port AS port, epoch_us(s.bucket) // "
    ));
    q.bind(Value::BigInt(step_us));
    q.push(
        " AS k, SUM(s.flows)::UBIGINT AS f FROM s \
         SEMI JOIN top ON upper(s.proto) = top.pr AND s.dst_port = top.port \
         GROUP BY pr, port, k) \
         SELECT top.pr, top.port, a.app, c.k, c.f FROM top \
         LEFT JOIN a ON a.pr = top.pr AND a.port = top.port \
         JOIN c ON c.pr = top.pr AND c.port = top.port \
         ORDER BY top.f DESC, top.pr, top.port",
    );
    let rows = q.rows(&tx, |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, u16>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, u64>(4)?,
        ))
    })?;
    let first_k = start.timestamp_micros() / step_us;
    let mut labels: Vec<String> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut flows: Vec<Vec<u64>> = Vec::new();
    for (proto, port, app, k, f) in rows {
        let label = service_label(&proto, Some(port), app.as_deref());
        let i = *at.entry(label.clone()).or_insert_with(|| {
            labels.push(label);
            flows.push(vec![0; buckets.len()]);
            flows.len() - 1
        });
        if let Some(cell) = usize::try_from(k - first_k)
            .ok()
            .and_then(|j| flows[i].get_mut(j))
        {
            *cell += f;
        }
    }
    let mut order: Vec<usize> = (0..labels.len()).collect();
    let totals: Vec<u64> = flows.iter().map(|r| r.iter().sum()).collect();
    order.sort_by(|&a, &b| totals[b].cmp(&totals[a]).then_with(|| a.cmp(&b)));
    order.truncate(limit);
    Ok(PortHeatmap {
        step_secs: step.num_seconds() as u32,
        ports: order.iter().map(|&i| labels[i].clone()).collect(),
        buckets,
        flows: order
            .iter()
            .map(|&i| std::mem::take(&mut flows[i]))
            .collect(),
    })
}

/// The four tiles: distinct destination `(proto, port)` pairs, distinct
/// application protocols, destination pairs new in the range (see the module
/// docs), and the TLS share of bytes (`app_proto = tls`, in + out, over all
/// bytes, × 100; 0 when there is no byte, never NaN).
pub fn ports_kpis(c: &Connection, data_dir: &Path, p: &Params) -> QResult<PortsKpis> {
    let tx = c.unchecked_transaction()?;
    check_params(&tx, p)?;
    let has = Sql::new(HAS_PORTS);
    let mut q = Sql::new("WITH s AS NOT MATERIALIZED (");
    q.append(&rollup_rows(&tx, data_dir, p, Family::Conv, None)?);
    q.push("), pv AS (");
    q.append(&{
        let (pv, reads) = previous(p);
        rollup_rows_in(&tx, data_dir, &pv, Family::Conv, reads, Some(&has))?
    });
    q.push(&format!(
        "), d AS (SELECT DISTINCT upper(proto) AS pr, dst_port FROM s WHERE {HAS_PORTS}) \
         SELECT (SELECT count(*) FROM d)::UBIGINT, \
         (SELECT count(DISTINCT lower(trim(app_proto))) FROM s WHERE {HAS_APP})::UBIGINT, \
         (SELECT count(*) FROM d ANTI JOIN pv \
          ON upper(pv.proto) = d.pr AND pv.dst_port = d.dst_port)::UBIGINT, \
         (SELECT COALESCE(SUM(bytes_ts + bytes_tc) FILTER \
          (WHERE lower(trim(app_proto)) = 'tls'), 0)::DOUBLE FROM s), \
         (SELECT COALESCE(SUM(bytes_ts + bytes_tc), 0)::DOUBLE FROM s)"
    ));
    let mut rows = q.rows(&tx, |r| {
        Ok((
            r.get::<_, u64>(0)?,
            r.get::<_, u64>(1)?,
            r.get::<_, u64>(2)?,
            r.get::<_, f64>(3)?,
            r.get::<_, f64>(4)?,
        ))
    })?;
    let (dst_ports, app_protocols, new_ports, tls, total) =
        rows.pop().unwrap_or((0, 0, 0, 0.0, 0.0));
    let pct = if total > 0.0 {
        (tls / total * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    Ok(PortsKpis {
        dst_ports,
        app_protocols,
        new_ports,
        tls_share_pct: if pct.is_finite() { pct } else { 0.0 },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_names() {
        assert_eq!(service_name("TCP", 445, Some("smb")), "SMB");
        assert_eq!(service_name("UDP", 53, Some("dns")), "DNS");
        assert_eq!(service_name("TCP", 443, Some("tls")), "HTTPS");
        assert_eq!(service_name("TCP", 8443, None), "");
        assert_eq!(service_name("TCP", 4444, Some("failed")), "");
    }

    #[test]
    fn sides_parse() {
        assert_eq!(PortSide::parse("dst").unwrap(), PortSide::Dst);
        assert_eq!(PortSide::parse("src").unwrap(), PortSide::Src);
        assert!(PortSide::parse("DST").is_err());
        assert!(PortSide::parse("").is_err());
    }

    /// Minute-grain range whose previous window starts beyond the minute
    /// retention: the hour reads stop at the hour holding `start`, and the
    /// rest of that hour is read in minutes, so nothing overlaps.
    #[test]
    fn previous_window_mixed_reads_at_retention_edge() {
        let t = |s: &str| -> DateTime<Utc> { DateTime::parse_from_rfc3339(s).unwrap().into() };
        let p = Params {
            now: t("2026-12-09T12:00:00Z"),
            ..Params::new("live", t("2026-12-02T12:30:00Z"), t("2026-12-04T12:00:00Z"))
        };
        assert_eq!(p.grain(), super::super::Grain::Minute);
        let start = t("2026-12-02T12:30:00Z");
        let (pv, reads) = previous(&p);
        assert_eq!(pv.to, start);
        assert_eq!(pv.grain(), super::super::Grain::Hour);
        for (grain, spans) in &reads {
            for (a, b) in spans {
                assert!(a < b && *b <= start, "{grain:?} {a} {b}");
                if *grain == super::super::Grain::Hour {
                    assert!(*b <= t("2026-12-02T12:00:00Z"), "{a} {b}");
                }
            }
        }
        assert!(reads.contains(&(
            super::super::Grain::Minute,
            vec![(t("2026-12-02T12:00:00Z"), start)]
        )));
    }

    #[test]
    fn previous_window_never_overlaps() {
        let t = |s: &str| -> DateTime<Utc> { DateTime::parse_from_rfc3339(s).unwrap().into() };
        let p = Params {
            now: t("2026-12-09T12:00:00Z"),
            ..Params::new("live", t("2026-12-06T08:30:00Z"), t("2026-12-09T12:00:00Z"))
        };
        let (pv, _) = previous(&p);
        // Hour grain reads from 08:00: the previous window ends there.
        assert_eq!(pv.to, t("2026-12-06T08:00:00Z"));
        assert_eq!(pv.to - pv.from, p.to - p.from);
        let p = Params::new("live", t("2026-11-01T00:00:00Z"), t("2026-12-01T00:00:00Z"));
        let (pv, _) = previous(&p);
        assert_eq!(pv.to - pv.from, TimeDelta::days(7));
    }
}
