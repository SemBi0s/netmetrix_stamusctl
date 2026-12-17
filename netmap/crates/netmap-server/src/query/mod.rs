//! Read-side queries for the API (spec §5.4–§5.5).
//!
//! Every query:
//! - validates its inputs first ([`QueryError::Invalid`] /
//!   [`QueryError::UnknownDataset`], French messages for the API);
//! - runs in **one read transaction** on the caller's connection, in which
//!   it calls [`scan_sql`] and then the query it feeds (so an archive commit
//!   can never hide rows in between);
//! - reads the rollups (`conv_1m` / `conv_1h` per [`Params::grain`]), never
//!   raw flows, bounded by day (partition pruning) and by bucket;
//! - binds every user value as a parameter (`?`); IP filters are integer
//!   ranges on `UHUGEINT`.

use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use duckdb::types::{TimeUnit, Value};
use duckdb::{Connection, OptionalExt, Row, params_from_iter};

use crate::net::{Networks, ip_text};
use crate::store::scan_sql;

pub mod dashboards;
pub mod datasets;
pub mod host;
pub mod ports;

/// Id of the node that folds the internal hosts beyond the limit.
pub const FOLDED_INTERNAL: &str = "autres:internal";
/// Id of the node that folds the external hosts beyond the limit.
pub const FOLDED_EXTERNAL: &str = "autres:external";
pub const FOLDED_INTERNAL_LABEL: &str = "Autres (internes)";
pub const FOLDED_EXTERNAL_LABEL: &str = "Autres (externes)";

/// Longest accepted range.
pub const MAX_SPAN_DAYS: i64 = 365;
/// Longest accepted search text, in characters.
pub const MAX_QUERY_CHARS: usize = 100;
/// Most search hits returned.
pub const MAX_SEARCH_HITS: usize = 20;

/// A query error. `Invalid` and `UnknownDataset` carry a French message
/// meant for the user (HTTP 400 / 404); `Internal` is a server fault;
/// `Unpack` is a server fault whose French message the user sees (500).
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    #[error("jeu de données inconnu : « {0} »")]
    UnknownDataset(String),
    #[error("{0}")]
    Invalid(String),
    #[error("erreur interne : {0:#}")]
    Internal(#[from] anyhow::Error),
    /// An archived (cold) day could not be unpacked for the query (design
    /// item 5). The message names the day and the root cause only (no
    /// path); the whole chain is logged.
    #[error("impossible de décompresser le jour archivé {day} ({table}) : {}", .cause.root_cause())]
    Unpack {
        day: String,
        table: String,
        cause: anyhow::Error,
    },
}

impl From<duckdb::Error> for QueryError {
    fn from(e: duckdb::Error) -> Self {
        QueryError::Internal(e.into())
    }
}

pub type QResult<T> = Result<T, QueryError>;

pub(crate) fn invalid<T>(msg: impl Into<String>) -> QResult<T> {
    Err(QueryError::Invalid(msg.into()))
}

/// Common query parameters (spec §5.5).
#[derive(Debug, Clone, PartialEq)]
pub struct Params {
    /// `live` or a replay id; must exist in `datasets` (`live` always does).
    pub dataset: String,
    /// Inclusive start (UTC).
    pub from: DateTime<Utc>,
    /// Exclusive end (UTC).
    pub to: DateTime<Utc>,
    /// Transport protocol, case-insensitive; `ICMP` also matches IPv6-ICMP.
    pub proto: Option<String>,
    /// Matches the destination port, or the source port where kept
    /// ([`kept_src_port`]).
    pub port: Option<u16>,
    /// The request's "now", for the minute-rollup retention window.
    pub now: DateTime<Utc>,
    /// Live minute-rollup retention (`NETMAP_RETENTION_MINUTE_DAYS`, 7).
    pub minute_days: u32,
    /// Live raw-table retention (`NETMAP_RETENTION_RAW_DAYS`, 30): the host
    /// page's raw lists answer a [`RawNotice`](netmap_types::RawNotice)
    /// when `from` is older.
    pub raw_days: u32,
}

impl Params {
    /// Params for `dataset` over `[from, to)`, no filter, `now` = wall clock,
    /// default minute retention.
    pub fn new(dataset: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Params {
        Params {
            dataset: dataset.to_owned(),
            from,
            to,
            proto: None,
            port: None,
            now: Utc::now(),
            minute_days: 7,
            raw_days: 30,
        }
    }

    /// [`grain_for`] the range, except that live minute rollups only cover
    /// the last `minute_days`: a range starting earlier reads hours.
    /// (Replays keep their minute rollups for their whole life.) With
    /// [`Grain::Hour`], `from` is truncated to the hour: the first hour's
    /// flows are counted whole (see [`Params::reads`]).
    pub fn grain(&self) -> Grain {
        match grain_for(self.from, self.to) {
            Grain::Minute
                if self.dataset == "live"
                    && self.from < self.now - TimeDelta::days(i64::from(self.minute_days)) =>
            {
                Grain::Hour
            }
            g => g,
        }
    }

    /// The rollup reads covering the range, as (grain, `[start, end)` bucket
    /// ranges); the ranges are disjoint, so their rows add up exactly.
    ///
    /// - [`Grain::Hour`]: hour rollups from `from` truncated to the hour, so
    ///   the first hour bucket may start up to 59 min before `from` (its
    ///   flows are counted whole).
    /// - [`Grain::Minute`]: hour rollups for the whole hours inside the range
    ///   (far fewer rows), minute rollups for the partial hours at both ends.
    ///   An hour bucket holds exactly the flows of its 60 minute buckets.
    pub(crate) fn reads(&self) -> Vec<(Grain, Vec<Span>)> {
        let trunc = |t: DateTime<Utc>, step| t.duration_trunc(step).unwrap_or(t);
        let hour = TimeDelta::hours(1);
        match self.grain() {
            Grain::Hour => vec![(Grain::Hour, vec![(trunc(self.from, hour), self.to)])],
            Grain::Minute => {
                let from = trunc(self.from, TimeDelta::minutes(1));
                let first_hour = trunc(from + hour - TimeDelta::microseconds(1), hour);
                let last_hour = trunc(self.to, hour);
                if first_hour >= last_hour {
                    return vec![(Grain::Minute, vec![(from, self.to)])];
                }
                let edges: Vec<_> = [(from, first_hour), (last_hour, self.to)]
                    .into_iter()
                    .filter(|(a, b)| a < b)
                    .collect();
                let mut out = vec![(Grain::Hour, vec![(first_hour, last_hour)])];
                if !edges.is_empty() {
                    out.push((Grain::Minute, edges));
                }
                out
            }
        }
    }

    /// Whether a proto or port filter applies (host rollups cannot apply one).
    pub(crate) fn filtered(&self) -> bool {
        self.proto.is_some() || self.port.is_some()
    }
}

/// A `[start, end)` bucket range.
pub(crate) type Span = (DateTime<Utc>, DateTime<Utc>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grain {
    Minute,
    Hour,
}

/// Minute rollups up to 2 days, hour rollups beyond (spec §5.2).
pub fn grain_for(from: DateTime<Utc>, to: DateTime<Utc>) -> Grain {
    if to - from <= TimeDelta::days(2) {
        Grain::Minute
    } else {
        Grain::Hour
    }
}

/// Parses `from` / `to` (RFC 3339, or relative to `now`: `-15m`, `-1h`,
/// `-24h`, `-7d`, `-<n>m|h|d`). `to` defaults to `now`. The range must be
/// non-empty and at most [`MAX_SPAN_DAYS`] long.
pub fn parse_range(
    from: &str,
    to: Option<&str>,
    now: DateTime<Utc>,
) -> QResult<(DateTime<Utc>, DateTime<Utc>)> {
    let from = parse_instant(from, now)?;
    let to = match to {
        Some(s) => parse_instant(s, now)?,
        None => now,
    };
    check_range(from, to)?;
    Ok((from, to))
}

pub(crate) fn parse_instant(s: &str, now: DateTime<Utc>) -> QResult<DateTime<Utc>> {
    let s = s.trim();
    if let Some(rel) = s.strip_prefix('-') {
        let bad = || QueryError::Invalid(format!("durée relative invalide : « {s} »"));
        let unit = rel.chars().last().ok_or_else(bad)?;
        let n: i64 = rel[..rel.len() - unit.len_utf8()]
            .parse()
            .ok()
            .filter(|n| *n > 0 && *n <= 100_000)
            .ok_or_else(bad)?;
        let d = match unit {
            'm' => TimeDelta::minutes(n),
            'h' => TimeDelta::hours(n),
            'd' => TimeDelta::days(n),
            _ => return Err(bad()),
        };
        return Ok(now - d);
    }
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| QueryError::Invalid(format!("date invalide : « {s} » (RFC 3339 attendu)")))
}

fn check_range(from: DateTime<Utc>, to: DateTime<Utc>) -> QResult<()> {
    // Bounds every later computation on the range (previous window, bucket
    // edges, day partitions) far from chrono's limits.
    let earliest = DateTime::<Utc>::UNIX_EPOCH;
    let latest = DateTime::from_timestamp_micros(253_402_300_799_999_999).unwrap_or(earliest);
    if from < earliest || to > latest {
        return invalid("date hors limites : de 1970 à 9999");
    }
    if from >= to {
        return invalid("la fin de la période doit être postérieure à son début");
    }
    if to - from > TimeDelta::days(MAX_SPAN_DAYS) {
        return invalid(format!(
            "période trop longue : {MAX_SPAN_DAYS} jours au plus"
        ));
    }
    Ok(())
}

/// Human service label: `SMB/445`, `HTTPS/443`, `DNS/53`, `TCP/8443`, or the
/// protocol name for port-less flows (`ICMP`).
pub fn service_label(proto: &str, port: Option<u16>, app_proto: Option<&str>) -> String {
    let Some(port) = port else {
        return proto.to_owned();
    };
    let udp = proto.eq_ignore_ascii_case("udp");
    let app = app_proto
        .map(str::trim)
        .filter(|a| !a.is_empty() && !a.eq_ignore_ascii_case("failed"))
        .map(|a| app_name(&a.to_ascii_lowercase(), port));
    let name = app.or_else(|| port_name(port, udp).map(str::to_owned));
    match name {
        Some(n) => format!("{n}/{port}"),
        None => format!("{}/{port}", proto.to_ascii_uppercase()),
    }
}

/// Whether the rollups keep a flow's source port: well-known (≤ 1023) or
/// named in [`service_label`]'s table (mDNS 5353, RDP 3389, …). Other source
/// ports are stored as NULL, the "éphémère" row, so the dimension stays
/// bounded (at most 1 024 + a few dozen values).
pub fn kept_src_port(port: u16) -> bool {
    port <= 1023 || port_name(port, false).is_some() || port_name(port, true).is_some()
}

fn app_name(app: &str, port: u16) -> String {
    match app {
        "tls" if port == 443 => "HTTPS".into(),
        "http2" => "HTTP2".into(),
        "krb5" => "Kerberos".into(),
        "dcerpc" => "DCE/RPC".into(),
        "pgsql" => "PostgreSQL".into(),
        "mysql" => "MySQL".into(),
        other => other.to_ascii_uppercase(),
    }
}

fn port_name(port: u16, udp: bool) -> Option<&'static str> {
    Some(match port {
        20 | 21 => "FTP",
        22 => "SSH",
        23 => "Telnet",
        25 | 587 => "SMTP",
        53 => "DNS",
        67 | 68 => "DHCP",
        69 => "TFTP",
        80 => "HTTP",
        88 => "Kerberos",
        110 => "POP3",
        123 => "NTP",
        135 => "MSRPC",
        137..=139 => "NetBIOS",
        143 => "IMAP",
        161 | 162 => "SNMP",
        389 => "LDAP",
        443 if udp => "QUIC",
        443 => "HTTPS",
        445 => "SMB",
        465 => "SMTPS",
        514 => "Syslog",
        636 => "LDAPS",
        993 => "IMAPS",
        995 => "POP3S",
        1433 => "MSSQL",
        1883 => "MQTT",
        3306 => "MySQL",
        3389 => "RDP",
        5060 => "SIP",
        5353 => "mDNS",
        5432 => "PostgreSQL",
        5900 => "VNC",
        6379 => "Redis",
        _ => return None,
    })
}

/// Best label of a host: its most-counted name (see [`best_names`]), else
/// its IP text.
pub fn label_for(ip: u128, names: &HashMap<u128, String>) -> String {
    names.get(&ip).cloned().unwrap_or_else(|| ip_text(ip))
}

// ---------------------------------------------------------------------------
// Internals shared by the query modules.

/// SQL text and its parameters, built together so placeholders and values
/// can never get out of order.
#[derive(Debug, Default, Clone)]
pub(crate) struct Sql {
    pub text: String,
    pub params: Vec<Value>,
}

impl Sql {
    pub fn new(text: &str) -> Sql {
        Sql {
            text: text.to_owned(),
            params: Vec::new(),
        }
    }

    /// Appends literal SQL (never user input).
    pub fn push(&mut self, text: &str) -> &mut Sql {
        self.text.push_str(text);
        self
    }

    /// Appends a `?` bound to `v`.
    pub fn bind(&mut self, v: Value) -> &mut Sql {
        self.text.push('?');
        self.params.push(v);
        self
    }

    pub fn append(&mut self, other: &Sql) -> &mut Sql {
        self.text.push_str(&other.text);
        self.params.extend(other.params.iter().cloned());
        self
    }

    pub fn rows<T>(
        &self,
        c: &Connection,
        f: impl FnMut(&Row<'_>) -> duckdb::Result<T>,
    ) -> QResult<Vec<T>> {
        let mut st = c.prepare(&self.text)?;
        let rows = st
            .query_map(params_from_iter(self.params.iter()), f)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

pub(crate) fn ts(t: DateTime<Utc>) -> Value {
    Value::Timestamp(TimeUnit::Microsecond, t.timestamp_micros())
}

pub(crate) fn ip_val(v: u128) -> Value {
    Value::UHugeInt(v)
}

pub(crate) fn from_micros(us: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(us).unwrap_or_default()
}

/// `(col BETWEEN ? AND ? OR …)`, or `false` for no range.
pub(crate) fn ranges_pred(col: &str, ranges: &[(u128, u128)]) -> Sql {
    if ranges.is_empty() {
        return Sql::new("false");
    }
    let mut s = Sql::new("(");
    for (i, (lo, hi)) in ranges.iter().enumerate() {
        if i > 0 {
            s.push(" OR ");
        }
        s.push(col).push(" BETWEEN ").bind(ip_val(*lo));
        s.push(" AND ").bind(ip_val(*hi));
    }
    s.push(")");
    s
}

/// Whether `col` is internal (same ranges as [`Networks::is_internal`]).
pub(crate) fn internal_pred(col: &str, nets: &Networks) -> Sql {
    ranges_pred(col, &nets.internal_ranges())
}

/// Checks the params against the store: range, `proto`, dataset. Run it
/// inside the query's transaction.
pub(crate) fn check_params(c: &Connection, p: &Params) -> QResult<()> {
    check_range(p.from, p.to)?;
    if let Some(proto) = &p.proto {
        check_proto(proto)?;
    }
    if p.dataset == "live" {
        return Ok(());
    }
    let known = p.dataset.len() <= 255
        && c.query_row("SELECT 1 FROM datasets WHERE id = ?", [&p.dataset], |_| {
            Ok(())
        })
        .optional()?
        .is_some();
    if !known {
        return Err(QueryError::UnknownDataset(truncate(&p.dataset)));
    }
    Ok(())
}

/// At most 64 characters of user text, for error messages.
fn truncate(s: &str) -> String {
    s.chars().take(64).collect()
}

/// Rollup family read by [`rollup_rows`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Family {
    /// `conv_1m` / `conv_1h`: `src_ip, dst_ip, proto, src_port, dst_port,
    /// app_proto, bytes_ts, bytes_tc, flows, bucket`, with the proto / port
    /// filters applied.
    Conv,
    /// `host_1m` / `host_1h`: `ip, bytes_out, bytes_in, flows_out, flows_in,
    /// bucket` (no filter can apply).
    Host,
}

/// The rollup rows of the params' dataset and range ([`Params::reads`]:
/// hour rollups for whole hours, minute rollups for the edges), as a
/// `SELECT` usable as a CTE. `extra` is an optional predicate on the rows.
/// Calls [`scan_sql`] once per grain: run it inside the query's transaction.
pub(crate) fn rollup_rows(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    family: Family,
    extra: Option<&Sql>,
) -> QResult<Sql> {
    rollup_rows_in(c, data_dir, p, family, p.reads(), extra)
}

/// [`rollup_rows`] over explicit `reads` (grain, disjoint bucket ranges)
/// instead of [`Params::reads`].
pub(crate) fn rollup_rows_in(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    family: Family,
    reads: Vec<(Grain, Vec<Span>)>,
    extra: Option<&Sql>,
) -> QResult<Sql> {
    let (prefix, cols) = match family {
        Family::Conv => (
            "conv",
            "src_ip, dst_ip, proto, src_port, dst_port, app_proto, bytes_ts, bytes_tc, flows, \
             bucket",
        ),
        Family::Host => (
            "host",
            "ip, bytes_out, bytes_in, flows_out, flows_in, bucket",
        ),
    };
    let mut out = Sql::default();
    for (i, (grain, ranges)) in reads.into_iter().enumerate() {
        let table = match grain {
            Grain::Minute => format!("{prefix}_1m"),
            Grain::Hour => format!("{prefix}_1h"),
        };
        let day_from = ranges[0].0.date_naive();
        let last_end = ranges[ranges.len() - 1].1;
        let day_to = (last_end - TimeDelta::microseconds(1)).date_naive();
        let (scan, params) = scan_sql(c, data_dir, &table, &p.dataset, day_from, day_to)?;
        if i > 0 {
            out.push(" UNION ALL ");
        }
        out.append(&Sql {
            text: format!("SELECT {cols} FROM ({scan}) AS sc WHERE ("),
            params,
        });
        for (j, (a, b)) in ranges.iter().enumerate() {
            if j > 0 {
                out.push(" OR ");
            }
            out.push("(bucket >= ").bind(ts(*a));
            out.push(" AND bucket < ").bind(ts(*b)).push(")");
        }
        out.push(")");
        if family == Family::Conv {
            if let Some(proto) = &p.proto {
                out.push(" AND ").append(&proto_pred(proto));
            }
            if let Some(port) = p.port {
                out.push(" AND (dst_port = ").bind(Value::USmallInt(port));
                out.push(" OR src_port = ").bind(Value::USmallInt(port));
                out.push(")");
            }
        }
        if let Some(extra) = extra {
            out.push(" AND ").append(extra);
        }
    }
    Ok(out)
}

/// `upper(proto) = ?`, case-insensitive; `ICMP` also matches IPv6-ICMP.
pub(crate) fn proto_pred(proto: &str) -> Sql {
    let proto = proto.to_ascii_uppercase();
    if proto == "ICMP" {
        Sql::new("upper(proto) IN ('ICMP', 'IPV6-ICMP')")
    } else {
        let mut s = Sql::new("upper(proto) = ");
        s.bind(Value::Text(proto));
        s
    }
}

/// Checks a protocol filter: 1 to 16 ASCII letters, digits or `-`.
pub(crate) fn check_proto(proto: &str) -> QResult<()> {
    let ok = (1..=16).contains(&proto.len())
        && proto
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-');
    if !ok {
        return invalid(format!("protocole invalide : « {} »", truncate(proto)));
    }
    Ok(())
}

/// [`rollup_rows`] of the conversation rollups.
pub(crate) fn conv_rows(c: &Connection, data_dir: &Path, p: &Params) -> QResult<Sql> {
    rollup_rows(c, data_dir, p, Family::Conv, None)
}

/// Raw `alerts` rows (`src_ip, dst_ip`) of the params' dataset and range.
pub(crate) fn alert_rows(c: &Connection, data_dir: &Path, p: &Params) -> QResult<Sql> {
    let (scan, params) = scan_sql(
        c,
        data_dir,
        "alerts",
        &p.dataset,
        p.from.date_naive(),
        p.to.date_naive(),
    )?;
    let mut s = Sql {
        text: format!("SELECT src_ip, dst_ip FROM ({scan}) AS al WHERE ts >= "),
        params,
    };
    s.bind(ts(p.from)).push(" AND ts < ").bind(ts(p.to));
    Ok(s)
}

/// `?, ?, …` bound to `ips`.
pub(crate) fn ip_list(ips: &[u128]) -> Sql {
    let mut s = Sql::default();
    for (i, ip) in ips.iter().enumerate() {
        if i > 0 {
            s.push(", ");
        }
        s.bind(ip_val(*ip));
    }
    s
}

/// Most-counted name of each of `ips` in `host_names` (small table, not
/// archived), for [`label_for`].
pub(crate) fn best_names(
    c: &Connection,
    dataset: &str,
    ips: &[u128],
) -> QResult<HashMap<u128, String>> {
    let mut out = HashMap::new();
    for chunk in ips.chunks(1000) {
        let mut s = Sql::new("SELECT ip, name FROM host_names WHERE dataset = ");
        s.bind(Value::Text(dataset.to_owned()));
        s.push(" AND ip IN (").append(&ip_list(chunk));
        s.push(
            ") QUALIFY row_number() OVER (PARTITION BY ip \
             ORDER BY count DESC, last_seen DESC, name) = 1",
        );
        for (ip, name) in s.rows(c, |r| Ok((r.get::<_, u128>(0)?, r.get::<_, String>(1)?)))? {
            out.insert(ip, name);
        }
    }
    Ok(out)
}

/// Hosts of `ips` with an alert (as source or destination) in the range.
pub(crate) fn alerted(
    c: &Connection,
    data_dir: &Path,
    p: &Params,
    ips: &[u128],
) -> QResult<std::collections::HashSet<u128>> {
    if ips.is_empty() {
        return Ok(Default::default());
    }
    let mut s = Sql::new("WITH a AS (");
    s.append(&alert_rows(c, data_dir, p)?);
    s.push(
        ") SELECT DISTINCT ip FROM (SELECT src_ip AS ip FROM a UNION ALL \
         SELECT dst_ip FROM a) WHERE ip IN (",
    );
    s.append(&ip_list(ips)).push(")");
    Ok(s.rows(c, |r| r.get::<_, u128>(0))?.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().into()
    }

    fn p(from: &str, to: &str) -> Params {
        Params {
            now: t("2026-12-09T12:00:00Z"),
            ..Params::new("live", t(from), t(to))
        }
    }

    #[test]
    fn reads_split_whole_hours_and_minute_edges() {
        assert_eq!(
            p("2026-12-09T08:17:30Z", "2026-12-09T11:42:10Z").reads(),
            vec![
                (
                    Grain::Hour,
                    vec![(t("2026-12-09T09:00:00Z"), t("2026-12-09T11:00:00Z"))]
                ),
                (
                    Grain::Minute,
                    vec![
                        (t("2026-12-09T08:17:00Z"), t("2026-12-09T09:00:00Z")),
                        (t("2026-12-09T11:00:00Z"), t("2026-12-09T11:42:10Z")),
                    ]
                ),
            ]
        );
        assert_eq!(
            p("2026-12-08T12:00:00Z", "2026-12-09T12:00:00Z").reads(),
            vec![(
                Grain::Hour,
                vec![(t("2026-12-08T12:00:00Z"), t("2026-12-09T12:00:00Z"))]
            )]
        );
        assert_eq!(
            p("2026-12-09T09:05:00Z", "2026-12-09T09:40:00Z").reads(),
            vec![(
                Grain::Minute,
                vec![(t("2026-12-09T09:05:00Z"), t("2026-12-09T09:40:00Z"))]
            )]
        );
        // Hour grain: `from` truncated to the hour.
        assert_eq!(
            p("2026-12-06T08:30:00Z", "2026-12-09T12:00:00Z").reads(),
            vec![(
                Grain::Hour,
                vec![(t("2026-12-06T08:00:00Z"), t("2026-12-09T12:00:00Z"))]
            )]
        );
    }
}
