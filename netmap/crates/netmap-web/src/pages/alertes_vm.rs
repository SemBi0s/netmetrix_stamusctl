//! Pure view-model of the Alertes page (`/alertes`): no web-sys, native tests.
//!
//! - Labels follow spec §5 (kinds) and the global constraints (statuses).
//! - Evidence arrives parsed (`[first]` or `[first, latest]`); volume
//!   evidence carries its hour in UTC, shown here in browser-local time.
//! - Volume bytes use the server's SI units (`2–4 Mo`), so an observed value
//!   reads against the expected range.

use super::graphe_vm::host_path;
use super::host_vm::{esc, fmt_endpoint, parse_host_param};
use crate::i18n::{fmt_bytes, fmt_count, fmt_time_local, fmt_time_local_secs, local_parts};
use crate::state::{Dur, LIVE, RangeSel, ViewState, encode};
use chrono::{DateTime, Utc};
use netmap_types::{Alert, AlertKind, AlertPage, AlertStatus, BulkResult};
use nmx_ds::{BadgeVariant, Tone};
use serde::Deserialize;
use serde_json::Value;
use std::fmt::Write;

/// The fields of `netmap_types::AlertsSummary` the badge, the KPIs and the
/// banner read (the bundle budget keeps this decoder small; checked against
/// the shared type by `summary_lite_matches_the_shared_type`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Summary {
    pub by_status: StatusCounts,
    /// By status, alerts whose status changed in the last 7 days (R31).
    #[serde(default)]
    pub changed_7d: StatusCounts,
    pub learning: Learning,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct StatusCounts {
    pub nouvelle: u64,
    pub vue: u64,
    pub traitee: u64,
    pub acceptee: u64,
}

/// The fields of `netmap_types::LearningStatus` the banner reads.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Learning {
    pub learned_hours: u32,
    pub min_hours: u32,
    pub seeding: Option<(u32, u32)>,
}

/// Rows asked for at first, and per "Afficher plus".
pub const PAGE: usize = 100;
/// Largest page the API serves (and largest bulk request).
pub const PAGE_MAX: usize = 500;
/// Tooltip of the dataset picker on this page.
pub const LIVE_ONLY: &str = "Les alertes portent uniquement sur le trafic direct";
pub const EMPTY: &str = "Aucune alerte sur la période.";

pub fn kind_label(k: AlertKind) -> &'static str {
    match k {
        AlertKind::NewHost => "Nouvelle machine",
        AlertKind::NewService => "Nouveau port en écoute",
        AlertKind::NewDstPort => "Nouveau port contacté",
        AlertKind::NewProtocol => "Nouveau protocole",
        AlertKind::FirstInternetOut => "Premier accès Internet",
        AlertKind::FirstInternetIn => "Première connexion depuis Internet",
        AlertKind::PortScan => "Balayage de ports",
        AlertKind::VolumeSpike => "Pic de trafic",
        AlertKind::VolumeSilence => "Silence inhabituel",
    }
}

/// Wire value of a kind (`new_service`), for the `kind` filter.
pub fn kind_wire(k: AlertKind) -> &'static str {
    match k {
        AlertKind::NewHost => "new_host",
        AlertKind::NewService => "new_service",
        AlertKind::NewDstPort => "new_dst_port",
        AlertKind::NewProtocol => "new_protocol",
        AlertKind::FirstInternetOut => "first_internet_out",
        AlertKind::FirstInternetIn => "first_internet_in",
        AlertKind::PortScan => "port_scan",
        AlertKind::VolumeSpike => "volume_spike",
        AlertKind::VolumeSilence => "volume_silence",
    }
}

pub fn kind_from_wire(s: &str) -> Option<AlertKind> {
    AlertKind::ALL.into_iter().find(|k| kind_wire(*k) == s)
}

pub fn kind_tone(k: AlertKind) -> Tone {
    match k {
        AlertKind::PortScan | AlertKind::FirstInternetIn => Tone::Crit,
        AlertKind::VolumeSpike | AlertKind::FirstInternetOut => Tone::Warn,
        AlertKind::VolumeSilence => Tone::Neutral,
        // Info has no colour tokens in nmx-ds yet: novelties use the accent.
        _ => Tone::Accent,
    }
}

pub fn status_label(s: AlertStatus) -> &'static str {
    match s {
        AlertStatus::Nouvelle => "Nouvelle",
        AlertStatus::Vue => "Vue",
        AlertStatus::Traitee => "Traitée",
        AlertStatus::Acceptee => "Acceptée",
    }
}

pub fn status_tone(s: AlertStatus) -> Tone {
    match s {
        AlertStatus::Nouvelle => Tone::Crit,
        AlertStatus::Vue => Tone::Warn,
        AlertStatus::Traitee => Tone::Ok,
        AlertStatus::Acceptee => Tone::Neutral,
    }
}

/// Status filter chips: `(label, wire list)`; the first is the default.
pub const STATUS_FILTERS: [(&str, &str); 6] = [
    ("Ouvertes", "nouvelle,vue"),
    ("Nouvelles", "nouvelle"),
    ("Vues", "vue"),
    ("Traitées", "traitee"),
    ("Acceptées", "acceptee"),
    ("Toutes", ""),
];

/// The list's filters besides the time window.
#[derive(Clone, Debug, PartialEq)]
pub struct Filters {
    /// Comma-separated wire statuses, empty for all.
    pub status: &'static str,
    pub kind: Option<AlertKind>,
    /// A canonical IP.
    pub host: Option<String>,
    pub limit: usize,
}

impl Default for Filters {
    fn default() -> Self {
        Filters {
            status: STATUS_FILTERS[0].1,
            kind: None,
            host: None,
            limit: PAGE,
        }
    }
}

fn rfc(t: DateTime<Utc>) -> String {
    encode(&t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// `GET /alerts` path for the filters and the window.
pub fn list_path(f: &Filters, from: DateTime<Utc>, to: DateTime<Utc>) -> String {
    let mut p = format!(
        "/alerts?from={}&to={}&limit={}",
        rfc(from),
        rfc(to),
        f.limit.min(PAGE_MAX)
    );
    if !f.status.is_empty() {
        let _ = write!(p, "&status={}", f.status);
    }
    if let Some(k) = f.kind {
        let _ = write!(p, "&kind={}", kind_wire(k));
    }
    if let Some(h) = &f.host {
        let _ = write!(p, "&host={}", encode(h));
    }
    p
}

/// The host filter field: `Ok(None)` when empty, the canonical IP, or a French error.
pub fn parse_host_filter(s: &str) -> Result<Option<String>, &'static str> {
    if s.trim().is_empty() {
        return Ok(None);
    }
    parse_host_param(s)
        .map(Some)
        .ok_or("Indiquez une adresse IP complète.")
}

/// The range the page uses. Alerts are live-only: a replay's custom window
/// (dataset other than live) gives way to the last 7 days; the shared state
/// is left as is for the other pages.
pub fn page_range(st: &ViewState) -> RangeSel {
    match &st.range {
        RangeSel::Custom { .. } if st.dataset != LIVE => RangeSel::Last(Dur::D7),
        r => r.clone(),
    }
}

/// The page's time window at `now`.
pub fn page_window(st: &ViewState, now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
    ViewState {
        range: page_range(st),
        ..ViewState::default()
    }
    .window(now)
}

/// Whether the page refreshes every 30 s (relative ranges only).
pub fn page_auto_refresh(st: &ViewState) -> bool {
    matches!(page_range(st), RangeSel::Last(_))
}

/// The note shown when [`page_range`] replaces a replay's window.
pub fn replay_note(st: &ViewState) -> Option<&'static str> {
    (page_range(st) != st.range).then_some(
        "Rejeu sélectionné : les alertes portent sur les 7 derniers jours du trafic direct.",
    )
}

/// Open alerts listed on the host page's card.
pub const HOST_CARD_MAX: usize = 10;

/// `GET /alerts` path of a host's open alerts (host page card): no window,
/// an open alert counts whenever it was last seen.
pub fn host_alerts_path(ip: &str) -> String {
    format!(
        "/alerts?host={}&status=nouvelle,vue&limit={HOST_CARD_MAX}",
        encode(ip)
    )
}

/// `/netmap/alertes/<id>?<view query>`: the alert's side panel.
fn alert_href(id: i64, st: &ViewState) -> String {
    let q = st.to_query();
    let base = format!("{}/alertes/{id}", crate::shell::BASE_PATH);
    if q.is_empty() {
        base
    } else {
        format!("{base}?{q}")
    }
}

/// Query parameter of `/alertes` that presets the host filter (read once
/// when the page mounts).
pub const HOST_PARAM: &str = "host";

/// `/netmap/alertes?<view query>&host=<ip>`: the list filtered on a host.
pub fn host_list_href(ip: &str, st: &ViewState) -> String {
    let q = st.to_query();
    let sep = if q.is_empty() { "" } else { "&" };
    format!(
        "{}/alertes?{q}{sep}{HOST_PARAM}={}",
        crate::shell::BASE_PATH,
        encode(ip)
    )
}

/// The host page's "Alertes de ligne de base" list as escaped HTML, newest
/// first, each line a link to the alert's panel; empty when the host has no
/// open alert (the card is then left out).
pub fn host_alerts_html(p: &AlertPage, ip: &str, st: &ViewState) -> String {
    if p.items.is_empty() {
        return String::new();
    }
    let mut items: Vec<&Alert> = p.items.iter().collect();
    items.sort_by(|a, b| b.last_ts.cmp(&a.last_ts).then(b.id.cmp(&a.id)));
    let mut h = String::from("<ul class=\"host-alerts\">");
    for a in items {
        let _ = write!(
            h,
            "<li><a class=\"host-alerts__link\" href=\"{}\">",
            esc(&alert_href(a.id, st))
        );
        badge(&mut h, kind_tone(a.kind), kind_label(a.kind), false);
        if !a.key.is_empty() {
            let _ = write!(
                h,
                "<span class=\"mono\">{}</span>",
                esc(&key_text(a, false))
            );
        }
        let _ = write!(
            h,
            "<span class=\"host-alerts__time\">{}</span>",
            esc(&fmt_time_local(a.last_ts))
        );
        badge(
            &mut h,
            status_tone(a.status),
            status_label(a.status),
            a.status == AlertStatus::Nouvelle,
        );
        h.push_str("</a></li>");
    }
    h.push_str("</ul>");
    if p.next_cursor.is_some() {
        let _ = write!(
            h,
            "<p class=\"host-none\"><a href=\"{}\">Voir toutes les alertes</a></p>",
            esc(&host_list_href(ip, st))
        );
    }
    h
}

/// Spoken text of the nav badge.
pub fn badge_label(n: u64) -> String {
    if n > 1 {
        format!("{} nouvelles alertes", fmt_count(n))
    } else {
        format!("{n} nouvelle alerte")
    }
}

/// Count of `nouvelle` alerts for the nav badge, `None` (hidden) at 0.
pub fn badge_count(s: &Summary) -> Option<u64> {
    Some(s.by_status.nouvelle).filter(|n| *n > 0)
}

pub fn status_count(s: &Summary, st: AlertStatus) -> u64 {
    let c = &s.by_status;
    match st {
        AlertStatus::Nouvelle => c.nouvelle,
        AlertStatus::Vue => c.vue,
        AlertStatus::Traitee => c.traitee,
        AlertStatus::Acceptee => c.acceptee,
    }
}

/// Banner while the baseline is being seeded or learnt (§9).
pub fn learning_banner(l: &Learning) -> Option<String> {
    if let Some((done, all)) = l.seeding {
        return Some(format!(
            "Initialisation de la ligne de base… {done} / {all} jours"
        ));
    }
    (l.learned_hours < l.min_hours).then(|| {
        format!(
            "Apprentissage en cours : {} h / {} h — aucune alerte avant la fin",
            l.learned_hours, l.min_hours
        )
    })
}

/// `il y a 5 min`, `il y a 1 h 35 min`, `il y a 3 j`.
pub fn fmt_ago(now: DateTime<Utc>, t: DateTime<Utc>) -> String {
    let m = (now - t).num_minutes().max(0);
    match m {
        0 => "à l'instant".into(),
        1..=59 => format!("il y a {m} min"),
        60..=1439 if m % 60 == 0 => format!("il y a {} h", m / 60),
        60..=1439 => format!("il y a {} h {} min", m / 60, m % 60),
        _ => format!("il y a {} j", m / 1440),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: i64,
    /// Last occurrence, Unix seconds (the page refreshes `ago` in place).
    pub last: i64,
    /// Last occurrence, browser-local.
    pub time: String,
    pub ago: String,
    pub kind: &'static str,
    pub kind_tone: Tone,
    pub host: String,
    /// `—` for host-level kinds.
    pub key: String,
    pub count: String,
    pub status: &'static str,
    pub status_tone: Tone,
}

/// Ports a short key shows before "(+n)".
const KEY_PORTS_SHOWN: usize = 3;

/// The key as text: a `new_dst_port` alert lists its ports (comma-separated
/// on the wire), all of them when `full`, else the first
/// [`KEY_PORTS_SHOWN`] and how many more; empty for host-level kinds.
pub fn key_text(a: &Alert, full: bool) -> String {
    if a.kind != AlertKind::NewDstPort {
        return a.key.clone();
    }
    let ports: Vec<&str> = a.key.split(',').filter(|p| !p.is_empty()).collect();
    if full || ports.len() <= KEY_PORTS_SHOWN {
        return ports.join(", ");
    }
    format!(
        "{} (+{})",
        ports[..KEY_PORTS_SHOWN].join(", "),
        ports.len() - KEY_PORTS_SHOWN
    )
}

/// Table rows, newest last occurrence first (ties: newest id).
pub fn rows(p: &AlertPage, now: DateTime<Utc>) -> Vec<Row> {
    let mut items: Vec<&Alert> = p.items.iter().collect();
    items.sort_by(|a, b| b.last_ts.cmp(&a.last_ts).then(b.id.cmp(&a.id)));
    items
        .into_iter()
        .map(|a| Row {
            id: a.id,
            last: a.last_ts.timestamp(),
            time: fmt_time_local(a.last_ts),
            ago: fmt_ago(now, a.last_ts),
            kind: kind_label(a.kind),
            kind_tone: kind_tone(a.kind),
            host: a.host.clone(),
            key: if a.key.is_empty() {
                "—".into()
            } else {
                key_text(a, false)
            },
            count: fmt_count(a.count),
            status: status_label(a.status),
            status_tone: status_tone(a.status),
        })
        .collect()
}

pub const COLS: [(&str, bool); 6] = [
    ("Heure locale", false),
    ("Type", false),
    ("Hôte", false),
    ("Clé", false),
    ("Occurrences", true),
    ("Statut", false),
];

fn badge(h: &mut String, tone: Tone, text: &str, dot: bool) {
    let _ = write!(
        h,
        "<span class=\"nmx-badge nmx-badge--{} nmx-badge--{}\">{}{}</span>",
        tone.class(),
        BadgeVariant::Soft.class(),
        if dot {
            "<span class=\"nmx-badge__dot\"></span>"
        } else {
            ""
        },
        esc(text)
    );
}

/// The alert table as one escaped HTML string (one DOM write; clicks and
/// checkbox changes are delegated). Checked boxes and the opened row are
/// synced by the page, so a selection never rebuilds the table.
pub fn table_html(rows: &[Row], st: &ViewState) -> String {
    let mut h = String::from(
        "<table class=\"tbl tbl--alerts\"><thead><tr><th scope=\"col\" class=\"tbl__check\">\
         <input type=\"checkbox\" data-all aria-label=\"Tout sélectionner\"></th>",
    );
    for (t, right) in COLS {
        let c = if right { " class=\"r\"" } else { "" };
        let _ = write!(h, "<th scope=\"col\"{c}>{}</th>", esc(t));
    }
    h.push_str("</tr></thead><tbody>");
    for r in rows {
        let _ = write!(
            h,
            "<tr data-id=\"{id}\"><td class=\"tbl__check\"><input type=\"checkbox\" data-sel=\"{id}\" \
             aria-label=\"Sélectionner l'alerte {id}\"></td><td><button type=\"button\" \
             class=\"tbl__pick mono\" data-open=\"{id}\" aria-pressed=\"false\">{}</button>\
             <span class=\"tbl__sub\" data-ago=\"{}\"></span></td><td>",
            esc(&r.time),
            r.last,
            id = r.id
        );
        badge(&mut h, r.kind_tone, r.kind, false);
        h.push_str("</td><td>");
        match host_href(&r.host, st) {
            Some((ip, href)) => {
                let _ = write!(
                    h,
                    "<a class=\"host-link mono\" href=\"{}\" data-ip=\"{}\">{}</a>",
                    esc(&href),
                    esc(&ip),
                    esc(&r.host)
                );
            }
            None => {
                let _ = write!(h, "<span class=\"mono\">{}</span>", esc(&r.host));
            }
        }
        let _ = write!(
            h,
            "</td><td class=\"mono\">{}</td><td class=\"r mono\">{}</td><td>",
            esc(&r.key),
            esc(&r.count)
        );
        badge(&mut h, r.status_tone, r.status, r.status_tone == Tone::Crit);
        h.push_str("</td></tr>");
    }
    h.push_str("</tbody></table>");
    h
}

/// `(canonical ip, href)` of a host link, `None` for text that is no IP.
pub fn host_href(host: &str, st: &ViewState) -> Option<(String, String)> {
    let ip = parse_host_param(host)?;
    let href = format!("{}{}", crate::shell::BASE_PATH, host_path(&ip, st));
    Some((ip, href))
}

/// The panel's facts and evidence as one escaped HTML string (the buttons
/// stay components): badges, host link, key, times, count, what was normal,
/// then the evidence lines.
pub fn panel_html(a: &Alert, st: &ViewState) -> String {
    let mut h = String::from("<div class=\"detail__badges\">");
    badge(&mut h, kind_tone(a.kind), kind_label(a.kind), false);
    badge(
        &mut h,
        status_tone(a.status),
        status_label(a.status),
        a.status == AlertStatus::Nouvelle,
    );
    h.push_str("</div><dl class=\"detail__list\"><dt>Hôte</dt><dd>");
    match host_href(&a.host, st) {
        Some((ip, href)) => {
            let _ = write!(
                h,
                "<a class=\"host-link mono\" href=\"{}\" data-ip=\"{}\">{}</a>",
                esc(&href),
                esc(&ip),
                esc(&a.host)
            );
        }
        None => {
            let _ = write!(h, "<span class=\"mono\">{}</span>", esc(&a.host));
        }
    }
    h.push_str("</dd>");
    let key = if a.key.is_empty() {
        "—".to_string()
    } else {
        key_text(a, true)
    };
    let key_label = if a.kind == AlertKind::NewDstPort {
        "Ports"
    } else {
        "Clé"
    };
    for (k, v) in [
        (key_label, key),
        ("Première occurrence", fmt_time_local(a.first_ts)),
        ("Dernière occurrence", fmt_time_local(a.last_ts)),
        ("Occurrences", fmt_count(a.count)),
    ] {
        let _ = write!(h, "<dt>{}</dt><dd class=\"mono\">{}</dd>", esc(k), esc(&v));
    }
    h.push_str("</dl>");
    if let Some(x) = expected_text(a) {
        let _ = write!(
            h,
            "<p class=\"alert-panel__usual\">Habituellement : <span class=\"mono\">{}</span></p>",
            esc(&x)
        );
    }
    h.push_str("<p class=\"eyebrow eyebrow--detail\">Preuves</p>");
    let lines = evidence_lines(a);
    if lines.is_empty() {
        h.push_str("<p class=\"detail__hint\">Aucun détail enregistré.</p>");
        return h;
    }
    h.push_str("<dl class=\"detail__list\">");
    for (k, v) in lines {
        if v.is_empty() {
            let _ = write!(h, "<dt class=\"detail__sub\">{}</dt>", esc(&k));
        } else {
            let _ = write!(h, "<dt>{}</dt><dd class=\"mono\">{}</dd>", esc(&k), esc(&v));
        }
    }
    h.push_str("</dl>");
    h
}

/// `<option>`s of the kind filter (after "Tous les types").
pub fn kind_options_html() -> String {
    let mut h = String::from("<option value=\"\">Tous les types</option>");
    for k in AlertKind::ALL {
        let _ = write!(
            h,
            "<option value=\"{}\">{}</option>",
            kind_wire(k),
            esc(kind_label(k))
        );
    }
    h
}

/// The triage buttons a status allows (ruling R25): `acceptee` is final, a
/// `traitee` alert never goes back to `vue`, accept stays possible after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Actions {
    pub vue: bool,
    pub traitee: bool,
    pub accept: bool,
}

pub fn actions(s: AlertStatus) -> Actions {
    match s {
        AlertStatus::Nouvelle => Actions {
            vue: true,
            traitee: true,
            accept: true,
        },
        AlertStatus::Vue => Actions {
            vue: false,
            traitee: true,
            accept: true,
        },
        AlertStatus::Traitee => Actions {
            vue: false,
            traitee: false,
            accept: true,
        },
        AlertStatus::Acceptee => Actions {
            vue: false,
            traitee: false,
            accept: false,
        },
    }
}

/// Question of the accept confirmation for `n` alerts.
pub fn accept_question(n: usize) -> String {
    format!(
        "Accepter {} comme normal ? Ce comportement ne sera plus signalé.",
        if n > 1 { "ces alertes" } else { "cette alerte" }
    )
}

/// Result line of a bulk action.
pub fn bulk_message(r: &BulkResult) -> String {
    let s = |n: u64| if n > 1 { "s" } else { "" };
    let mut m = format!(
        "{} alerte{} mise{} à jour",
        fmt_count(r.updated),
        s(r.updated),
        s(r.updated)
    );
    if r.skipped > 0 {
        let _ = write!(
            m,
            ", {} ignorée{} (déjà dans cet état ou finale{})",
            fmt_count(r.skipped),
            s(r.skipped),
            s(r.skipped)
        );
    }
    m
}

/// The selected ids still listed, in table order.
pub fn prune(selected: &[i64], listed: &[Row]) -> Vec<i64> {
    listed
        .iter()
        .map(|r| r.id)
        .filter(|id| selected.contains(id))
        .collect()
}

// ------------------------------------------------------------- evidence

fn instant(v: &Value, k: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(v.get(k)?.as_str()?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn num(v: &Value, k: &str) -> Option<u64> {
    v.get(k)?.as_u64()
}

fn text(v: &Value, k: &str) -> Option<String> {
    v.get(k)?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn list(v: &Value, k: &str) -> Vec<String> {
    v.get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Bytes in SI units, the server's way for expected ranges (`12 Mo`, `2,5 ko`).
pub fn si_bytes(v: u64) -> String {
    const UNITS: [&str; 5] = ["o", "ko", "Mo", "Go", "To"];
    let (mut i, mut div) = (0, 1f64);
    while i + 1 < UNITS.len() && v as f64 >= div * 1000.0 {
        div *= 1000.0;
        i += 1;
    }
    let x = v as f64 / div;
    let tenths = (x * 10.0).round() / 10.0;
    let n = if x < 10.0 && tenths.fract() != 0.0 {
        format!("{tenths:.1}").replace('.', ",")
    } else {
        format!("{}", x.round())
    };
    format!("{n} {}", UNITS[i])
}

/// Local hour bounds of an evidence hour: `(start, end)`.
fn local_hours(t: DateTime<Utc>) -> (u32, u32) {
    let h = local_parts(t).3;
    (h, (h + 1) % 24)
}

/// "What was normal" (§9): `2–4 Mo entre 14 h et 15 h`, from the alert's
/// expected range and its latest evidence hour (local time).
pub fn expected_text(a: &Alert) -> Option<String> {
    let range = a.expected.as_deref().filter(|s| !s.is_empty())?;
    match a.evidence.last().and_then(|e| instant(e, "hour")) {
        Some(t) => {
            let (h1, h2) = local_hours(t);
            Some(format!("{range} entre {h1} h et {h2} h"))
        }
        None => Some(range.to_string()),
    }
}

fn event_lines(a: &Alert, e: &Value, head: &str, out: &mut Vec<(String, String)>) {
    if !e.is_object() {
        return;
    }
    let mut push = |k: &str, v: String| out.push((k.to_string(), v));
    match a.kind {
        AlertKind::VolumeSpike | AlertKind::VolumeSilence => {
            if let Some(t) = instant(e, "hour") {
                let (h1, h2) = local_hours(t);
                let (d, m, y, ..) = local_parts(t);
                if head != "Événement" {
                    push(head, String::new());
                }
                push("Heure", format!("{d:02}/{m:02}/{y} {h1} h – {h2} h"));
            }
            if let Some(b) = num(e, "observed_bytes") {
                push("Octets observés", si_bytes(b));
            }
            if let Some(f) = num(e, "observed_flows") {
                push("Flux observés", fmt_count(f));
            }
            // Each event carries the range of its own hour; a single event's
            // is the panel's "Habituellement" line already.
            let two = head != "Événement";
            if let Some(r) = text(e, "expected")
                .or_else(|| a.expected.clone())
                .filter(|_| two)
            {
                match instant(e, "hour") {
                    Some(t) => {
                        let (h1, h2) = local_hours(t);
                        push("Habituellement", format!("{r} entre {h1} h et {h2} h"));
                    }
                    None => push("Habituellement", r),
                }
            }
            let peers = list(e, "top_peers");
            if !peers.is_empty() {
                push("Principaux pairs", peers.join(", "));
            }
        }
        AlertKind::PortScan => {
            if head != "Événement" {
                push(head, String::new());
            }
            if let Some(n) = num(e, "ports") {
                push("Ports distincts", fmt_count(n));
            }
            if let Some(n) = num(e, "targets") {
                push("Cibles", fmt_count(n));
            }
            let sample: Vec<String> = e
                .get("sample")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|s| Some(format!("{} {}", text(s, "ip")?, text(s, "key")?)))
                        .collect()
                })
                .unwrap_or_default();
            if !sample.is_empty() {
                push("Exemples", sample.join(", "));
            }
        }
        _ => {
            if let Some(t) = instant(e, "ts") {
                push(head, fmt_time_local_secs(t));
            }
            if let (Some(s), Some(d)) = (text(e, "src_ip"), text(e, "dst_ip")) {
                let port = |k| num(e, k).and_then(|p| u16::try_from(p).ok());
                push(
                    "Flux",
                    format!(
                        "{} → {}",
                        fmt_endpoint(&s, port("src_port")),
                        fmt_endpoint(&d, port("dst_port"))
                    ),
                );
            }
            match (text(e, "proto"), text(e, "app_proto")) {
                (Some(p), Some(a)) => push("Protocole", format!("{p} · {a}")),
                (Some(p), None) | (None, Some(p)) => push("Protocole", p),
                _ => {}
            }
            if let (Some(ts), Some(tc)) = (num(e, "bytes_toserver"), num(e, "bytes_toclient")) {
                push(
                    "Octets",
                    format!(
                        "{} vers le serveur · {} vers le client",
                        fmt_bytes(ts),
                        fmt_bytes(tc)
                    ),
                );
            }
            if let Some(c) = text(e, "community_id") {
                push("Community ID", c);
            }
            let names = list(e, "peer_names");
            if !names.is_empty() {
                push("Noms du pair", names.join(", "));
            }
        }
    }
}

/// Evidence as `(label, value)` lines: one event, or the first then the
/// latest (a line with an empty value is a sub-heading).
pub fn evidence_lines(a: &Alert) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let two = a.evidence.len() > 1;
    for (i, e) in a.evidence.iter().take(2).enumerate() {
        let head = match (two, i) {
            (false, _) => "Événement",
            (true, 0) => "Premier événement",
            _ => "Dernier événement",
        };
        event_lines(a, e, head, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use netmap_types::{AlertsSummary, LearningStatus};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn t(h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 11, h, m, 0).unwrap()
    }

    fn alert(id: i64, kind: AlertKind, last: DateTime<Utc>, ev: Vec<serde_json::Value>) -> Alert {
        Alert {
            id,
            host: "10.0.0.5".into(),
            kind,
            key: "tcp/445".into(),
            status: AlertStatus::Nouvelle,
            first_ts: last,
            last_ts: last,
            count: 1234,
            evidence: ev,
            expected: None,
            updated_at: last,
        }
    }

    #[test]
    fn kind_labels_are_french_and_exact() {
        let want = [
            (AlertKind::NewHost, "Nouvelle machine"),
            (AlertKind::NewService, "Nouveau port en écoute"),
            (AlertKind::NewDstPort, "Nouveau port contacté"),
            (AlertKind::NewProtocol, "Nouveau protocole"),
            (AlertKind::FirstInternetOut, "Premier accès Internet"),
            (
                AlertKind::FirstInternetIn,
                "Première connexion depuis Internet",
            ),
            (AlertKind::PortScan, "Balayage de ports"),
            (AlertKind::VolumeSpike, "Pic de trafic"),
            (AlertKind::VolumeSilence, "Silence inhabituel"),
        ];
        assert_eq!(want.len(), AlertKind::ALL.len());
        for (k, l) in want {
            assert_eq!(kind_label(k), l, "{k:?}");
        }
        let st = [
            (AlertStatus::Nouvelle, "Nouvelle"),
            (AlertStatus::Vue, "Vue"),
            (AlertStatus::Traitee, "Traitée"),
            (AlertStatus::Acceptee, "Acceptée"),
        ];
        for (s, l) in st {
            assert_eq!(status_label(s), l);
        }
    }

    #[test]
    fn evidence_lines_for_novelty_and_volume() {
        let flow = json!({
            "ts": "2026-12-11T10:05:07.000000Z",
            "src_ip": "203.0.113.9", "src_port": 51000,
            "dst_ip": "10.0.0.5", "dst_port": 445,
            "proto": "TCP", "app_proto": "smb",
            "bytes_toserver": 2048, "bytes_toclient": 512,
            "community_id": "1:abc=", "peer_names": ["evil.example"],
        });
        let a = alert(1, AlertKind::NewService, t(10, 5), vec![flow.clone()]);
        let l = evidence_lines(&a);
        let get = |l: &[(String, String)], k: &str| {
            l.iter()
                .find(|(a, _)| a == k)
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| panic!("no {k} in {l:?}"))
        };
        assert_eq!(get(&l, "Événement"), "11/12 10:05:07");
        assert_eq!(get(&l, "Flux"), "203.0.113.9:51000 → 10.0.0.5:445");
        assert_eq!(get(&l, "Protocole"), "TCP · smb");
        assert_eq!(
            get(&l, "Octets"),
            "2,00 Ko vers le serveur · 512 o vers le client"
        );
        assert_eq!(get(&l, "Community ID"), "1:abc=");
        assert_eq!(get(&l, "Noms du pair"), "evil.example");

        // First and latest: both events, in that order.
        let a = alert(2, AlertKind::NewService, t(10, 5), vec![flow.clone(), flow]);
        let l = evidence_lines(&a);
        let heads: Vec<_> = l
            .iter()
            .filter(|(k, _)| k.ends_with("événement") || k == "Événement")
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(heads, ["Premier événement", "Dernier événement"]);

        // Volume: the UTC hour shown in local time (UTC natively), SI bytes
        // like the server's expected range, peers listed.
        let vol = json!({
            "hour": "2026-12-11T14:00:00Z",
            "observed_bytes": 12_400_000u64, "observed_flows": 830,
            "expected": "2–4 Mo", "top_peers": ["10.0.0.9", "8.8.8.8"],
        });
        let mut a = alert(3, AlertKind::VolumeSpike, t(15, 0), vec![vol]);
        a.expected = Some("2–4 Mo".into());
        let l = evidence_lines(&a);
        assert_eq!(get(&l, "Heure"), "11/12/2026 14 h – 15 h");
        assert_eq!(get(&l, "Octets observés"), "12 Mo");
        assert_eq!(get(&l, "Flux observés"), "830");
        // One event: "what was normal" is the panel's own line, not repeated.
        assert!(l.iter().all(|(k, _)| k != "Habituellement"), "{l:?}");
        assert_eq!(
            expected_text(&a).as_deref(),
            Some("2–4 Mo entre 14 h et 15 h")
        );
        assert_eq!(get(&l, "Principaux pairs"), "10.0.0.9, 8.8.8.8");

        // Scan.
        let scan = json!({"ports": 31, "targets": 4,
            "sample": [{"ip": "10.0.0.7", "key": "tcp/22"}, {"ip": "10.0.0.8", "key": "tcp/23"}]});
        let a = alert(4, AlertKind::PortScan, t(9, 0), vec![scan]);
        let l = evidence_lines(&a);
        assert_eq!(get(&l, "Ports distincts"), "31");
        assert_eq!(get(&l, "Cibles"), "4");
        assert_eq!(get(&l, "Exemples"), "10.0.0.7 tcp/22, 10.0.0.8 tcp/23");

        // Unknown shapes never panic and show nothing.
        let a = alert(5, AlertKind::NewHost, t(9, 0), vec![json!("x"), json!({})]);
        assert!(evidence_lines(&a).is_empty());
    }

    #[test]
    fn rows_sorted_and_local_time() {
        let mut b = alert(7, AlertKind::PortScan, t(9, 30), vec![]);
        b.key = String::new();
        b.status = AlertStatus::Traitee;
        let page = AlertPage {
            items: vec![
                b,
                alert(8, AlertKind::NewHost, t(11, 0), vec![]),
                alert(9, AlertKind::NewService, t(11, 0), vec![]),
            ],
            next_cursor: None,
        };
        let r = rows(&page, t(11, 5));
        assert_eq!(r.iter().map(|r| r.id).collect::<Vec<_>>(), [9, 8, 7]);
        assert_eq!(r[0].time, "11/12/2026 11:00");
        assert_eq!(r[0].ago, "il y a 5 min");
        assert_eq!(r[0].kind, "Nouveau port en écoute");
        assert_eq!(r[0].count, "1\u{202f}234");
        assert_eq!(r[0].status, "Nouvelle");
        assert_eq!(r[2].key, "—", "host-level kinds have no key");
        assert_eq!(r[2].status, "Traitée");
        assert_eq!(r[2].ago, "il y a 1 h 35 min");
    }

    #[test]
    fn dst_port_alert_lists_its_ports() {
        let mut a = alert(3, AlertKind::NewDstPort, t(11, 0), vec![]);
        a.key = "tcp/8080,udp/5353,tcp/22,tcp/3000,tcp/9000".into();
        let page = AlertPage {
            items: vec![a.clone()],
            next_cursor: None,
        };
        // Table and host card: the first three, then how many more.
        assert_eq!(
            rows(&page, t(11, 5))[0].key,
            "tcp/8080, udp/5353, tcp/22 (+2)"
        );
        assert!(
            host_alerts_html(&page, "10.0.0.5", &ViewState::default())
                .contains("tcp/8080, udp/5353, tcp/22 (+2)")
        );
        // Panel: all of them, under « Ports ».
        let h = panel_html(&a, &ViewState::default());
        assert!(h.contains("<dt>Ports</dt>"), "{h}");
        assert!(h.contains("tcp/8080, udp/5353, tcp/22, tcp/3000, tcp/9000"));
        // Up to three: all shown; other kinds keep « Clé ».
        a.key = "tcp/8080,udp/5353".into();
        let page = AlertPage {
            items: vec![a],
            next_cursor: None,
        };
        assert_eq!(rows(&page, t(11, 5))[0].key, "tcp/8080, udp/5353");
        let b = alert(4, AlertKind::NewService, t(11, 0), vec![]);
        assert!(panel_html(&b, &ViewState::default()).contains("<dt>Clé</dt>"));
    }

    fn summary(by_status: &[(AlertStatus, u64)]) -> Summary {
        let full = AlertsSummary {
            by_status: by_status.iter().copied().collect(),
            by_kind: AlertKind::ALL.into_iter().map(|k| (k, 1)).collect(),
            changed_7d: BTreeMap::new(),
            learning: LearningStatus::default(),
        };
        serde_json::from_value(serde_json::to_value(full).unwrap()).unwrap()
    }

    #[test]
    fn badge_hidden_when_zero() {
        assert_eq!(badge_count(&summary(&[])), None, "absent");
        let s = summary(&[(AlertStatus::Nouvelle, 0), (AlertStatus::Vue, 4)]);
        assert_eq!(badge_count(&s), None, "zero new, only seen ones");
        assert_eq!(status_count(&s, AlertStatus::Vue), 4);
        let s = summary(&[(AlertStatus::Nouvelle, 3)]);
        assert_eq!(badge_count(&s), Some(3));
    }

    #[test]
    fn summary_lite_matches_the_shared_type() {
        let full = AlertsSummary {
            by_status: [
                (AlertStatus::Nouvelle, 1),
                (AlertStatus::Vue, 2),
                (AlertStatus::Traitee, 3),
                (AlertStatus::Acceptee, 4),
            ]
            .into(),
            by_kind: BTreeMap::new(),
            changed_7d: [(AlertStatus::Traitee, 5), (AlertStatus::Acceptee, 6)].into(),
            learning: LearningStatus {
                learned_hours: 41,
                min_hours: 72,
                seeding: Some((12, 30)),
                hosts: 9,
                keys: 99,
            },
        };
        let lite: Summary = serde_json::from_value(serde_json::to_value(full).unwrap()).unwrap();
        assert_eq!(
            lite,
            Summary {
                by_status: StatusCounts {
                    nouvelle: 1,
                    vue: 2,
                    traitee: 3,
                    acceptee: 4
                },
                changed_7d: StatusCounts {
                    traitee: 5,
                    acceptee: 6,
                    ..Default::default()
                },
                learning: Learning {
                    learned_hours: 41,
                    min_hours: 72,
                    seeding: Some((12, 30)),
                },
            }
        );
    }

    #[test]
    fn learning_banner_text() {
        let mut l = Learning {
            learned_hours: 41,
            min_hours: 72,
            seeding: None,
        };
        assert_eq!(
            learning_banner(&l).as_deref(),
            Some("Apprentissage en cours : 41 h / 72 h — aucune alerte avant la fin")
        );
        l.seeding = Some((12, 30));
        assert_eq!(
            learning_banner(&l).as_deref(),
            Some("Initialisation de la ligne de base… 12 / 30 jours")
        );
        l.seeding = None;
        l.learned_hours = 72;
        assert_eq!(learning_banner(&l), None);
    }

    #[test]
    fn actions_follow_the_status_rules() {
        let a = |s| actions(s);
        assert_eq!(
            a(AlertStatus::Nouvelle),
            Actions {
                vue: true,
                traitee: true,
                accept: true
            }
        );
        assert_eq!(
            a(AlertStatus::Vue),
            Actions {
                vue: false,
                traitee: true,
                accept: true
            }
        );
        // R25: traitee never goes back to vue; accept stays possible.
        assert_eq!(
            a(AlertStatus::Traitee),
            Actions {
                vue: false,
                traitee: false,
                accept: true
            }
        );
        assert_eq!(
            a(AlertStatus::Acceptee),
            Actions {
                vue: false,
                traitee: false,
                accept: false
            }
        );
    }

    #[test]
    fn paths_carry_filters_and_window() {
        let f = Filters::default();
        assert_eq!(
            list_path(&f, t(10, 0), t(11, 0)),
            "/alerts?from=2026-12-11T10:00:00Z&to=2026-12-11T11:00:00Z&limit=100&status=nouvelle,vue"
        );
        let f = Filters {
            status: "",
            kind: Some(AlertKind::VolumeSpike),
            host: Some("fe80::1".into()),
            limit: 900,
        };
        assert_eq!(
            list_path(&f, t(10, 0), t(11, 0)),
            "/alerts?from=2026-12-11T10:00:00Z&to=2026-12-11T11:00:00Z&limit=500&kind=volume_spike&host=fe80::1"
        );
        assert_eq!(parse_host_filter(" "), Ok(None));
        assert_eq!(parse_host_filter("10.0.0.5"), Ok(Some("10.0.0.5".into())));
        assert!(parse_host_filter("10.0.0").is_err());
        for k in AlertKind::ALL {
            assert_eq!(kind_from_wire(kind_wire(k)), Some(k));
            assert_eq!(
                serde_json::to_value(k).unwrap(),
                json!(kind_wire(k)),
                "wire value of {k:?}"
            );
        }
    }

    #[test]
    fn table_is_escaped_and_links_hosts() {
        let mut a = alert(3, AlertKind::NewProtocol, t(10, 0), vec![]);
        a.key = "<b>".into();
        let page = AlertPage {
            items: vec![a],
            next_cursor: None,
        };
        let html = table_html(&rows(&page, t(10, 0)), &ViewState::default());
        assert!(html.contains("&lt;b&gt;"), "{html}");
        assert!(!html.contains("<b>"));
        assert!(html.contains("href=\"/netmap/hotes/10.0.0.5\" data-ip=\"10.0.0.5\""));
        assert!(html.contains("data-sel=\"3\""));
        assert!(html.contains("data-open=\"3\""));
        assert!(html.contains("<th scope=\"col\">Heure locale</th>"));
    }

    #[test]
    fn bulk_message_and_two_volume_events() {
        assert_eq!(
            bulk_message(&BulkResult {
                updated: 3,
                skipped: 0
            }),
            "3 alertes mises à jour"
        );
        assert_eq!(
            bulk_message(&BulkResult {
                updated: 1,
                skipped: 2
            }),
            "1 alerte mise à jour, 2 ignorées (déjà dans cet état ou finales)"
        );
        let ev = |h: &str, e: &str| json!({"hour": h, "observed_bytes": 1, "observed_flows": 0, "expected": e, "top_peers": []});
        let mut a = alert(
            1,
            AlertKind::VolumeSilence,
            t(15, 0),
            vec![
                ev("2026-12-10T03:00:00Z", "5–9 flux"),
                ev("2026-12-11T14:00:00Z", "6–9 flux"),
            ],
        );
        a.expected = Some("6–9 flux".into());
        let l = evidence_lines(&a);
        let usual: Vec<_> = l
            .iter()
            .filter(|(k, _)| k == "Habituellement")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(
            usual,
            ["5–9 flux entre 3 h et 4 h", "6–9 flux entre 14 h et 15 h"]
        );
        assert_eq!(
            expected_text(&a).as_deref(),
            Some("6–9 flux entre 14 h et 15 h")
        );
        assert_eq!(si_bytes(2_500), "2,5 ko");
        assert_eq!(si_bytes(999), "999 o");
    }

    #[test]
    fn panel_html_lists_facts_and_evidence() {
        let flow = json!({"ts": "2026-12-11T10:05:07Z", "src_ip": "10.0.0.5", "src_port": 40000,
            "dst_ip": "1.1.1.1", "dst_port": 443, "proto": "TCP", "app_proto": "<tls>",
            "bytes_toserver": 1, "bytes_toclient": 2, "community_id": "", "peer_names": []});
        let a = alert(6, AlertKind::FirstInternetOut, t(10, 5), vec![flow]);
        let h = panel_html(&a, &ViewState::default());
        assert!(h.contains("Premier accès Internet"), "{h}");
        assert!(h.contains("nmx-badge--crit"), "status Nouvelle: crit badge");
        assert!(h.contains("data-ip=\"10.0.0.5\""));
        assert!(h.contains("<dt>Flux</dt><dd class=\"mono\">10.0.0.5:40000 → 1.1.1.1:443</dd>"));
        assert!(h.contains("TCP · &lt;tls&gt;"));
        assert!(!h.contains("Community ID"), "empty id omitted");
        assert!(!h.contains("Habituellement"));
        let none = alert(7, AlertKind::NewHost, t(10, 5), vec![]);
        assert!(panel_html(&none, &ViewState::default()).contains("Aucun détail enregistré."));
    }

    #[test]
    fn page_window_ignores_a_replay_window() {
        use crate::state::{Dur, RangeSel};
        let now = t(12, 0);
        let replay = ViewState {
            dataset: "capture-1".into(),
            range: RangeSel::Custom {
                from: t(1, 0),
                to: t(2, 0),
            },
            ..ViewState::default()
        };
        // Replay window: the last 7 days of live traffic, refreshed.
        assert_eq!(page_range(&replay), RangeSel::Last(Dur::D7));
        assert_eq!(
            page_window(&replay, now),
            (now - chrono::TimeDelta::days(7), now)
        );
        assert!(page_auto_refresh(&replay));
        // A relative range chosen while a replay is selected still applies.
        let rel = ViewState {
            range: RangeSel::Last(Dur::H24),
            ..replay.clone()
        };
        assert_eq!(page_range(&rel), RangeSel::Last(Dur::H24));
        // Live: the range as chosen, a custom one included (no refresh).
        let live = ViewState {
            dataset: crate::state::LIVE.into(),
            ..replay.clone()
        };
        assert_eq!(page_window(&live, now), (t(1, 0), t(2, 0)));
        assert!(!page_auto_refresh(&live));
        assert_eq!(page_range(&ViewState::default()), RangeSel::Last(Dur::H1));
    }

    #[test]
    fn table_keeps_the_age_out_of_the_html() {
        let page = AlertPage {
            items: vec![alert(3, AlertKind::NewHost, t(10, 0), vec![])],
            next_cursor: None,
        };
        let a = table_html(&rows(&page, t(10, 5)), &ViewState::default());
        let b = table_html(&rows(&page, t(11, 30)), &ViewState::default());
        assert_eq!(a, b, "a tick must not change the table");
        assert!(
            a.contains(&format!("data-ago=\"{}\"", t(10, 0).timestamp())),
            "{a}"
        );
        assert!(!a.contains("il y a"));
    }

    #[test]
    fn badge_label_is_spoken() {
        assert_eq!(badge_label(1), "1 nouvelle alerte");
        assert_eq!(badge_label(11), "11 nouvelles alertes");
    }

    #[test]
    fn replay_note_only_when_the_page_overrides_the_window() {
        use crate::state::{Dur, RangeSel};
        let replay = ViewState {
            dataset: "capture-1".into(),
            range: RangeSel::Custom {
                from: t(1, 0),
                to: t(2, 0),
            },
            ..ViewState::default()
        };
        assert_eq!(
            replay_note(&replay),
            Some(
                "Rejeu sélectionné : les alertes portent sur les 7 derniers jours du trafic direct."
            )
        );
        let rel = ViewState {
            range: RangeSel::Last(Dur::H24),
            ..replay.clone()
        };
        assert_eq!(replay_note(&rel), None);
        let live = ViewState {
            dataset: crate::state::LIVE.into(),
            ..replay
        };
        assert_eq!(replay_note(&live), None);
    }

    #[test]
    fn host_card_lists_open_alerts_escaped_with_panel_links() {
        assert_eq!(
            host_alerts_path("fd00::1"),
            "/alerts?host=fd00::1&status=nouvelle,vue&limit=10"
        );
        let empty = AlertPage {
            items: vec![],
            next_cursor: None,
        };
        assert_eq!(
            host_alerts_html(&empty, "10.0.0.5", &ViewState::default()),
            ""
        );
        let mut a = alert(7, AlertKind::NewService, t(10, 0), vec![]);
        a.key = "<img src=x onerror=alert(1)>".into();
        let mut b = alert(9, AlertKind::NewHost, t(11, 0), vec![]);
        b.key = String::new();
        b.status = AlertStatus::Vue;
        let page = AlertPage {
            items: vec![a, b],
            next_cursor: Some("c".into()),
        };
        let html = host_alerts_html(&page, "10.0.0.5", &ViewState::default());
        assert!(!html.contains("<img"), "{html}");
        assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"));
        assert!(html.contains("href=\"/netmap/alertes/7\""), "{html}");
        assert!(html.contains("href=\"/netmap/alertes/9\""));
        // Newest first; labels and statuses in French.
        assert!(html.find("/alertes/9").unwrap() < html.find("/alertes/7").unwrap());
        assert!(html.contains("Nouveau port en écoute"));
        assert!(html.contains(">Vue<"));
        // More open alerts than shown: the Alertes page filtered on the host.
        assert!(
            html.contains("href=\"/netmap/alertes?host=10.0.0.5\">Voir toutes les alertes"),
            "{html}"
        );
    }
}
