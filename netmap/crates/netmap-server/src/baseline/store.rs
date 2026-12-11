//! Persistence helpers for the baseline tables (schema in `store/schema.sql`).
//! Detection tasks add their queries here.

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use duckdb::types::Value as DbValue;
use duckdb::{Connection, Transaction, appender_params_from_iter, params};
use netmap_types::AlertKind;
use serde_json::Value;

use super::rules::ObsKind;
use super::state::{AlertUpsert, BACKFILL_PENDING, BaselineDelta, Origin, SeenRow};

/// Reads a `baseline_meta` value.
pub fn meta_get(conn: &Connection, key: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare("SELECT value FROM baseline_meta WHERE key = ?")?;
    let mut rows = stmt.query([key])?;
    Ok(match rows.next()? {
        Some(r) => r.get(0)?,
        None => None,
    })
}

/// Rows waiting in `baseline_alert_log`.
pub fn alert_log_rows(conn: &Connection) -> Result<u64> {
    Ok(conn.query_row("SELECT count(*) FROM baseline_alert_log", [], |r| r.get(0))?)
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

/// A missing `eve.json` shorter than this (a rotation's rename/create gap)
/// is not recorded.
pub const EVE_MISSING_MIN: chrono::Duration = chrono::Duration::seconds(30);

/// `eve.json` went missing at `at`: opens an interval unless one is open.
pub fn eve_missing_open(conn: &Connection, at: DateTime<Utc>) -> Result<()> {
    conn.execute(
        "INSERT INTO baseline_eve_missing (start_ts, end_ts) SELECT ?, NULL
         WHERE NOT EXISTS (SELECT 1 FROM baseline_eve_missing WHERE end_ts IS NULL)",
        [crate::store::ts(at)],
    )?;
    Ok(())
}

/// `eve.json` is present at `at`: closes the open interval, or forgets it
/// when it lasted less than [`EVE_MISSING_MIN`].
pub fn eve_missing_close(conn: &Connection, at: DateTime<Utc>) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM baseline_eve_missing WHERE end_ts IS NULL AND start_ts > ?",
        [crate::store::ts(at - EVE_MISSING_MIN)],
    )?;
    tx.execute(
        "UPDATE baseline_eve_missing SET end_ts = ? WHERE end_ts IS NULL",
        [crate::store::ts(at)],
    )?;
    tx.commit()?;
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
    match d.backfill_pending {
        Some(true) => {
            tx.execute(
                "INSERT INTO baseline_meta (key, value) VALUES (?, '1') ON CONFLICT (key) DO NOTHING",
                [BACKFILL_PENDING],
            )
            .context("recording the pending back-fill")?;
        }
        Some(false) => {
            tx.execute(
                "DELETE FROM baseline_meta WHERE key = ?",
                [BACKFILL_PENDING],
            )
            .context("clearing the pending back-fill")?;
        }
        None => {}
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
    log_alerts(tx, &d.alerts)?;
    if d.fold_alerts {
        fold_alerts(tx, now)?;
    }
    Ok(())
}

/// Appends alert occurrences to `baseline_alert_log`; [`fold_alerts`]
/// turns them into `baseline_alerts` rows. The one write path for every
/// alert kind (novelties, scans, volume).
pub fn log_alerts(tx: &Transaction, alerts: &[AlertUpsert]) -> Result<()> {
    if alerts.is_empty() {
        return Ok(());
    }
    let mut app = tx.appender("baseline_alert_log")?;
    for a in alerts {
        let seen_kind = ObsKind::ALL
            .into_iter()
            .find(|k| k.alert_kind() == a.kind)
            .map_or(DbValue::Null, |k| DbValue::Text(k.as_str().to_owned()));
        app.append_row(appender_params_from_iter([
            DbValue::UHugeInt(a.host),
            DbValue::Text(kind_str(a.kind)),
            DbValue::Text(a.key.clone()),
            seen_kind,
            crate::store::ts(a.first_at),
            crate::store::ts(a.at),
            DbValue::UBigInt(a.count),
            DbValue::Text(a.first_evidence.to_string()),
            DbValue::Text(a.evidence.to_string()),
            DbValue::Boolean(a.may_open),
            a.expected.clone().map_or(DbValue::Null, DbValue::Text),
        ]))?;
    }
    app.flush().context("logging baseline alerts")?;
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

/// Folds `baseline_alert_log` into `baseline_alerts`, set-based:
/// - the open alert (`nouvelle` or `vue`) of each (host, kind, key) gets
///   `count += n`, `last_ts`, and evidence `[its first, latest]`;
/// - without one, a new `nouvelle` alert is inserted only if some occurrence
///   may open one (a first sight, or a recurring kind; ruling R14) and the
///   key is not `accepted`.
///
/// Evidence is a JSON array of compact JSON objects separated by `,\n`:
/// compact JSON never holds a raw newline, so the first element is found
/// without a JSON parser (the json extension is not linked, R7).
pub fn fold_alerts(tx: &Transaction, now: DateTime<Utc>) -> Result<()> {
    tx.execute_batch(
        "CREATE OR REPLACE TEMP TABLE fold_alerts AS
         SELECT host, kind, key, any_value(seen_kind) AS seen_kind,
                min(first_at) AS first_at, max(last_at) AS last_at, sum(count)::UBIGINT AS cnt,
                arg_min(first_evidence, first_at) AS first_ev, arg_max(evidence, last_at) AS ev,
                bool_or(may_open) AS may_open,
                arg_max(expected, last_at) FILTER (WHERE expected IS NOT NULL) AS expected
         FROM baseline_alert_log GROUP BY host, kind, key",
    )
    .context("aggregating the alert log")?;
    tx.execute(
        "UPDATE baseline_alerts AS a SET
           count = a.count + f.cnt,
           last_ts = greatest(a.last_ts, f.last_at),
           evidence = '[' || CASE WHEN strpos(a.evidence, ',' || chr(10)) > 0
                                  THEN substr(a.evidence, 2, strpos(a.evidence, ',' || chr(10)) - 2)
                                  ELSE substr(a.evidence, 2, length(a.evidence) - 2) END
                      || ',' || chr(10) || f.ev || ']',
           expected = coalesce(f.expected, a.expected),
           updated_at = ?
         FROM temp.fold_alerts AS f
         WHERE a.host = f.host AND a.kind = f.kind AND a.key = f.key
           AND a.status IN ('nouvelle', 'vue')",
        params![crate::store::ts(now)],
    )
    .context("updating open baseline alerts")?;
    tx.execute(
        "INSERT INTO baseline_alerts
           (id, host, kind, key, status, first_ts, last_ts, count, evidence, expected, updated_at)
         SELECT nextval('baseline_alert_id'), f.host, f.kind, f.key, 'nouvelle', f.first_at, f.last_at,
                f.cnt,
                CASE WHEN f.cnt > 1 THEN '[' || f.first_ev || ',' || chr(10) || f.ev || ']'
                     ELSE '[' || f.first_ev || ']' END,
                f.expected, ?
         FROM temp.fold_alerts AS f
         WHERE f.may_open
           AND NOT EXISTS (SELECT 1 FROM baseline_alerts AS a
                           WHERE a.host = f.host AND a.kind = f.kind AND a.key = f.key
                             AND a.status IN ('nouvelle', 'vue'))
           AND NOT EXISTS (SELECT 1 FROM baseline_seen AS b
                           WHERE b.host = f.host AND b.kind = f.seen_kind AND b.key = f.key
                             AND b.origin = 'accepted')",
        params![crate::store::ts(now)],
    )
    .context("inserting baseline alerts")?;
    tx.execute_batch("DELETE FROM baseline_alert_log; DROP TABLE temp.fold_alerts;")
        .context("clearing the alert log")?;
    Ok(())
}
