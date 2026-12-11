//! Pure view-model of the Paramètres page (`/parametres`): no web-sys,
//! native tests.
//!
//! - Labels follow the plan (Task 8) and spec §7.
//! - Client validation follows `netmap_types::BASELINE_RANGES`, the table
//!   the server's validation is tested against too.
//! - `PUT /settings` carries only the changed keys; `enabled` only the
//!   changed kinds (the server merges it kind by kind).

use super::alertes_vm::{kind_label, kind_wire};
use crate::i18n::fmt_count;
use netmap_types::{AlertKind, BASELINE_RANGES, BaselineSettings, LearningStatus, SettingsFacts};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// One numeric field of the form.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Field {
    /// Wire key (`min_learning_hours`).
    pub key: &'static str,
    pub label: &'static str,
}

const fn field(key: &'static str, label: &'static str) -> Field {
    Field { key, label }
}

/// The numeric fields, in form order (the order of `BASELINE_RANGES`).
pub const FIELDS: [Field; 8] = [
    field(
        "min_learning_hours",
        "Durée minimale d'apprentissage (heures)",
    ),
    field("spike_factor", "Sensibilité des pics (facteur)"),
    field("spike_floor_bytes", "Seuil de volume (octets)"),
    field("spike_floor_flows", "Seuil de volume (flux)"),
    field("silence_min_flows", "Flux minimum pour un silence"),
    field("scan_min_ports", "Ports minimum pour un balayage"),
    field("alert_retention_days", "Conservation des alertes (jours)"),
    field(
        "baseline_forget_days",
        "Oubli d'une machine absente (jours)",
    ),
];

pub const IPV6_LABEL: &str = "Nouvelle machine en IPv6";
/// Wire key of the IPv6 switch.
pub const IPV6_KEY: &str = "new_host_ipv6";

/// Label of a kind's switch: the kind's name on the Alertes page.
pub fn switch_label(k: AlertKind) -> &'static str {
    kind_label(k)
}

/// Whether `key` holds a fractional value (only the spike factor does).
fn fractional(key: &str) -> bool {
    key == "spike_factor"
}

/// Decimals the spike factor keeps. Numbers are read and written with
/// integer arithmetic: core's float parsing and shortest formatting would
/// cost the bundle more than this page is worth.
const DECIMALS: usize = 6;
const SCALE: u64 = 1_000_000;

/// `1,5`, `20`, `50000000` (no grouping: the text goes back in an input).
fn fr_num(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        return format!("{}", v as i64);
    }
    let scaled = (v.abs() * SCALE as f64 + 0.5) as u64;
    let frac = format!("{:0w$}", scaled % SCALE, w = DECIMALS);
    format!(
        "{}{},{}",
        if v < 0.0 { "-" } else { "" },
        scaled / SCALE,
        frac.trim_end_matches('0')
    )
}

/// `12.25` (digits, one optional point, at most [`DECIMALS`] decimals) as
/// the nearest `f64`: one division of two exact integers.
fn parse_decimal(t: &str) -> Option<f64> {
    let (int, frac) = t.split_once('.').unwrap_or((t, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if int.is_empty() || int.len() > 12 || frac.len() > DECIMALS || !digits(int) || !digits(frac) {
        return None;
    }
    let mut n: u64 = 0;
    for b in int.bytes().chain(frac.bytes()) {
        n = n * 10 + u64::from(b - b'0');
    }
    Some(n as f64 / 10u64.pow(frac.len() as u32) as f64)
}

/// The current value of a numeric field.
pub fn value(s: &BaselineSettings, key: &str) -> f64 {
    match key {
        "min_learning_hours" => s.min_learning_hours.into(),
        "spike_factor" => s.spike_factor,
        "spike_floor_bytes" => s.spike_floor_bytes as f64,
        "spike_floor_flows" => s.spike_floor_flows as f64,
        "silence_min_flows" => s.silence_min_flows as f64,
        "scan_min_ports" => s.scan_min_ports.into(),
        "alert_retention_days" => s.alert_retention_days.into(),
        "baseline_forget_days" => s.baseline_forget_days.into(),
        _ => f64::NAN,
    }
}

/// The input text of a field's value.
pub fn fmt_value(s: &BaselineSettings, key: &str) -> String {
    fr_num(value(s, key))
}

/// Helper line under a field: its default, digits grouped.
pub fn default_hint(key: &str, d: &BaselineSettings) -> String {
    let v = value(d, key);
    let txt = if fractional(key) {
        fr_num(v)
    } else {
        fmt_count(v as u64)
    };
    format!("Par défaut : {txt}")
}

/// Client validation of one field's text, with the server's ranges
/// (`BASELINE_RANGES`): the value, or a French message for the field.
pub fn parse_field(key: &str, text: &str) -> Result<f64, String> {
    let t: String = text
        .chars()
        .filter(|c| !matches!(c, ' ' | '\u{a0}' | '\u{202f}' | '\u{2009}'))
        .collect();
    if t.is_empty() {
        return Err("Valeur requise.".into());
    }
    let v = if fractional(key) {
        match parse_decimal(&t.replace(',', ".")) {
            Some(v) => v,
            None => return Err("Nombre attendu (par exemple 2,5).".into()),
        }
    } else {
        if !t.chars().all(|c| c.is_ascii_digit()) {
            return Err("Nombre entier positif attendu.".into());
        }
        match t.parse::<u64>() {
            Ok(n) => n as f64,
            Err(_) => return Err("Nombre trop grand.".into()),
        }
    };
    let Some((_, lo, hi)) = BASELINE_RANGES.iter().find(|r| r.0 == key) else {
        return Ok(v);
    };
    match hi {
        Some(hi) if v < *lo || v > *hi => Err(format!(
            "Valeur attendue entre {} et {}.",
            fr_num(*lo),
            fr_num(*hi)
        )),
        None if v < *lo => Err(format!("Valeur attendue d'au moins {}.", fr_num(*lo))),
        _ => Ok(v),
    }
}

/// The form as typed: one text per [`FIELDS`] entry, the switches.
#[derive(Clone, Debug, PartialEq)]
pub struct Form {
    pub nums: Vec<String>,
    pub enabled: BTreeMap<AlertKind, bool>,
    pub new_host_ipv6: bool,
}

impl Form {
    pub fn from_settings(s: &BaselineSettings) -> Form {
        Form {
            nums: FIELDS.iter().map(|f| fmt_value(s, f.key)).collect(),
            enabled: AlertKind::ALL
                .into_iter()
                .map(|k| (k, s.enabled.get(&k).copied().unwrap_or(true)))
                .collect(),
            new_host_ipv6: s.new_host_ipv6,
        }
    }
}

/// Whether field `i` of the form holds a valid value other than the default
/// (the page marks it with a dot).
pub fn field_differs(form: &Form, i: usize, defaults: &BaselineSettings) -> bool {
    let key = FIELDS[i].key;
    form.nums
        .get(i)
        .and_then(|t| parse_field(key, t).ok())
        .is_some_and(|v| v != value(defaults, key))
}

/// Whether a kind's switch differs from the default.
pub fn kind_differs(form: &Form, k: AlertKind, defaults: &BaselineSettings) -> bool {
    form.enabled.get(&k).copied().unwrap_or(true)
        != defaults.enabled.get(&k).copied().unwrap_or(true)
}

/// The `PUT /settings` body: only the keys whose value differs from
/// `current` (for `enabled`, only the changed kinds); `None` while a field
/// is invalid.
pub fn patch(form: &Form, current: &BaselineSettings) -> Option<Map<String, Value>> {
    let mut out = Map::new();
    for (f, text) in FIELDS.iter().zip(&form.nums) {
        let v = parse_field(f.key, text).ok()?;
        // Untouched text never counts as a change (rounded display).
        if v == value(current, f.key) || text.trim() == fmt_value(current, f.key) {
            continue;
        }
        let json = if fractional(f.key) {
            Value::from(v)
        } else {
            Value::from(v as u64)
        };
        out.insert(f.key.into(), json);
    }
    let kinds: Map<String, Value> = form
        .enabled
        .iter()
        .filter(|(k, on)| current.enabled.get(k).copied().unwrap_or(true) != **on)
        .map(|(k, on)| (kind_wire(*k).to_string(), Value::Bool(*on)))
        .collect();
    if !kinds.is_empty() {
        out.insert("enabled".into(), Value::Object(kinds));
    }
    if form.new_host_ipv6 != current.new_host_ipv6 {
        out.insert(IPV6_KEY.into(), Value::Bool(form.new_host_ipv6));
    }
    Some(out)
}

/// The field a server 400 text is about: the server names the setting by
/// its own label (range errors) or by its key (type errors).
pub fn error_field(msg: &str) -> Option<&'static str> {
    const SERVER_LABELS: [(&str, &str); 6] = [
        ("Durée minimale d'apprentissage", "min_learning_hours"),
        ("Facteur de pic de volume", "spike_factor"),
        ("Flux minimum avant un silence", "silence_min_flows"),
        ("Nombre minimal de ports", "scan_min_ports"),
        ("Conservation des alertes", "alert_retention_days"),
        ("Oubli de la référence", "baseline_forget_days"),
    ];
    if let Some((_, k)) = SERVER_LABELS.iter().find(|(l, _)| msg.starts_with(l)) {
        return Some(k);
    }
    let key = msg
        .strip_prefix("Valeur invalide pour ")?
        .split(' ')
        .next()?;
    FIELDS.iter().map(|f| f.key).find(|k| *k == key)
}

/// Learning progress line of the facts block.
pub fn learning_text(l: &LearningStatus) -> String {
    if let Some((done, all)) = l.seeding {
        return format!("Initialisation de la ligne de base… {done} / {all} jours");
    }
    if l.learned_hours < l.min_hours {
        format!(
            "Apprentissage en cours : {} h / {} h",
            l.learned_hours, l.min_hours
        )
    } else {
        format!("Apprentissage terminé ({} h observées)", l.learned_hours)
    }
}

fn days(n: u32) -> String {
    if n == 1 {
        "1 jour".into()
    } else {
        format!("{} jours", fmt_count(n.into()))
    }
}

/// The read-only facts: `(label, value)`.
pub fn facts(f: &SettingsFacts) -> Vec<(&'static str, String)> {
    vec![
        ("Apprentissage", learning_text(&f.learning)),
        (
            "Machines dans la ligne de base",
            fmt_count(f.learning.hosts),
        ),
        ("Clés dans la ligne de base", fmt_count(f.learning.keys)),
        (
            "Conservation des flux détaillés",
            days(f.retention_raw_days),
        ),
        (
            "Conservation des agrégats par minute",
            days(f.retention_minute_days),
        ),
        (
            "Conservation des agrégats par heure",
            days(f.retention_hour_days),
        ),
        ("Conservation des rejeux", days(f.retention_replay_days)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use netmap_types::BASELINE_RANGES;
    use serde_json::json;

    fn builtin() -> BaselineSettings {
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

    fn set(form: &mut Form, key: &str, text: &str) {
        let i = FIELDS.iter().position(|f| f.key == key).unwrap();
        form.nums[i] = text.into();
    }

    #[test]
    fn labels_exact() {
        let labels: Vec<(&str, &str)> = FIELDS.iter().map(|f| (f.key, f.label)).collect();
        assert_eq!(
            labels,
            vec![
                (
                    "min_learning_hours",
                    "Durée minimale d'apprentissage (heures)"
                ),
                ("spike_factor", "Sensibilité des pics (facteur)"),
                ("spike_floor_bytes", "Seuil de volume (octets)"),
                ("spike_floor_flows", "Seuil de volume (flux)"),
                ("silence_min_flows", "Flux minimum pour un silence"),
                ("scan_min_ports", "Ports minimum pour un balayage"),
                ("alert_retention_days", "Conservation des alertes (jours)"),
                (
                    "baseline_forget_days",
                    "Oubli d'une machine absente (jours)"
                ),
            ]
        );
        assert_eq!(IPV6_LABEL, "Nouvelle machine en IPv6");
        let switches: Vec<&str> = AlertKind::ALL.into_iter().map(switch_label).collect();
        assert_eq!(
            switches,
            vec![
                "Nouvelle machine",
                "Nouveau port en écoute",
                "Nouveau port contacté",
                "Nouveau protocole",
                "Premier accès Internet",
                "Première connexion depuis Internet",
                "Balayage de ports",
                "Pic de trafic",
                "Silence inhabituel",
            ]
        );
        // Every range of the shared table has its field, in the same order.
        let keys: Vec<&str> = FIELDS.iter().map(|f| f.key).collect();
        let ranged: Vec<&str> = BASELINE_RANGES.iter().map(|r| r.0).collect();
        assert_eq!(keys, ranged);
    }

    #[test]
    fn client_validation_matches_server_ranges() {
        // The spec §7 table, as the server's test reads it too.
        assert_eq!(
            BASELINE_RANGES,
            [
                ("min_learning_hours", 24.0, Some(720.0)),
                ("spike_factor", 1.5, Some(20.0)),
                ("spike_floor_bytes", 0.0, None),
                ("spike_floor_flows", 0.0, None),
                ("silence_min_flows", 1.0, None),
                ("scan_min_ports", 5.0, Some(10_000.0)),
                ("alert_retention_days", 7.0, Some(3650.0)),
                ("baseline_forget_days", 7.0, Some(3650.0)),
            ]
        );
        let txt = |v: f64| format!("{v}");
        for (key, lo, hi) in BASELINE_RANGES {
            let step = if key == "spike_factor" { 0.1 } else { 1.0 };
            assert_eq!(parse_field(key, &txt(lo)), Ok(lo), "{key}={lo}");
            if lo >= step {
                assert!(parse_field(key, &txt(lo - step)).is_err(), "{key} < {lo}");
            }
            match hi {
                Some(hi) => {
                    assert_eq!(parse_field(key, &txt(hi)), Ok(hi), "{key}={hi}");
                    assert!(parse_field(key, &txt(hi + step)).is_err(), "{key} > {hi}");
                }
                None => assert!(parse_field(key, "1000000000000").is_ok(), "{key}"),
            }
        }
        // French input: decimal comma, grouped digits.
        assert_eq!(parse_field("spike_factor", "1,5"), Ok(1.5));
        assert_eq!(parse_field("spike_floor_bytes", "50 000 000"), Ok(5e7));
        assert_eq!(
            parse_field("min_learning_hours", "23"),
            Err("Valeur attendue entre 24 et 720.".into())
        );
        assert_eq!(
            parse_field("spike_factor", "25"),
            Err("Valeur attendue entre 1,5 et 20.".into())
        );
        assert_eq!(
            parse_field("silence_min_flows", "0"),
            Err("Valeur attendue d'au moins 1.".into())
        );
        for bad in ["", "abc", "-1", "2.5", "1e3"] {
            assert!(parse_field("scan_min_ports", bad).is_err(), "{bad:?}");
        }
        assert!(parse_field("spike_factor", "NaN").is_err());
        assert!(parse_field("spike_floor_bytes", "99999999999999999999999").is_err());
    }

    #[test]
    fn changed_keys_only_in_patch() {
        let cur = builtin();
        let form = Form::from_settings(&cur);
        assert_eq!(form.nums.len(), FIELDS.len());
        assert_eq!(patch(&form, &cur), Some(Map::new()), "nothing changed");

        let mut f = form.clone();
        set(&mut f, "spike_factor", "4,5");
        set(&mut f, "min_learning_hours", " 72 "); // same value, other text
        f.enabled.insert(AlertKind::PortScan, false);
        let p = patch(&f, &cur).unwrap();
        assert_eq!(
            Value::Object(p),
            json!({"spike_factor": 4.5, "enabled": {"port_scan": false}})
        );

        let mut f = form.clone();
        set(&mut f, "spike_floor_bytes", "0");
        f.new_host_ipv6 = true;
        let p = patch(&f, &cur).unwrap();
        assert_eq!(
            Value::Object(p),
            json!({"spike_floor_bytes": 0, "new_host_ipv6": true})
        );
        // Whole numbers go as JSON integers (the server wants them).
        let p = patch(&f, &cur).unwrap();
        assert!(p["spike_floor_bytes"].is_u64());

        let mut f = form;
        set(&mut f, "scan_min_ports", "4");
        assert!(
            patch(&f, &cur).is_none(),
            "an invalid field blocks the save"
        );
    }

    #[test]
    fn learning_text_and_facts() {
        let mut l = LearningStatus {
            learned_hours: 41,
            min_hours: 72,
            seeding: Some((3, 7)),
            hosts: 1234,
            keys: 56789,
        };
        assert_eq!(
            learning_text(&l),
            "Initialisation de la ligne de base… 3 / 7 jours"
        );
        l.seeding = None;
        assert_eq!(learning_text(&l), "Apprentissage en cours : 41 h / 72 h");
        l.learned_hours = 100;
        assert_eq!(learning_text(&l), "Apprentissage terminé (100 h observées)");
        let f = SettingsFacts {
            learning: l,
            retention_raw_days: 7,
            retention_minute_days: 30,
            retention_hour_days: 365,
            retention_replay_days: 1,
        };
        let rows = facts(&f);
        let labels: Vec<&str> = rows.iter().map(|r| r.0).collect();
        assert_eq!(
            labels,
            vec![
                "Apprentissage",
                "Machines dans la ligne de base",
                "Clés dans la ligne de base",
                "Conservation des flux détaillés",
                "Conservation des agrégats par minute",
                "Conservation des agrégats par heure",
                "Conservation des rejeux",
            ]
        );
        assert_eq!(rows[1].1, "1\u{202f}234");
        assert_eq!(rows[3].1, "7 jours");
        assert_eq!(rows[6].1, "1 jour");
    }

    #[test]
    fn dots_and_server_errors() {
        let d = builtin();
        let mut f = Form::from_settings(&d);
        assert!(
            FIELDS
                .iter()
                .enumerate()
                .all(|(i, _)| !field_differs(&f, i, &d))
        );
        set(&mut f, "spike_factor", "3,0");
        assert!(!field_differs(&f, 1, &d), "same value");
        set(&mut f, "spike_factor", "4");
        assert!(field_differs(&f, 1, &d));
        assert_eq!(
            default_hint("spike_floor_bytes", &d),
            "Par défaut : 50\u{202f}000\u{202f}000"
        );
        assert_eq!(default_hint("spike_factor", &d), "Par défaut : 3");
        assert_eq!(
            fmt_value(
                &BaselineSettings {
                    spike_factor: 1.5,
                    ..d.clone()
                },
                "spike_factor"
            ),
            "1,5"
        );
        // Server 400 texts land under their field.
        for (msg, key) in [
            (
                "Durée minimale d'apprentissage (heures) : valeur attendue entre 24 et 720.",
                Some("min_learning_hours"),
            ),
            (
                "Facteur de pic de volume : valeur attendue entre 1,5 et 20.",
                Some("spike_factor"),
            ),
            (
                "Flux minimum avant un silence : valeur attendue d'au moins 1.",
                Some("silence_min_flows"),
            ),
            (
                "Nombre minimal de ports d'un balayage : valeur attendue entre 5 et 10000.",
                Some("scan_min_ports"),
            ),
            (
                "Conservation des alertes (jours) : valeur attendue entre 7 et 3650.",
                Some("alert_retention_days"),
            ),
            (
                "Oubli de la référence (jours) : valeur attendue entre 7 et 3650.",
                Some("baseline_forget_days"),
            ),
            (
                "Valeur invalide pour spike_floor_flows : nombre entier positif attendu.",
                Some("spike_floor_flows"),
            ),
            ("Paramètre inconnu : foo", None),
            ("Erreur du serveur (code 500).", None),
        ] {
            assert_eq!(error_field(msg), key, "{msg}");
        }
    }
}
