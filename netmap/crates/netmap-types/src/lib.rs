//! Shared API types for the netmap server and web UI.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Dir {
    Out,
    In,
    Both,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum DatasetKind {
    Live,
    Replay,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct Dataset {
    pub id: String,
    pub kind: DatasetKind,
    pub name: String,
    pub first_event: Option<DateTime<Utc>>,
    pub last_event: Option<DateTime<Utc>>,
    pub imported_at: DateTime<Utc>,
    pub flows: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct GraphNode {
    pub id: String,
    pub label: String,
    pub bytes: u64,
    pub rank: Option<u32>,
    pub internal: bool,
    pub alerted: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct GraphEdge {
    pub src: String,
    pub dst: String,
    pub bytes: u64,
    pub flows: u64,
    pub services: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct GraphResponse {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    /// Edges before the `/graph` edge cap (`edges.len()` when not capped).
    #[serde(default)]
    pub edges_total: u64,
    /// `/graph` kept only the heaviest edges (`edges.len() < edges_total`).
    #[serde(default)]
    pub edges_truncated: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct NetGroup {
    pub id: String,
    pub name: String,
    pub cidr: Option<String>,
    pub internal: bool,
    pub host_count: u64,
    pub bytes: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct GroupEdge {
    pub src: String,
    pub dst: String,
    pub bytes: u64,
    pub flows: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct NetworksResponse {
    pub groups: Vec<NetGroup>,
    pub edges: Vec<GroupEdge>,
    pub hosts: Vec<GraphNode>,
    pub host_edges: Vec<GraphEdge>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct FlowPath {
    pub src: String,
    pub service: String,
    pub dst: String,
    pub bytes: u64,
    pub flows: u64,
    pub first: DateTime<Utc>,
    pub last: DateTime<Utc>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct PathsResponse {
    pub paths: Vec<FlowPath>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct TopTalker {
    pub ip: String,
    pub label: String,
    pub rank: u32,
    pub bytes_out: u64,
    pub bytes_in: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct SearchHit {
    pub ip: String,
    pub label: String,
    pub matched: String,
    pub kind: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct HostSummary {
    pub ip: String,
    pub label: String,
    pub names: Vec<String>,
    pub mac: Option<String>,
    pub mac_vendor: Option<String>,
    pub network: Option<String>,
    pub internal: bool,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub rank: Option<u32>,
    pub bytes_out: u64,
    pub bytes_in: u64,
    pub flows_out: u64,
    pub flows_in: u64,
    pub peers_internal: u64,
    pub peers_external: u64,
    pub delta_out_pct: Option<f64>,
    pub delta_in_pct: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct TimelinePoint {
    pub t: DateTime<Utc>,
    pub bytes_out: u64,
    pub bytes_in: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct TimelineResponse {
    pub step_secs: u32,
    pub points: Vec<TimelinePoint>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct Peer {
    pub ip: String,
    pub label: String,
    pub dir: Dir,
    pub services: Vec<String>,
    pub bytes: u64,
    pub flows: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct ServiceUse {
    pub service: String,
    pub bytes: u64,
    pub flows: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct HostServices {
    pub as_client: Vec<ServiceUse>,
    pub as_server: Vec<ServiceUse>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct NameSeen {
    pub name: String,
    pub source: String,
    pub count: u64,
    pub last: DateTime<Utc>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct AlertSeen {
    pub signature_id: u64,
    pub signature: String,
    pub severity: u8,
    pub count: u64,
    pub last: DateTime<Utc>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct FileSeen {
    pub ts: DateTime<Utc>,
    pub filename: String,
    pub app_proto: String,
    pub peer: String,
    pub dir: Dir,
    pub size: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct FlowRow {
    pub ts_start: DateTime<Utc>,
    pub ts_end: DateTime<Utc>,
    pub src_ip: String,
    pub src_port: Option<u16>,
    pub dst_ip: String,
    pub dst_port: Option<u16>,
    pub proto: String,
    pub app_proto: Option<String>,
    pub pkts_ts: u64,
    pub pkts_tc: u64,
    pub bytes_ts: u64,
    pub bytes_tc: u64,
    pub state: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct FlowPage {
    pub rows: Vec<FlowRow>,
    pub next_cursor: Option<String>,
    pub total: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct Health {
    /// `eve.json` exists at its configured path.
    pub eve_present: bool,
    /// netmap's own delay: 0 while the collector is caught up (it reached
    /// the end of `eve.json` within the last 2 s), else now − the newest
    /// live event read, bounded by the time since it last reached the end
    /// of the file. `None` when not caught up and no live event was read
    /// yet (a first back-fill, a replay-only file).
    pub ingest_lag_secs: Option<f64>,
    /// now − the newest live event read, of any type (`stats` included):
    /// how long Suricata has been quiet, not a delay of netmap.
    #[serde(default)]
    pub last_event_age_secs: Option<f64>,
    /// The collector reached the end of `eve.json` within the last 2 s.
    #[serde(default)]
    pub caught_up: bool,
    pub events_per_sec: f64,
    pub skipped_lines: u64,
    pub db_bytes: u64,
    pub parquet_bytes: u64,
    /// Total size of the cold `*.zst` files (packed archive days).
    #[serde(default)]
    pub cold_bytes: u64,
    /// Total size of the unpacked copies of cold days (`data_dir/thaw`):
    /// temporary, deleted an hour after their last use.
    #[serde(default)]
    pub thaw_bytes: u64,
    /// `NETMAP_COLD_AFTER_DAYS`; 0 when packing is off.
    #[serde(default)]
    pub cold_after_days: u32,
    pub rss_bytes: u64,
    /// One recent reason a line was skipped (an error message, truncated;
    /// never the line itself).
    #[serde(default)]
    pub skip_example: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct RawNotice {
    pub retained_days: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct PortStat {
    /// `None` is the grouped "éphémère" source-port row.
    pub port: Option<u16>,
    pub proto: String,
    pub service: String,
    pub flows: u64,
    pub bytes: u64,
    pub clients: u64,
    pub servers: u64,
    pub is_new: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct ProtoStat {
    pub name: String,
    /// `transport` or `application`.
    pub layer: String,
    pub flows: u64,
    pub bytes: u64,
    pub hosts: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct PortTalker {
    pub client: String,
    pub client_label: String,
    pub server: String,
    pub server_label: String,
    pub bytes: u64,
    pub flows: u64,
    pub first: DateTime<Utc>,
    pub last: DateTime<Utc>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct PortHeatmap {
    pub step_secs: u32,
    /// Service labels, one per row of `flows`.
    pub ports: Vec<String>,
    pub buckets: Vec<DateTime<Utc>>,
    /// `[port][bucket]`.
    pub flows: Vec<Vec<u64>>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct PortsKpis {
    pub dst_ports: u64,
    pub app_protocols: u64,
    pub new_ports: u64,
    pub tls_share_pct: f64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    #[test]
    fn types_roundtrip_json() {
        let t = Utc.with_ymd_and_hms(2026, 12, 9, 10, 0, 0).unwrap();
        let h = HostSummary {
            ip: "10.0.0.1".into(),
            label: "srv".into(),
            names: vec!["a.example".into()],
            mac: None,
            mac_vendor: None,
            network: Some("LAN".into()),
            internal: true,
            first_seen: t,
            last_seen: t,
            rank: Some(1),
            bytes_out: 10,
            bytes_in: 20,
            flows_out: 1,
            flows_in: 2,
            peers_internal: 3,
            peers_external: 4,
            delta_out_pct: Some(38.0),
            delta_in_pct: None,
        };
        let s = serde_json::to_string(&h).unwrap();
        let back: HostSummary = serde_json::from_str(&s).unwrap();
        assert_eq!(h, back);
    }

    #[test]
    fn port_types_roundtrip_json() {
        let t = Utc.with_ymd_and_hms(2026, 12, 9, 10, 0, 0).unwrap();
        let p = PortStat {
            port: None,
            proto: "TCP".into(),
            service: "éphémère".into(),
            flows: 3,
            bytes: 4,
            clients: 1,
            servers: 2,
            is_new: false,
        };
        let s = serde_json::to_string(&p).unwrap();
        assert!(s.contains("\"port\":null") && s.contains("\"is_new\":false"));
        assert_eq!(p, serde_json::from_str::<PortStat>(&s).unwrap());
        let h = PortHeatmap {
            step_secs: 60,
            ports: vec!["SMB".into()],
            buckets: vec![t],
            flows: vec![vec![7]],
        };
        let s = serde_json::to_string(&h).unwrap();
        assert_eq!(h, serde_json::from_str::<PortHeatmap>(&s).unwrap());
    }

    #[test]
    fn dir_serialises_snake_case() {
        assert_eq!(serde_json::to_string(&Dir::Both).unwrap(), "\"both\"");
    }
}

/// Kind of baseline alert (spec §6). Ordered: used as a map key.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    NewHost,
    NewService,
    NewDstPort,
    NewProtocol,
    FirstInternetOut,
    FirstInternetIn,
    PortScan,
    VolumeSpike,
    VolumeSilence,
}

impl AlertKind {
    pub const ALL: [AlertKind; 9] = [
        AlertKind::NewHost,
        AlertKind::NewService,
        AlertKind::NewDstPort,
        AlertKind::NewProtocol,
        AlertKind::FirstInternetOut,
        AlertKind::FirstInternetIn,
        AlertKind::PortScan,
        AlertKind::VolumeSpike,
        AlertKind::VolumeSilence,
    ];
}

/// Alert lifecycle; wire values are ASCII, labels are French.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum AlertStatus {
    Nouvelle,
    Vue,
    Traitee,
    Acceptee,
}

/// Baseline detection settings (spec §7).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BaselineSettings {
    pub min_learning_hours: u32,
    pub spike_factor: f64,
    pub spike_floor_bytes: u64,
    pub spike_floor_flows: u64,
    pub silence_min_flows: u64,
    pub scan_min_ports: u32,
    pub alert_retention_days: u32,
    pub baseline_forget_days: u32,
    pub enabled: BTreeMap<AlertKind, bool>,
    pub new_host_ipv6: bool,
}

/// Each numeric [`BaselineSettings`] field (spec §7, ruling R32):
/// `(key, French label, min, max)`, bounds inclusive, `max` `None` when
/// unbounded. Every field but `spike_factor` is a whole number. The labels
/// are the web form's and the server's validation messages'; the server's
/// validation and the web form are both tested against this one table.
pub const BASELINE_RANGES: [(&str, &str, f64, Option<f64>); 8] = [
    (
        "min_learning_hours",
        "Durée minimale d'apprentissage (heures)",
        24.0,
        Some(720.0),
    ),
    (
        "spike_factor",
        "Sensibilité des pics (facteur)",
        1.5,
        Some(20.0),
    ),
    ("spike_floor_bytes", "Seuil de volume (octets)", 0.0, None),
    ("spike_floor_flows", "Seuil de volume (flux)", 0.0, None),
    (
        "silence_min_flows",
        "Flux minimum pour un silence",
        1.0,
        None,
    ),
    (
        "scan_min_ports",
        "Ports minimum pour un balayage",
        5.0,
        Some(10_000.0),
    ),
    (
        "alert_retention_days",
        "Conservation des alertes (jours)",
        7.0,
        Some(3650.0),
    ),
    (
        "baseline_forget_days",
        "Oubli d'une machine absente (jours)",
        7.0,
        Some(3650.0),
    ),
];

/// The French label of a [`BASELINE_RANGES`] key (the key itself when unknown).
pub fn setting_label(key: &str) -> &str {
    BASELINE_RANGES
        .iter()
        .find(|r| r.0 == key)
        .map_or(key, |r| r.1)
}

/// Effective settings, the defaults (env or built-in), the keys saved in the
/// UI and read-only facts (spec §7).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SettingsView {
    pub values: BaselineSettings,
    pub defaults: BaselineSettings,
    pub saved: Vec<String>,
    pub facts: SettingsFacts,
}

/// Read-only facts shown with the settings: learning progress and the
/// retention windows from the environment (days).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct SettingsFacts {
    pub learning: LearningStatus,
    pub retention_raw_days: u32,
    pub retention_minute_days: u32,
    pub retention_hour_days: u32,
    pub retention_replay_days: u32,
}

/// Baseline learning progress (spec §6.1, §6.5).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct LearningStatus {
    /// Hours holding at least one live flow (at most 720).
    pub learned_hours: u32,
    /// `min_learning_hours` in effect: no alert before `learned_hours` reaches it.
    pub min_hours: u32,
    /// `(days done, days in all)` while the history seeding runs, `None` once done.
    pub seeding: Option<(u32, u32)>,
    /// Internal hosts in the baseline.
    pub hosts: u64,
    /// Every key of the baseline (hosts included).
    pub keys: u64,
}

/// One baseline alert (spec §6.4).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Alert {
    pub id: i64,
    /// The internal host, as IP text.
    pub host: String,
    pub kind: AlertKind,
    /// `tcp/445`, `smb`, … (empty for host-level kinds). `new_dst_port`
    /// keeps one open alert per host: its key lists the host's new ports,
    /// comma-separated, in order of first sight (`tcp/8080,udp/5353`).
    pub key: String,
    pub status: AlertStatus,
    pub first_ts: DateTime<Utc>,
    pub last_ts: DateTime<Utc>,
    pub count: u64,
    /// The first triggering event, then the latest one (at most 2): a flow
    /// for novelties, `{ports, targets, sample}` for scans, `{hour,
    /// observed_bytes, observed_flows, expected, top_peers}` for volume.
    pub evidence: Vec<serde_json::Value>,
    /// What was normal, in words (volume alerts).
    pub expected: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// One page of alerts, newest `last_ts` first; `next_cursor` is `None` on
/// the last page.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AlertPage {
    pub items: Vec<Alert>,
    pub next_cursor: Option<String>,
}

/// Alert counts (page header, nav badge) and learning progress.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AlertsSummary {
    pub by_status: BTreeMap<AlertStatus, u64>,
    pub by_kind: BTreeMap<AlertKind, u64>,
    /// Alerts by status whose status last changed (`updated_at`) in the
    /// last 7 days (ruling R31: the "Traitées 7 j" / "Acceptées 7 j" KPIs).
    pub changed_7d: BTreeMap<AlertStatus, u64>,
    pub learning: LearningStatus,
}

/// `POST /alerts/bulk` answer.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BulkResult {
    pub updated: u64,
    pub skipped: u64,
}
