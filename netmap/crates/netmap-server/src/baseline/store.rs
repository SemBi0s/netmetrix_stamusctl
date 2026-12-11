//! Persistence helpers for the baseline tables (schema in `store/schema.sql`).
//! Detection tasks add their queries here.

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use duckdb::types::Value as DbValue;
use duckdb::{Connection, OptionalExt, Transaction, appender_params_from_iter, params};
use netmap_types::AlertKind;
use serde_json::Value;

use super::rules::ObsKind;
use super::state::{AlertUpsert, BaselineDelta, Origin, SeenRow};

/// Reads a `baseline_meta` value.
pub fn meta_get(conn: &Connection, key: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare("SELECT value FROM baseline_meta WHERE key = ?")?;
    let mut rows = stmt.query([key])?;
    Ok(match rows.next()? {
        Some(r) => r.get(0)?,
        None => None,
    })
}

/// Writes a `baseline_meta` value.
pub fn meta_set(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO baseline_meta (key, value) VALUES (?, ?) \
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        [key, value],
    )?;
    Ok(())
}

/// `baseline_meta` key prefix of a learned hour (one row per UTC hour that
/// holds at least one live flow, value `1`; at most
/// [`MAX_LEARNING_HOURS`](super::state::MAX_LEARNING_HOURS) rows).
pub const LEARNED_HOUR_PREFIX: &str = "learned_hour:";

/// The learned hours (start of each hour, UTC), oldest first.
pub fn learned_hours(conn: &Connection) -> Result<Vec<DateTime<Utc>>> {
    let mut stmt = conn.prepare(
        "SELECT substr(key, length(?) + 1) FROM baseline_meta WHERE starts_with(key, ?)",
    )?;
    let rows = stmt.query_map([LEARNED_HOUR_PREFIX, LEARNED_HOUR_PREFIX], |r| {
        r.get::<_, String>(0)
    })?;
    let mut out = Vec::new();
    for r in rows {
        let s = r?;
        let t = DateTime::parse_from_rfc3339(&s)
            .with_context(|| format!("learned hour {s:?}"))?
            .with_timezone(&Utc);
        out.push(t);
    }
    out.sort_unstable();
    Ok(out)
}

/// Every `baseline_seen` row (unknown kinds are skipped).
pub fn seen_rows(conn: &Connection) -> Result<Vec<SeenRow>> {
    let mut stmt = conn.prepare(
        "SELECT host, kind, key, epoch_us(first_seen), epoch_us(last_seen), origin FROM baseline_seen",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, u128>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, Option<String>>(5)?,
        ))
    })?;
    let mut out = Vec::new();
    for r in rows {
        let (host, kind, key, first_seen, last_seen, origin) = r?;
        let Some(kind) = ObsKind::parse(&kind) else {
            continue;
        };
        let us = |v: i64| DateTime::from_timestamp_micros(v).unwrap_or_default();
        out.push(SeenRow {
            host,
            kind,
            key: key.unwrap_or_default(),
            first_seen: us(first_seen),
            last_seen: us(last_seen),
            origin: Origin::parse(origin.as_deref().unwrap_or("learned")),
        });
    }
    Ok(out)
}

/// The wire value of an alert kind (`new_service`, …).
pub fn kind_str(k: AlertKind) -> String {
    match serde_json::to_value(k) {
        Ok(Value::String(s)) => s,
        _ => unreachable!("AlertKind serialises to a string"),
    }
}

/// Applies a batch's baseline changes; called by `Store::write_batch` inside
/// the batch transaction, before the checkpoint.
pub fn apply_delta(tx: &Transaction, d: &BaselineDelta) -> Result<()> {
    if d.is_empty() {
        return Ok(());
    }
    let now = Utc::now();
    if d.append {
        // Known absent (see `BaselineDelta::append`): no conflict possible.
        let mut app = tx.appender("baseline_seen")?;
        for r in &d.seen {
            app.append_row(appender_params_from_iter(seen_values(r)))?;
        }
        app.flush().context("appending baseline_seen")?;
    } else if !d.seen.is_empty() {
        crate::store::stage(tx, "stage_seen", d.seen.iter().map(seen_values))
            .context("staging baseline_seen")?;
        // An existing row keeps its origin (`accepted` is set by the user).
        tx.execute_batch(
            "INSERT INTO baseline_seen (host, kind, key, first_seen, last_seen, origin)
             SELECT host, kind, key, min(first_seen), max(last_seen), any_value(origin)
             FROM temp.stage_seen GROUP BY host, kind, key
             ON CONFLICT (host, kind, key) DO UPDATE SET
               first_seen = least(first_seen, EXCLUDED.first_seen),
               last_seen  = greatest(last_seen, EXCLUDED.last_seen)",
        )
        .context("upserting baseline_seen")?;
    }
    if !d.refreshed.is_empty() {
        crate::store::stage(tx, "stage_seen", d.refreshed.iter().map(seen_values))
            .context("staging baseline_seen refreshes")?;
        tx.execute_batch(
            "UPDATE baseline_seen AS b SET last_seen = greatest(b.last_seen, s.last_seen)
             FROM (SELECT host, kind, key, max(last_seen) AS last_seen
                   FROM temp.stage_seen GROUP BY host, kind, key) AS s
             WHERE b.host = s.host AND b.kind = s.kind AND b.key = s.key",
        )
        .context("refreshing baseline_seen")?;
    }
    if !d.learned_hours.is_empty() {
        let mut st = tx.prepare(
            "INSERT INTO baseline_meta (key, value) VALUES (?, '1') ON CONFLICT (key) DO NOTHING",
        )?;
        for h in &d.learned_hours {
            let key = format!(
                "{LEARNED_HOUR_PREFIX}{}",
                h.to_rfc3339_opts(SecondsFormat::Secs, true)
            );
            st.execute([key]).context("recording a learned hour")?;
        }
    }
    for a in &d.alerts {
        upsert_alert(tx, a, now)?;
    }
    Ok(())
}

fn seen_values(r: &SeenRow) -> [DbValue; 6] {
    [
        DbValue::UHugeInt(r.host),
        DbValue::Text(r.kind.as_str().to_owned()),
        DbValue::Text(r.key.clone()),
        crate::store::ts(r.first_seen),
        crate::store::ts(r.last_seen),
        DbValue::Text(r.origin.as_str().to_owned()),
    ]
}

fn upsert_alert(tx: &Transaction, a: &AlertUpsert, now: DateTime<Utc>) -> Result<()> {
    let kind = kind_str(a.kind);
    // A key the user accepted while this batch was built never alerts.
    if let Some(ok) = ObsKind::ALL.into_iter().find(|k| k.alert_kind() == a.kind) {
        let origin: Option<String> = tx
            .query_row(
                "SELECT origin FROM baseline_seen WHERE host = ? AND kind = ? AND key = ?",
                params![DbValue::UHugeInt(a.host), ok.as_str(), a.key],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        if origin.as_deref() == Some(Origin::Accepted.as_str()) {
            return Ok(());
        }
    }
    let open: Option<(i64, Option<String>)> = tx
        .query_row(
            "SELECT id, evidence FROM baseline_alerts
             WHERE host = ? AND kind = ? AND key = ? AND status IN ('nouvelle', 'vue')
             ORDER BY id DESC LIMIT 1",
            params![DbValue::UHugeInt(a.host), kind, a.key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match open {
        Some((id, evidence)) => {
            let first = evidence
                .and_then(|e| serde_json::from_str::<Value>(&e).ok())
                .and_then(|v| v.as_array().and_then(|a| a.first().cloned()))
                .unwrap_or_else(|| a.first_evidence.clone());
            let ev = Value::Array(vec![first, a.evidence.clone()]).to_string();
            tx.execute(
                "UPDATE baseline_alerts SET count = count + ?, last_ts = greatest(last_ts, ?),
                   evidence = ?, updated_at = ? WHERE id = ?",
                params![
                    a.count,
                    crate::store::ts(a.at),
                    ev,
                    crate::store::ts(now),
                    id
                ],
            )
            .context("updating a baseline alert")?;
        }
        None => {
            let ev = if a.count > 1 {
                vec![a.first_evidence.clone(), a.evidence.clone()]
            } else {
                vec![a.first_evidence.clone()]
            };
            tx.execute(
                "INSERT INTO baseline_alerts
                   (id, host, kind, key, status, first_ts, last_ts, count, evidence, expected, updated_at)
                 VALUES (nextval('baseline_alert_id'), ?, ?, ?, 'nouvelle', ?, ?, ?, ?, NULL, ?)",
                params![
                    DbValue::UHugeInt(a.host),
                    kind,
                    a.key,
                    crate::store::ts(a.first_at),
                    crate::store::ts(a.at),
                    a.count,
                    Value::Array(ev).to_string(),
                    crate::store::ts(now)
                ],
            )
            .context("inserting a baseline alert")?;
        }
    }
    Ok(())
}
