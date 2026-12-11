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

/// The numeric fields, in form order: keys and labels of the shared
/// `BASELINE_RANGES` (ruling R32: one label table for the form and the
/// server's messages).
pub const FIELDS: [Field; 8] = {
    let mut out = [Field { key: "", label: "" }; 8];
    let mut i = 0;
    while i < out.len() {
        out[i] = Field {
            key: BASELINE_RANGES[i].0,
            label: BASELINE_RANGES[i].1,
        };
        i += 1;
    }
    out
};

pub const IPV6_LABEL: &str = "Nouvelle machine en IPv6";
/// Wire key of the IPv6 switch.
pub const IPV6_KEY: &str = "new_host_ipv6";

/// Label of a kind's switch: the kind's name on the Alertes page.
pub fn switch_label(k: AlertKind) -> &'static str {
    kind_label(k)
}

/// A field's value: whole numbers stay `u64` from the text to the JSON
/// (no precision lost above 2^53); only the spike factor is fractional.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Num {
    Whole(u64),
    Frac(f64),
}

impl Num {
    fn json(self) -> Value {
        match self {
            Num::Whole(n) => Value::from(n),
            Num::Frac(v) => Value::from(v),
        }
    }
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

/// The spike factor as typed back in its input: `1,5`, `20`.
fn fr_frac(v: f64) -> String {
    // In range (1.5–20) by validation; anything else shows its whole part.
    if !(0.0..1e12).contains(&v) {
        return format!("{}", v as i64);
    }
    let scaled = (v * SCALE as f64 + 0.5) as u64;
    let frac = format!("{:0w$}", scaled % SCALE, w = DECIMALS);
    let frac = frac.trim_end_matches('0');
    if frac.is_empty() {
        format!("{}", scaled / SCALE)
    } else {
        format!("{},{frac}", scaled / SCALE)
    }
}

/// A bound of the shared table as text (`1,5`, `10000`).
fn fr_bound(v: f64) -> String {
    fr_frac(v)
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
pub fn value(s: &BaselineSettings, key: &str) -> Num {
    match key {
        "min_learning_hours" => Num::Whole(s.min_learning_hours.into()),
        "spike_factor" => Num::Frac(s.spike_factor),
        "spike_floor_bytes" => Num::Whole(s.spike_floor_bytes),
        "spike_floor_flows" => Num::Whole(s.spike_floor_flows),
        "silence_min_flows" => Num::Whole(s.silence_min_flows),
        "scan_min_ports" => Num::Whole(s.scan_min_ports.into()),
        "alert_retention_days" => Num::Whole(s.alert_retention_days.into()),
        "baseline_forget_days" => Num::Whole(s.baseline_forget_days.into()),
        _ => Num::Frac(f64::NAN),
    }
}

/// The input text of a field's value (digits not grouped).
pub fn fmt_value(s: &BaselineSettings, key: &str) -> String {
    match value(s, key) {
        Num::Whole(n) => n.to_string(),
        Num::Frac(v) => fr_frac(v),
    }
}

/// Helper line under a field: its default, digits grouped.
pub fn default_hint(key: &str, d: &BaselineSettings) -> String {
    let txt = match value(d, key) {
        Num::Whole(n) => fmt_count(n),
        Num::Frac(v) => fr_frac(v),
    };
    format!("Par défaut : {txt}")
}

/// Client validation of one field's text, with the shared ranges
/// (`BASELINE_RANGES`): the value, or a French message for the field.
pub fn parse_field(key: &str, text: &str) -> Result<Num, String> {
    let t: String = text
        .chars()
        .filter(|c| !matches!(c, ' ' | '\u{a0}' | '\u{202f}' | '\u{2009}'))
        .collect();
    if t.is_empty() {
        return Err("Valeur requise.".into());
    }
    let (lo, hi) = BASELINE_RANGES
        .iter()
        .find(|r| r.0 == key)
        .map_or((0.0, None), |r| (r.2, r.3));
    let out = || match hi {
        Some(hi) => format!(
            "Valeur attendue entre {} et {}.",
            fr_bound(lo),
            fr_bound(hi)
        ),
        None => format!("Valeur attendue d'au moins {}.", fr_bound(lo)),
    };
    if fractional(key) {
        let v = parse_decimal(&t.replace(',', "."))
            .ok_or_else(|| String::from("Nombre attendu (par exemple 2,5)."))?;
        if v < lo || hi.is_some_and(|hi| v > hi) {
            return Err(out());
        }
        return Ok(Num::Frac(v));
    }
    if !t.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Nombre entier positif attendu.".into());
    }
    let n: u64 = t.parse().map_err(|_| String::from("Nombre trop grand."))?;
    // Whole bounds are small integers: exact as u64.
    if n < lo as u64 || hi.is_some_and(|hi| n > hi as u64) {
        return Err(out());
    }
    Ok(Num::Whole(n))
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
        out.insert(f.key.into(), v.json());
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

/// The field a server 400 text is about: range errors start with the
/// field's label (the shared table, R32), type errors name its key.
pub fn error_field(msg: &str) -> Option<&'static str> {
    if let Some(f) = FIELDS
        .iter()
        .find(|f| msg.starts_with(&format!("{} :", f.label)))
    {
        return Some(f.key);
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
        let ranges: Vec<_> = BASELINE_RANGES.iter().map(|r| (r.0, r.2, r.3)).collect();
        assert_eq!(
            ranges,
            vec![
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
        for (key, _, lo, hi) in BASELINE_RANGES {
            let step = if key == "spike_factor" { 0.1 } else { 1.0 };
            let num = |v: f64| {
                if key == "spike_factor" {
                    Num::Frac(v)
                } else {
                    Num::Whole(v as u64)
                }
            };
            assert_eq!(parse_field(key, &txt(lo)), Ok(num(lo)), "{key}={lo}");
            if lo >= step {
                assert!(parse_field(key, &txt(lo - step)).is_err(), "{key} < {lo}");
            }
            match hi {
                Some(hi) => {
                    assert_eq!(parse_field(key, &txt(hi)), Ok(num(hi)), "{key}={hi}");
                    assert!(parse_field(key, &txt(hi + step)).is_err(), "{key} > {hi}");
                }
                None => assert!(parse_field(key, "1000000000000").is_ok(), "{key}"),
            }
        }
        // French input: decimal comma, grouped digits.
        assert_eq!(parse_field("spike_factor", "1,5"), Ok(Num::Frac(1.5)));
        assert_eq!(
            parse_field("spike_floor_bytes", "50 000 000"),
            Ok(Num::Whole(50_000_000))
        );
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
                "Sensibilité des pics (facteur) : valeur attendue entre 1,5 et 20.",
                Some("spike_factor"),
            ),
            (
                "Flux minimum pour un silence : valeur attendue d'au moins 1.",
                Some("silence_min_flows"),
            ),
            (
                "Ports minimum pour un balayage : valeur attendue entre 5 et 10000.",
                Some("scan_min_ports"),
            ),
            (
                "Conservation des alertes (jours) : valeur attendue entre 7 et 3650.",
                Some("alert_retention_days"),
            ),
            (
                "Oubli d'une machine absente (jours) : valeur attendue entre 7 et 3650.",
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
        // Every label of the shared table leads back to its own field.
        for f in FIELDS {
            let msg = format!("{} : valeur attendue entre 1 et 2.", f.label);
            assert_eq!(error_field(&msg), Some(f.key), "{msg}");
        }
    }

    #[test]
    fn whole_numbers_round_trip_exactly() {
        let floor = FIELDS
            .iter()
            .position(|f| f.key == "spike_floor_bytes")
            .unwrap();
        for big in [1_000_000_000_000_000u64, u64::MAX] {
            let cur = BaselineSettings {
                spike_floor_bytes: big,
                ..builtin()
            };
            // Shown exactly, valid, and untouched means nothing to send.
            let f = Form::from_settings(&cur);
            assert_eq!(f.nums[floor], big.to_string());
            assert_eq!(patch(&f, &cur), Some(Map::new()), "{big}");
            assert!(!field_differs(&f, floor, &cur));
            // Typed exactly, sent exactly (no f64 on the way).
            let mut f = Form::from_settings(&builtin());
            f.nums[floor] = big.to_string();
            let p = patch(&f, &builtin()).unwrap();
            assert_eq!(p["spike_floor_bytes"].as_u64(), Some(big));
            f.nums[floor] = (big - 1).to_string();
            let p = patch(&f, &cur).unwrap();
            assert_eq!(p["spike_floor_bytes"].as_u64(), Some(big - 1));
        }
        let max = BaselineSettings {
            spike_floor_bytes: u64::MAX,
            ..builtin()
        };
        assert_eq!(
            default_hint("spike_floor_bytes", &max),
            "Par défaut : 18\u{202f}446\u{202f}744\u{202f}073\u{202f}709\u{202f}551\u{202f}615"
        );
        assert!(parse_field("spike_floor_bytes", "18446744073709551616").is_err());
    }
}
