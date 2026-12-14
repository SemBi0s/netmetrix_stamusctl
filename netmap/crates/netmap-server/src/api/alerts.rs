//! Baseline alert routes (spec §6.4, §8): list, summary, one alert, triage.
//!
//! - Reads run on the [`ReaderPool`](super::ReaderPool), never under the
//!   store lock.
//! - Triage (`PATCH`, `accept`, `bulk`) runs on the store's write connection
//!   ([`with_store`]), one transaction per request, so a status, the
//!   novelty key's origin and a volume profile change land together.
//! - Statuses: `nouvelle → vue → traitee`, and `acceptee` from any of them.
//!   `acceptee` is final (409 on a `PATCH`); a `traitee` alert never goes
//!   back to `vue` (409: it could become a second open alert of its key).
//! - Ruling R14: for the novelty kinds, `traitee` moves the key's
//!   `baseline_seen` origin to `learned` and `accept` to `accepted`, in the
//!   same transaction (for `new_dst_port`, every port its key lists);
//!   `port_scan` and the volume kinds change status only, except that
//!   accepting a volume alert first calls
//!   [`volume::accept_value`] (rulings R2, R19, R21). The API never inserts
//!   `baseline_seen` rows (the collector appends keys it believes absent):
//!   a key forgotten meanwhile is left absent.
//! - `baseline_alerts.evidence` is only read here (written by the fold, R7).

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use duckdb::types::Value as DbValue;
use duckdb::{Connection, OptionalExt, params, params_from_iter};
use netmap_types::{
    Alert, AlertKind, AlertPage, AlertStatus, AlertsSummary, BulkResult, LearningStatus,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tracing::warn;

use super::error::ApiError;
use super::extract::{JsonBody, JsonContentType, P, Q};
use super::{AppState, with_store};
use crate::baseline::rules::ObsKind;
use crate::baseline::store::{LEARNED_HOUR_PREFIX, PORT_LIST_SEP, kind_str};
use crate::baseline::{seed, volume};
use crate::net::{ip_text, parse_ip};
use crate::query::{from_micros, ip_val, parse_instant, ts};

/// Page size without `limit`.
pub const PAGE_DEFAULT: usize = 100;
/// Largest `limit`.
pub const PAGE_MAX: usize = 500;
/// Most ids in one `POST /alerts/bulk`.
pub const BULK_MAX: usize = 500;

/// 404 body of an unknown alert id.
pub const UNKNOWN_ALERT: &str = "Alerte introuvable";
/// 409 body of a `PATCH` on an accepted alert.
pub const ALREADY_ACCEPTED: &str = "Alerte déjà acceptée";
/// 409 body of `vue` asked for a handled alert.
pub const ALREADY_HANDLED: &str = "Alerte déjà traitée : elle ne peut pas redevenir « vue »";

type ApiResult = Result<Response, ApiError>;

const COLUMNS: &str = "id, host, kind, key, status, epoch_us(first_ts), epoch_us(last_ts), \
                       count, evidence, expected, epoch_us(updated_at)";

// ------------------------------------------------------------ parameters

/// `GET /alerts` parameters (unknown keys ignored).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AlertsQuery {
    /// Comma-separated statuses (ruling R3).
    pub status: Option<String>,
    /// Comma-separated kinds (ruling R3).
    pub kind: Option<String>,
    /// The host's IP, any written form.
    pub host: Option<String>,
    /// Bounds on `last_ts` (`from` inclusive, `to` exclusive), RFC 3339 or
    /// relative (`-7d`).
    pub from: Option<String>,
    pub to: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

/// A validated alert filter.
#[derive(Debug, Clone, Default)]
pub struct AlertFilter {
    pub statuses: Vec<AlertStatus>,
    pub kinds: Vec<AlertKind>,
    pub host: Option<u128>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    /// Keyset position: rows strictly after `(last_ts µs, id)` in the
    /// `last_ts DESC, id DESC` order.
    pub after: Option<(i64, i64)>,
    pub limit: usize,
}

/// The wire value of a serde enum (`nouvelle`, `new_service`, …).
fn wire<T: serde::Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(Value::String(s)) => s,
        _ => unreachable!("alert enums serialise to strings"),
    }
}

fn from_wire<T: DeserializeOwned>(s: &str) -> Option<T> {
    serde_json::from_value(Value::String(s.to_owned())).ok()
}

fn parse_list<T: DeserializeOwned + serde::Serialize + Ord>(
    name: &str,
    s: &str,
    all: &[T],
) -> Result<Vec<T>, ApiError> {
    let expected = all.iter().map(|v| wire(v)).collect::<Vec<_>>().join(", ");
    let mut out = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        let v = from_wire::<T>(part).ok_or_else(|| {
            ApiError::bad(format!(
                "paramètre « {name} » invalide : « {} » (attendu : {expected})",
                part.chars().take(32).collect::<String>()
            ))
        })?;
        out.push(v);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

const STATUSES: [AlertStatus; 4] = [
    AlertStatus::Nouvelle,
    AlertStatus::Vue,
    AlertStatus::Traitee,
    AlertStatus::Acceptee,
];

/// Latest accepted cursor time: 9999-12-31T23:59:59.999999Z.
const MAX_US: i64 = 253_402_300_799_999_999;

/// `<last_ts µs>_<id>`.
fn encode_cursor(last_us: i64, id: i64) -> String {
    format!("{last_us}_{id}")
}

fn decode_cursor(s: &str) -> Result<(i64, i64), ApiError> {
    let bad = || ApiError::bad("paramètre « cursor » invalide");
    let (us, id) = s.split_once('_').ok_or_else(bad)?;
    let us: i64 = us.parse().map_err(|_| bad())?;
    let id: i64 = id.parse().map_err(|_| bad())?;
    if !(0..=MAX_US).contains(&us) {
        return Err(bad());
    }
    Ok((us, id))
}

impl AlertsQuery {
    pub fn filter(&self, now: DateTime<Utc>) -> Result<AlertFilter, ApiError> {
        let statuses = match self.status.as_deref() {
            Some(s) => parse_list("status", s, &STATUSES)?,
            None => Vec::new(),
        };
        let kinds = match self.kind.as_deref() {
            Some(s) => parse_list("kind", s, &AlertKind::ALL)?,
            None => Vec::new(),
        };
        let host = self
            .host
            .as_deref()
            .map(|h| {
                parse_ip(h.trim()).ok_or_else(|| {
                    ApiError::bad("paramètre « host » invalide : adresse IP attendue")
                })
            })
            .transpose()?;
        let instant = |name: &str, s: &str| {
            parse_instant(s, now)
                .map_err(|e| ApiError::bad(format!("paramètre « {name} » invalide : {e}")))
        };
        let from = self
            .from
            .as_deref()
            .map(|s| instant("from", s))
            .transpose()?;
        let to = self.to.as_deref().map(|s| instant("to", s)).transpose()?;
        if let (Some(f), Some(t)) = (from, to)
            && f >= t
        {
            return Err(ApiError::bad(
                "la fin de la période doit être postérieure à son début",
            ));
        }
        let limit = self.limit.unwrap_or(PAGE_DEFAULT);
        if !(1..=PAGE_MAX).contains(&limit) {
            return Err(ApiError::bad(format!(
                "paramètre « limit » invalide : entre 1 et {PAGE_MAX}"
            )));
        }
        let after = self.cursor.as_deref().map(decode_cursor).transpose()?;
        Ok(AlertFilter {
            statuses,
            kinds,
            host,
            from,
            to,
            after,
            limit,
        })
    }
}

// ----------------------------------------------------------------- reads

struct Row {
    id: i64,
    host: u128,
    kind: String,
    key: Option<String>,
    status: String,
    first_us: i64,
    last_us: i64,
    count: u64,
    evidence: Option<String>,
    expected: Option<String>,
    updated_us: Option<i64>,
}

fn read_row(r: &duckdb::Row) -> duckdb::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        host: r.get(1)?,
        kind: r.get(2)?,
        key: r.get(3)?,
        status: r.get(4)?,
        first_us: r.get(5)?,
        last_us: r.get(6)?,
        count: r.get(7)?,
        evidence: r.get(8)?,
        expected: r.get(9)?,
        updated_us: r.get(10)?,
    })
}

impl Row {
    fn into_alert(self) -> Result<Alert> {
        let kind = from_wire::<AlertKind>(&self.kind)
            .with_context(|| format!("alert {}: unknown kind {:?}", self.id, self.kind))?;
        let status = from_wire::<AlertStatus>(&self.status)
            .with_context(|| format!("alert {}: unknown status {:?}", self.id, self.status))?;
        // `[first]` or `[first,\nlatest]` (the fold's format, R7). A row
        // that does not parse is shown without evidence rather than
        // failing the whole page.
        let evidence = match self.evidence.as_deref() {
            None => Vec::new(),
            Some(text) => serde_json::from_str::<Vec<Value>>(text).unwrap_or_else(|e| {
                warn!(id = self.id, error = %e, "alert evidence is not a JSON array");
                Vec::new()
            }),
        };
        Ok(Alert {
            id: self.id,
            host: ip_text(self.host),
            kind,
            key: self.key.unwrap_or_default(),
            status,
            first_ts: from_micros(self.first_us),
            last_ts: from_micros(self.last_us),
            count: self.count,
            evidence,
            expected: self.expected,
            updated_at: from_micros(self.updated_us.unwrap_or(self.last_us)),
        })
    }
}

/// One page, newest `last_ts` first (ties: highest id first).
pub fn list_alerts(c: &Connection, f: &AlertFilter) -> Result<AlertPage> {
    let mut sql = format!("SELECT {COLUMNS} FROM baseline_alerts WHERE true");
    let mut args: Vec<DbValue> = Vec::new();
    let placeholders = |n: usize| vec!["?"; n].join(", ");
    if !f.statuses.is_empty() {
        sql.push_str(&format!(
            " AND status IN ({})",
            placeholders(f.statuses.len())
        ));
        args.extend(f.statuses.iter().map(|s| DbValue::Text(wire(s))));
    }
    if !f.kinds.is_empty() {
        sql.push_str(&format!(" AND kind IN ({})", placeholders(f.kinds.len())));
        args.extend(f.kinds.iter().map(|k| DbValue::Text(wire(k))));
    }
    if let Some(h) = f.host {
        sql.push_str(" AND host = ?");
        args.push(ip_val(h));
    }
    if let Some(t) = f.from {
        sql.push_str(" AND last_ts >= ?");
        args.push(ts(t));
    }
    if let Some(t) = f.to {
        sql.push_str(" AND last_ts < ?");
        args.push(ts(t));
    }
    if let Some((us, id)) = f.after {
        let at = ts(from_micros(us));
        sql.push_str(" AND (last_ts < ? OR (last_ts = ? AND id < ?))");
        args.extend([at.clone(), at, DbValue::BigInt(id)]);
    }
    sql.push_str(" ORDER BY last_ts DESC, id DESC LIMIT ?");
    args.push(DbValue::UBigInt(f.limit as u64 + 1));
    let mut stmt = c.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(args), read_row)?
        .collect::<duckdb::Result<Vec<Row>>>()?;
    let more = rows.len() > f.limit;
    let mut items = Vec::with_capacity(rows.len().min(f.limit));
    for r in rows.into_iter().take(f.limit) {
        items.push(r.into_alert()?);
    }
    let next_cursor = if more {
        items
            .last()
            .map(|a| encode_cursor(a.last_ts.timestamp_micros(), a.id))
    } else {
        None
    };
    Ok(AlertPage { items, next_cursor })
}

/// One alert, evidence included.
pub fn get_alert(c: &Connection, id: i64) -> Result<Option<Alert>> {
    let row = c
        .query_row(
            &format!("SELECT {COLUMNS} FROM baseline_alerts WHERE id = ?"),
            [id],
            read_row,
        )
        .optional()?;
    row.map(Row::into_alert).transpose()
}

/// Counts per value of a narrow text column (`status` or `kind`): every
/// known value is present, zero included; unknown values are left out.
/// `since`: only rows whose `updated_at` is at or after it (ruling R31;
/// `updated_at` has no index, DuckDB scans the column).
fn counts<T: DeserializeOwned + Ord + Copy>(
    c: &Connection,
    col: &str,
    all: &[T],
    since: Option<DateTime<Utc>>,
) -> Result<BTreeMap<T, u64>> {
    let mut out: BTreeMap<T, u64> = all.iter().map(|v| (*v, 0)).collect();
    let (filter, params): (&str, Vec<DbValue>) = match since {
        Some(t) => (" WHERE updated_at >= ?", vec![ts(t)]),
        None => ("", Vec::new()),
    };
    let mut stmt = c.prepare(&format!(
        "SELECT {col}, count(*) FROM baseline_alerts{filter} GROUP BY {col}"
    ))?;
    let rows = stmt.query_map(params_from_iter(params), |r| {
        Ok((r.get::<_, Option<String>>(0)?, r.get::<_, u64>(1)?))
    })?;
    for r in rows {
        let (v, n) = r?;
        if let Some(v) = v.as_deref().and_then(from_wire::<T>) {
            out.insert(v, n);
        }
    }
    Ok(out)
}

/// Learning progress (spec §6.1, §6.5): learned hours, the minimum in
/// effect, seeding progress (Task 5's [`seed::progress`]) and the size of
/// the baseline.
pub fn learning_status(c: &Connection, min_hours: u32) -> Result<LearningStatus> {
    let learned: u64 = c.query_row(
        "SELECT count(*) FROM baseline_meta WHERE starts_with(key, ?)",
        [LEARNED_HOUR_PREFIX],
        |r| r.get(0),
    )?;
    let (hosts, keys): (u64, u64) = c.query_row(
        "SELECT count(*) FILTER (WHERE kind = 'host'), count(*) FROM baseline_seen",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(LearningStatus {
        learned_hours: u32::try_from(learned).unwrap_or(u32::MAX),
        min_hours,
        seeding: seed::progress(c)?,
        hosts,
        keys,
    })
}

/// The summary: counts by status and by kind over every stored alert
/// (only the narrow `status`, `kind` and `updated_at` columns are read,
/// never the evidence), and the learning progress.
pub fn summary(c: &Connection, min_hours: u32, now: DateTime<Utc>) -> Result<AlertsSummary> {
    Ok(AlertsSummary {
        by_status: counts(c, "status", &STATUSES, None)?,
        by_kind: counts(c, "kind", &AlertKind::ALL, None)?,
        // Ruling R31: status and updated_at only (narrow columns, no
        // index on updated_at), never evidence.
        changed_7d: counts(
            c,
            "status",
            &STATUSES,
            Some(now - chrono::TimeDelta::days(7)),
        )?,
        learning: learning_status(c, min_hours)?,
    })
}

// ---------------------------------------------------------------- triage

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Vue,
    Traitee,
    Accept,
}

impl Action {
    fn status(self) -> &'static str {
        match self {
            Action::Vue => "vue",
            Action::Traitee => "traitee",
            Action::Accept => "acceptee",
        }
    }
}

/// What a triage did to one id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The status changed.
    Updated,
    /// Already in the asked status.
    Unchanged,
    Unknown,
    /// `acceptee` is final.
    Accepted,
    /// `traitee` cannot go back to `vue`.
    Handled,
}

/// `CASE kind WHEN 'new_service' THEN 'service' … END`: the
/// `baseline_seen.kind` of a novelty alert kind, NULL for the others (the
/// same mapping the collector logs as `seen_kind`).
fn seen_kind_sql(col: &str) -> String {
    let mut s = format!("CASE {col}");
    for k in ObsKind::ALL {
        s.push_str(&format!(
            " WHEN '{}' THEN '{}'",
            kind_str(k.alert_kind()),
            k.as_str()
        ));
    }
    s.push_str(" END");
    s
}

fn id_list(ids: impl IntoIterator<Item = i64>) -> String {
    ids.into_iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Applies `action` to `ids` in one transaction on the write connection.
pub fn triage(
    conn: &mut Connection,
    ids: &[i64],
    action: Action,
    now: DateTime<Utc>,
) -> Result<BTreeMap<i64, Outcome>> {
    let mut out: BTreeMap<i64, Outcome> = ids.iter().map(|i| (*i, Outcome::Unknown)).collect();
    if out.is_empty() {
        return Ok(out);
    }
    let tx = conn.transaction()?;
    let rows: Vec<(i64, String, String)> = {
        // Ids are integers: inlined, as the list is up to 500 long.
        let mut stmt = tx.prepare(&format!(
            "SELECT id, status, kind FROM baseline_alerts WHERE id IN ({})",
            id_list(out.keys().copied())
        ))?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<duckdb::Result<_>>()?
    };
    let mut targets = Vec::new();
    for (id, status, kind) in rows {
        let o = match (action, status.as_str()) {
            (Action::Accept, "acceptee") => Outcome::Unchanged,
            (_, "acceptee") => Outcome::Accepted,
            (Action::Vue, "vue") | (Action::Traitee, "traitee") => Outcome::Unchanged,
            (Action::Vue, "traitee") => Outcome::Handled,
            _ => Outcome::Updated,
        };
        if o == Outcome::Updated {
            targets.push((id, kind));
        }
        out.insert(id, o);
    }
    if targets.is_empty() {
        return Ok(out);
    }
    if action == Action::Accept {
        let volume_kinds = [
            kind_str(AlertKind::VolumeSpike),
            kind_str(AlertKind::VolumeSilence),
        ];
        for (id, kind) in &targets {
            if volume_kinds.contains(kind) {
                // R19: before the status changes (a no-op once acceptee).
                volume::accept_value(&tx, *id)
                    .with_context(|| format!("accepting the volume of alert {id}"))?;
            }
        }
    }
    let list = id_list(targets.iter().map(|(id, _)| *id));
    let origin = match action {
        Action::Vue => None,
        // R14: never downgrade a key accepted meanwhile.
        Action::Traitee => Some(("learned", "AND b.origin <> 'accepted'")),
        Action::Accept => Some(("accepted", "")),
    };
    if let Some((origin, guard)) = origin {
        // A new_dst_port alert lists its ports: each one moves.
        tx.execute(
            &format!(
                "UPDATE baseline_seen AS b SET origin = ?
                 FROM (SELECT host,
                              unnest(CASE WHEN kind = '{dst}' THEN string_split(key, '{sep}')
                                          ELSE [key] END) AS key,
                              {} AS seen_kind
                       FROM baseline_alerts WHERE id IN ({list})) AS a
                 WHERE b.host = a.host AND b.kind = a.seen_kind AND b.key = a.key {guard}",
                seen_kind_sql("kind"),
                dst = kind_str(AlertKind::NewDstPort),
                sep = PORT_LIST_SEP,
            ),
            [origin],
        )
        .context("updating baseline_seen origins")?;
    }
    tx.execute(
        &format!("UPDATE baseline_alerts SET status = ?, updated_at = ? WHERE id IN ({list})"),
        params![action.status(), ts(now)],
    )
    .context("updating alert statuses")?;
    tx.commit().context("committing the triage")?;
    Ok(out)
}

// -------------------------------------------------------------- handlers

fn json<T: serde::Serialize>(v: T) -> ApiResult {
    Ok(Json(v).into_response())
}

/// The current `min_learning_hours`.
pub fn min_hours(st: &AppState) -> u32 {
    st.baseline_settings
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .min_learning_hours
}

pub async fn list(State(st): State<AppState>, Q(q): Q<AlertsQuery>) -> ApiResult {
    let f = q.filter((st.clock)())?;
    json(
        st.reader_pool
            .run(move |c, _| Ok(list_alerts(c, &f)?))
            .await?,
    )
}

pub async fn summary_route(State(st): State<AppState>) -> ApiResult {
    let (min, now) = (min_hours(&st), (st.clock)());
    json(
        st.reader_pool
            .run(move |c, _| Ok(summary(c, min, now)?))
            .await?,
    )
}

pub async fn one(State(st): State<AppState>, P(id): P<i64>) -> ApiResult {
    match st
        .reader_pool
        .run(move |c, _| Ok(get_alert(c, id)?))
        .await?
    {
        Some(a) => json(a),
        None => Err(ApiError::not_found(UNKNOWN_ALERT)),
    }
}

/// Runs a one-id triage and answers with the alert as it now is.
async fn triage_one(st: &AppState, id: i64, action: Action) -> ApiResult {
    let (outcome, alert) = with_store(st.store.clone(), move |s| {
        let o = triage(s.writer_mut(), &[id], action, Utc::now())?;
        let a = get_alert(s.writer(), id)?;
        Ok((o.get(&id).copied().unwrap_or(Outcome::Unknown), a))
    })
    .await?;
    match (outcome, alert) {
        (Outcome::Unknown, _) | (_, None) => Err(ApiError::not_found(UNKNOWN_ALERT)),
        (Outcome::Accepted, _) => Err(ApiError::Conflict(ALREADY_ACCEPTED.into())),
        (Outcome::Handled, _) => Err(ApiError::Conflict(ALREADY_HANDLED.into())),
        (_, Some(a)) => json(a),
    }
}

/// `PATCH /alerts/{id}` `{"status":"vue"|"traitee"}`.
pub async fn patch(
    State(st): State<AppState>,
    P(id): P<i64>,
    JsonBody(body): JsonBody,
) -> ApiResult {
    let action = match body.get("status").and_then(Value::as_str) {
        Some("vue") => Action::Vue,
        Some("traitee") => Action::Traitee,
        _ => {
            return Err(ApiError::bad(
                "corps invalide : {\"status\": \"vue\"} ou {\"status\": \"traitee\"} attendu",
            ));
        }
    };
    triage_one(&st, id, action).await
}

/// `POST /alerts/{id}/accept` (any JSON body, ignored).
pub async fn accept(
    State(st): State<AppState>,
    P(id): P<i64>,
    _json: JsonContentType,
) -> ApiResult {
    triage_one(&st, id, Action::Accept).await
}

/// `POST /alerts/bulk` `{"ids":[…≤500],"action":"vue"|"traitee"|"accept"}`:
/// one transaction; `updated` counts the ids whose status changed,
/// `skipped` the others (unknown, already in that status, accepted, or
/// handled when `vue` is asked).
pub async fn bulk(State(st): State<AppState>, JsonBody(body): JsonBody) -> ApiResult {
    let ids = body
        .get("ids")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().map(Value::as_i64).collect::<Option<Vec<i64>>>())
        .ok_or_else(|| ApiError::bad("« ids » invalide : liste d'identifiants entiers attendue"))?;
    if ids.len() > BULK_MAX {
        return Err(ApiError::bad(format!(
            "trop d'alertes : {BULK_MAX} au plus par requête"
        )));
    }
    let action = match body.get("action").and_then(Value::as_str) {
        Some("vue") => Action::Vue,
        Some("traitee") => Action::Traitee,
        Some("accept") => Action::Accept,
        _ => {
            return Err(ApiError::bad(
                "« action » invalide : vue, traitee ou accept attendu",
            ));
        }
    };
    let sent = ids.len() as u64;
    let outcomes = with_store(st.store.clone(), move |s| {
        triage(s.writer_mut(), &ids, action, Utc::now())
    })
    .await?;
    let updated = outcomes
        .values()
        .filter(|o| **o == Outcome::Updated)
        .count() as u64;
    json(BulkResult {
        updated,
        skipped: sent - updated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_roundtrip_and_rejects() {
        assert_eq!(decode_cursor(&encode_cursor(123, 45)).unwrap(), (123, 45));
        for bad in [
            "",
            "x",
            "1_",
            "_1",
            "-1_2",
            "1_2_3",
            "99999999999999999999_1",
        ] {
            assert!(decode_cursor(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn seen_kind_mapping_matches_the_collector() {
        let sql = seen_kind_sql("kind");
        assert!(sql.contains("WHEN 'new_service' THEN 'service'"));
        assert!(sql.contains("WHEN 'new_host' THEN 'host'"));
        assert!(sql.contains("WHEN 'first_internet_in' THEN 'internet_in'"));
        assert!(!sql.contains("port_scan"));
    }
}
