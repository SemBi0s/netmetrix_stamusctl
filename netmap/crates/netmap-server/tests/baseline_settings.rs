use std::collections::HashMap;

use netmap_server::baseline::settings::{self, SettingsError};
use netmap_server::store::{Store, StoreConfig};
use netmap_types::{AlertKind, BaselineSettings};
use serde_json::json;
use tempfile::TempDir;

fn cfg(dir: &TempDir) -> StoreConfig {
    StoreConfig {
        data_dir: dir.path().to_path_buf(),
        memory_limit: "256MB".into(),
        threads: 1,
    }
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let m: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |k| m.get(k).cloned()
}

fn defaults() -> BaselineSettings {
    settings::env_defaults(&env_of(&[])).unwrap()
}

#[test]
fn defaults_match_spec() {
    let d = defaults();
    assert_eq!(d.min_learning_hours, 72);
    assert_eq!(d.spike_factor, 3.0);
    assert_eq!(d.spike_floor_bytes, 50_000_000);
    assert_eq!(d.spike_floor_flows, 500);
    assert_eq!(d.silence_min_flows, 20);
    assert_eq!(d.scan_min_ports, 25);
    assert_eq!(d.alert_retention_days, 90);
    assert_eq!(d.baseline_forget_days, 90);
    assert_eq!(d.enabled.len(), AlertKind::ALL.len());
    assert!(d.enabled.values().all(|b| *b));
    assert!(!d.new_host_ipv6);
}

#[test]
fn env_overrides_defaults() {
    let d = settings::env_defaults(&env_of(&[
        ("NETMAP_BASELINE_MIN_LEARNING_HOURS", "48"),
        ("NETMAP_BASELINE_ENABLED", "port_scan=false"),
    ]))
    .unwrap();
    assert_eq!(d.min_learning_hours, 48);
    assert!(!d.enabled[&AlertKind::PortScan]);
    assert!(d.enabled[&AlertKind::NewHost]);
    let e = settings::env_defaults(&env_of(&[("NETMAP_BASELINE_MIN_LEARNING_HOURS", "3")]))
        .unwrap_err();
    assert!(format!("{e:#}").contains("Durée minimale d'apprentissage"));
}

#[test]
fn save_wins_over_env_and_reset_restores() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&cfg(&dir)).unwrap();
    let conn = store.reader().unwrap();
    let d =
        settings::env_defaults(&env_of(&[("NETMAP_BASELINE_MIN_LEARNING_HOURS", "48")])).unwrap();
    assert!(settings::load(&conn, &d).unwrap().saved.is_empty());
    let v = settings::save(&conn, &json!({"min_learning_hours": 100}), &d).unwrap();
    assert_eq!(v.values.min_learning_hours, 100);
    assert_eq!(v.defaults.min_learning_hours, 48);
    assert_eq!(v.saved, vec!["min_learning_hours"]);
    settings::reset(&conn).unwrap();
    let v = settings::load(&conn, &d).unwrap();
    assert_eq!(v.values.min_learning_hours, 48);
    assert!(v.saved.is_empty());
}

#[test]
fn validate_rejects_out_of_range() {
    let ok = defaults();
    let mut s = ok.clone();
    s.min_learning_hours = 23;
    assert!(
        settings::validate(&s)
            .unwrap_err()
            .contains("Durée minimale d'apprentissage")
    );
    let mut s = ok.clone();
    s.spike_factor = 1.4;
    assert!(settings::validate(&s).is_err());
    let mut s = ok.clone();
    s.scan_min_ports = 4;
    assert!(settings::validate(&s).is_err());
    let mut s = ok.clone();
    s.alert_retention_days = 6;
    assert!(settings::validate(&s).is_err());
    assert!(settings::validate(&ok).is_ok());
}

#[test]
fn partial_patch_keeps_other_values() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&cfg(&dir)).unwrap();
    let conn = store.reader().unwrap();
    let d = defaults();
    settings::save(&conn, &json!({"spike_factor": 5.0}), &d).unwrap();
    settings::save(&conn, &json!({"enabled": {"port_scan": false}}), &d).unwrap();
    let v = settings::save(&conn, &json!({"new_host_ipv6": true}), &d).unwrap();
    assert_eq!(v.values.spike_factor, 5.0);
    assert!(!v.values.enabled[&AlertKind::PortScan]);
    assert!(v.values.enabled[&AlertKind::NewHost]);
    assert!(v.values.new_host_ipv6);
    assert_eq!(v.values.min_learning_hours, 72);
    assert_eq!(v.saved.len(), 3);
}

#[test]
fn unknown_key_is_rejected() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&cfg(&dir)).unwrap();
    let conn = store.reader().unwrap();
    let e = settings::save(&conn, &json!({"foo": 1}), &defaults()).unwrap_err();
    assert!(matches!(e, SettingsError::Unknown(_)));
    assert_eq!(e.to_string(), "Paramètre inconnu : foo");
    // Invalid values write nothing.
    let e = settings::save(
        &conn,
        &json!({"spike_factor": 5.0, "scan_min_ports": 4}),
        &defaults(),
    )
    .unwrap_err();
    assert!(matches!(e, SettingsError::Invalid(_)));
    assert!(settings::load(&conn, &defaults()).unwrap().saved.is_empty());
}

#[test]
fn schema_applies_twice() {
    let dir = TempDir::new().unwrap();
    drop(Store::open(&cfg(&dir)).unwrap());
    let store = Store::open(&cfg(&dir)).unwrap();
    let conn = store.reader().unwrap();
    let n: i64 = conn
        .query_row("SELECT nextval('baseline_alert_id')", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn zero_floors_are_accepted() {
    let d = settings::env_defaults(&env_of(&[
        ("NETMAP_BASELINE_SPIKE_FLOOR_BYTES", "0"),
        ("NETMAP_BASELINE_SPIKE_FLOOR_FLOWS", "0"),
    ]))
    .unwrap();
    assert_eq!((d.spike_floor_bytes, d.spike_floor_flows), (0, 0));
    let dir = TempDir::new().unwrap();
    let store = Store::open(&cfg(&dir)).unwrap();
    let conn = store.reader().unwrap();
    let v = settings::save(
        &conn,
        &json!({"spike_floor_bytes": 0, "spike_floor_flows": 0}),
        &defaults(),
    )
    .unwrap();
    assert_eq!(
        (v.values.spike_floor_bytes, v.values.spike_floor_flows),
        (0, 0)
    );
}

#[test]
fn type_errors_are_french() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&cfg(&dir)).unwrap();
    let conn = store.reader().unwrap();
    let e = settings::save(&conn, &json!({"spike_factor": "x"}), &defaults()).unwrap_err();
    assert_eq!(
        e.to_string(),
        "Valeur invalide pour spike_factor : nombre attendu."
    );
    let e = settings::save(&conn, &json!({"enabled": {"foo": true}}), &defaults()).unwrap_err();
    assert_eq!(e.to_string(), "Type d'alerte inconnu : foo");
    assert!(settings::load(&conn, &defaults()).unwrap().saved.is_empty());
}

/// `defaults` with `key` set to `v` (a whole number unless `spike_factor`).
fn with_value(key: &str, v: f64) -> BaselineSettings {
    let mut obj = serde_json::to_value(defaults()).unwrap();
    obj[key] = if key == "spike_factor" {
        json!(v)
    } else {
        json!(v as u64)
    };
    serde_json::from_value(obj).unwrap()
}

/// The server's ranges are the shared table the web form also follows
/// (`netmap_types::BASELINE_RANGES`): both bounds accepted, one step
/// beyond each refused, unbounded fields take a huge value.
#[test]
fn validate_matches_the_shared_range_table() {
    for (key, label, lo, hi) in netmap_types::BASELINE_RANGES {
        let step = if key == "spike_factor" { 0.1 } else { 1.0 };
        assert!(
            settings::validate(&with_value(key, lo)).is_ok(),
            "{key}={lo}"
        );
        if lo >= step {
            assert!(
                settings::validate(&with_value(key, lo - step)).is_err(),
                "{key} below {lo}"
            );
        }
        match hi {
            Some(hi) => {
                assert!(
                    settings::validate(&with_value(key, hi)).is_ok(),
                    "{key}={hi}"
                );
                let e = settings::validate(&with_value(key, hi + step)).unwrap_err();
                assert!(e.starts_with(&format!("{label} : valeur attendue")), "{e}");
            }
            None => assert!(
                settings::validate(&with_value(key, 1e12)).is_ok(),
                "{key} unbounded"
            ),
        }
    }
}
