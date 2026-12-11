//! Baseline settings: env gives the defaults, a value saved from the UI wins
//! (spec §7). Values are stored as JSON text, one `settings` row per key.

use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use duckdb::Connection;
use netmap_types::{AlertKind, BaselineSettings, SettingsFacts, SettingsView, setting_label};
use serde_json::{Map, Value};

/// Keys accepted by [`save`], one per [`BaselineSettings`] field.
pub const KEYS: [&str; 10] = [
    "min_learning_hours",
    "spike_factor",
    "spike_floor_bytes",
    "spike_floor_flows",
    "silence_min_flows",
    "scan_min_ports",
    "alert_retention_days",
    "baseline_forget_days",
    "enabled",
    "new_host_ipv6",
];

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("Paramètre inconnu : {0}")]
    Unknown(String),
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Db(#[from] anyhow::Error),
}

/// The built-in defaults (all kinds enabled).
pub fn builtin() -> BaselineSettings {
    BaselineSettings {
        min_learning_hours: 72,
        spike_factor: 3.0,
        spike_floor_bytes: 50_000_000,
        spike_floor_flows: 500,
        silence_min_flows: 20,
        scan_min_ports: 25,
        alert_retention_days: 90,
        baseline_forget_days: 90,
        enabled: AlertKind::ALL.iter().map(|k| (*k, true)).collect(),
        new_host_ipv6: false,
    }
}

/// Defaults from the environment (`NETMAP_BASELINE_*`, one per field;
/// `NETMAP_BASELINE_ENABLED` is `kind=true|false,…`, kinds left out stay enabled).
pub fn env_defaults(env: &impl Fn(&str) -> Option<String>) -> Result<BaselineSettings> {
    let var = |k: &str| {
        env(k)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    fn num<T: std::str::FromStr>(name: &str, v: &str) -> Result<T> {
        v.parse::<T>()
            .map_err(|_| anyhow!("{name}={v:?} : nombre attendu"))
    }
    let mut s = builtin();
    if let Some(v) = var("NETMAP_BASELINE_MIN_LEARNING_HOURS") {
        s.min_learning_hours = num("NETMAP_BASELINE_MIN_LEARNING_HOURS", &v)?;
    }
    if let Some(v) = var("NETMAP_BASELINE_SPIKE_FACTOR") {
        s.spike_factor = num("NETMAP_BASELINE_SPIKE_FACTOR", &v)?;
    }
    if let Some(v) = var("NETMAP_BASELINE_SPIKE_FLOOR_BYTES") {
        s.spike_floor_bytes = num("NETMAP_BASELINE_SPIKE_FLOOR_BYTES", &v)?;
    }
    if let Some(v) = var("NETMAP_BASELINE_SPIKE_FLOOR_FLOWS") {
        s.spike_floor_flows = num("NETMAP_BASELINE_SPIKE_FLOOR_FLOWS", &v)?;
    }
    if let Some(v) = var("NETMAP_BASELINE_SILENCE_MIN_FLOWS") {
        s.silence_min_flows = num("NETMAP_BASELINE_SILENCE_MIN_FLOWS", &v)?;
    }
    if let Some(v) = var("NETMAP_BASELINE_SCAN_MIN_PORTS") {
        s.scan_min_ports = num("NETMAP_BASELINE_SCAN_MIN_PORTS", &v)?;
    }
    if let Some(v) = var("NETMAP_BASELINE_ALERT_RETENTION_DAYS") {
        s.alert_retention_days = num("NETMAP_BASELINE_ALERT_RETENTION_DAYS", &v)?;
    }
    if let Some(v) = var("NETMAP_BASELINE_FORGET_DAYS") {
        s.baseline_forget_days = num("NETMAP_BASELINE_FORGET_DAYS", &v)?;
    }
    if let Some(v) = var("NETMAP_BASELINE_NEW_HOST_IPV6") {
        s.new_host_ipv6 = parse_bool(&v).ok_or_else(|| {
            anyhow!("NETMAP_BASELINE_NEW_HOST_IPV6={v:?} : true ou false attendu")
        })?;
    }
    if let Some(v) = var("NETMAP_BASELINE_ENABLED") {
        for part in v.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (k, b) = part.split_once('=').ok_or_else(|| {
                anyhow!("NETMAP_BASELINE_ENABLED : « {part} » ne suit pas la forme type=true|false")
            })?;
            let kind: AlertKind = serde_json::from_value(Value::String(k.trim().to_owned()))
                .map_err(|_| anyhow!("NETMAP_BASELINE_ENABLED : type d'alerte inconnu « {k} »"))?;
            let b = parse_bool(b.trim()).ok_or_else(|| {
                anyhow!("NETMAP_BASELINE_ENABLED : « {part} » : true ou false attendu")
            })?;
            s.enabled.insert(kind, b);
        }
    }
    validate(&s)
        .map_err(|e| anyhow!(e))
        .context("NETMAP_BASELINE_*")?;
    Ok(s)
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Range checks; the message is French and names the setting by its
/// label in the web form (`netmap_types::BASELINE_RANGES`, ruling R32).
pub fn validate(s: &BaselineSettings) -> Result<(), String> {
    let range = |ok: bool, key: &str, lo: &str, hi: &str| -> Result<(), String> {
        if ok {
            Ok(())
        } else {
            Err(format!(
                "{} : valeur attendue entre {lo} et {hi}.",
                setting_label(key)
            ))
        }
    };
    range(
        (24..=720).contains(&s.min_learning_hours),
        "min_learning_hours",
        "24",
        "720",
    )?;
    range(
        s.spike_factor.is_finite() && (1.5..=20.0).contains(&s.spike_factor),
        "spike_factor",
        "1,5",
        "20",
    )?;
    if s.silence_min_flows < 1 {
        return Err(format!(
            "{} : valeur attendue d'au moins 1.",
            setting_label("silence_min_flows")
        ));
    }
    range(
        (5..=10_000).contains(&s.scan_min_ports),
        "scan_min_ports",
        "5",
        "10000",
    )?;
    range(
        (7..=3650).contains(&s.alert_retention_days),
        "alert_retention_days",
        "7",
        "3650",
    )?;
    range(
        (7..=3650).contains(&s.baseline_forget_days),
        "baseline_forget_days",
        "7",
        "3650",
    )?;
    Ok(())
}

fn to_object(s: &BaselineSettings) -> Result<Map<String, Value>> {
    match serde_json::to_value(s)? {
        Value::Object(m) => Ok(m),
        _ => bail!("settings is not an object"),
    }
}

fn saved_rows(conn: &Connection) -> Result<BTreeMap<String, Value>> {
    let mut stmt = conn.prepare("SELECT key, value FROM settings")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (k, v) = row?;
        if !KEYS.contains(&k.as_str()) {
            continue;
        }
        let v: Value =
            serde_json::from_str(&v).with_context(|| format!("setting {k}: invalid JSON"))?;
        out.insert(k, v);
    }
    Ok(out)
}

/// Overlays `patch` on `base`; `enabled` merges key by key.
fn overlay(base: &BaselineSettings, patch: &BTreeMap<String, Value>) -> Result<BaselineSettings> {
    let mut obj = to_object(base)?;
    for (k, v) in patch {
        if k == "enabled" {
            let (Some(Value::Object(cur)), Value::Object(new)) = (obj.get_mut(k), v) else {
                bail!("enabled : objet attendu");
            };
            for (kk, vv) in new {
                cur.insert(kk.clone(), vv.clone());
            }
        } else {
            obj.insert(k.clone(), v.clone());
        }
    }
    Ok(serde_json::from_value(Value::Object(obj))?)
}

/// Type checks of a patch, with French messages naming the setting.
fn check_types(patch: &BTreeMap<String, Value>) -> Result<(), SettingsError> {
    let bad = |k: &str, what: &str| {
        SettingsError::Invalid(format!("Valeur invalide pour {k} : {what} attendu."))
    };
    for (k, v) in patch {
        match k.as_str() {
            "enabled" => {
                let Value::Object(m) = v else {
                    return Err(bad(k, "objet"));
                };
                for (kind, b) in m {
                    if serde_json::from_value::<AlertKind>(Value::String(kind.clone())).is_err() {
                        return Err(SettingsError::Invalid(format!(
                            "Type d'alerte inconnu : {kind}"
                        )));
                    }
                    if !b.is_boolean() {
                        return Err(bad(&format!("enabled.{kind}"), "booléen"));
                    }
                }
            }
            "new_host_ipv6" if !v.is_boolean() => return Err(bad(k, "booléen")),
            "spike_factor" if !v.is_number() => return Err(bad(k, "nombre")),
            "spike_factor" | "new_host_ipv6" => {}
            "spike_floor_bytes" | "spike_floor_flows" | "silence_min_flows" => {
                if v.as_u64().is_none() {
                    return Err(bad(k, "nombre entier positif"));
                }
            }
            _ => {
                if v.as_u64().and_then(|n| u32::try_from(n).ok()).is_none() {
                    return Err(bad(k, "nombre entier positif"));
                }
            }
        }
    }
    Ok(())
}

/// Effective values: `defaults` overlaid with what the UI saved.
pub fn load(conn: &Connection, defaults: &BaselineSettings) -> Result<SettingsView> {
    let saved = saved_rows(conn)?;
    let values = overlay(defaults, &saved)?;
    Ok(SettingsView {
        values,
        defaults: defaults.clone(),
        saved: saved.keys().cloned().collect(),
        // Filled by the API (`GET /settings`).
        facts: SettingsFacts::default(),
    })
}

/// Saves the keys of `patch` (an object); the other values stay as they are.
/// Nothing is written when a key is unknown or the result is out of range.
pub fn save(
    conn: &Connection,
    patch: &Value,
    defaults: &BaselineSettings,
) -> Result<SettingsView, SettingsError> {
    let Value::Object(map) = patch else {
        return Err(SettingsError::Invalid(
            "Corps attendu : un objet JSON de paramètres.".into(),
        ));
    };
    if let Some(k) = map.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(SettingsError::Unknown(k.clone()));
    }
    let current = load(conn, defaults)?;
    let patch_map: BTreeMap<String, Value> =
        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    check_types(&patch_map)?;
    let candidate = overlay(&current.values, &patch_map)
        .map_err(|e| SettingsError::Invalid(format!("Valeur invalide : {e}")))?;
    validate(&candidate).map_err(SettingsError::Invalid)?;

    let now = duckdb::types::Value::Timestamp(
        duckdb::types::TimeUnit::Microsecond,
        Utc::now().timestamp_micros(),
    );
    let tx = conn.unchecked_transaction().map_err(anyhow::Error::from)?;
    let candidate_obj = to_object(&candidate)?;
    for k in map.keys() {
        // `enabled` is stored whole (merged), the others as given.
        let stored = candidate_obj
            .get(k)
            .map(Value::to_string)
            .unwrap_or_default();
        tx.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES (?, ?, ?) \
             ON CONFLICT (key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            duckdb::params![k, stored, now],
        )
        .map_err(anyhow::Error::from)?;
    }
    tx.commit().map_err(anyhow::Error::from)?;
    Ok(load(conn, defaults)?)
}

/// Forgets every saved value: the defaults apply again.
pub fn reset(conn: &Connection) -> Result<()> {
    conn.execute("DELETE FROM settings", [])?;
    Ok(())
}
