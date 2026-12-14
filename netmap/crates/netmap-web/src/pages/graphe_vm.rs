//! Pure view-model of the Graph dashboard: no web-sys, native tests.

use crate::canvas::model::{EDGE_SEP, edge_id, rank_step};
use crate::i18n::{fmt_bytes, fmt_count, fmt_time_local};
use crate::state::{RangeSel, ViewState};
use netmap_types::{GraphEdge, GraphNode, GraphResponse, TopTalker};
use std::collections::HashSet;
use std::net::IpAddr;

pub const GRAPH_LIMIT: u32 = 300;
pub const TOP_LIMIT: u32 = 10;

/// State that drives the network fetches: everything but the selection, so
/// selecting never refetches. Feed it through a `Memo`. The Networks group
/// is dropped too: it does not belong on this page nor in host links.
pub fn fetch_state(st: &ViewState) -> ViewState {
    ViewState {
        selected: None,
        group: None,
        paths: crate::state::DEFAULT_PATHS,
        flows: crate::state::FlowFilters::default(),
        port_src: false,
        port_detail: None,
        ..st.clone()
    }
}

/// Percent-encodes a path segment (everything but unreserved characters, so
/// `fe80::1` becomes `fe80%3A%3A1`). The host route must decode it.
pub fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Transport filter chips: `(value sent as `proto`, label)`.
pub const PROTOS: [(&str, &str); 3] = [("TCP", "TCP"), ("UDP", "UDP"), ("ICMP", "ICMP")];

/// Overrides node ranks with the top-talkers list so the green nodes of the
/// graph and the ranked rows of the side panel always agree. When the list
/// is empty (not loaded, or no data) the server's ranks are kept.
pub fn apply_top_ranks(g: &GraphResponse, top: &[TopTalker]) -> GraphResponse {
    if top.is_empty() {
        return g.clone();
    }
    let mut out = g.clone();
    for n in &mut out.nodes {
        n.rank = top.iter().find(|t| t.ip == n.id).map(|t| t.rank);
    }
    out
}

/// localStorage key of the saved positions: dataset, range and filters, but
/// never the sliding absolute window (it changes every refresh).
pub fn cache_key(st: &ViewState) -> String {
    let range = match &st.range {
        RangeSel::Last(d) => d.key().to_string(),
        RangeSel::Custom { from, to } => format!("{}..{}", from.timestamp(), to.timestamp()),
    };
    format!(
        "graphe|{}|{}|{}|{}",
        st.dataset,
        range,
        st.proto.as_deref().unwrap_or(""),
        st.port.map(|p| p.to_string()).unwrap_or_default()
    )
}

/// Human period: `1 h` or `01/12/2026 08:00 – 02/12/2026 09:30`.
pub fn period_label(r: &RangeSel) -> String {
    match r {
        RangeSel::Last(d) => d.label().to_string(),
        RangeSel::Custom { from, to } => {
            format!("{} – {}", fmt_time_local(*from), fmt_time_local(*to))
        }
    }
}

pub fn eyebrow(r: &RangeSel) -> String {
    format!("Top talkers · {}", period_label(r))
}

/// Router path of a host page, keeping dataset, range and filters (not the
/// selection).
pub fn host_path(ip: &str, st: &ViewState) -> String {
    let q = fetch_state(st).to_query();
    let ip = encode_segment(ip);
    if q.is_empty() {
        format!("/hotes/{ip}")
    } else {
        format!("/hotes/{ip}?{q}")
    }
}

/// Chip click: selecting the active protocol clears the filter.
pub fn toggle_proto(current: Option<&str>, clicked: &str) -> Option<String> {
    (!current.is_some_and(|c| c.eq_ignore_ascii_case(clicked))).then(|| clicked.to_string())
}

/// What a click in the canvas means.
#[derive(Clone, Debug, PartialEq)]
pub enum Pick {
    Host(String),
    Edge(String),
    /// Folded "Autres" node or anything without a host page.
    Other(String),
}

pub fn classify_pick(id: &str) -> Pick {
    if id.contains(EDGE_SEP) {
        Pick::Edge(id.to_string())
    } else if id.parse::<IpAddr>().is_ok() {
        Pick::Host(id.to_string())
    } else {
        Pick::Other(id.to_string())
    }
}

/// Total volume shown in a top-talker row.
pub fn talker_bytes(t: &TopTalker) -> String {
    fmt_bytes(t.bytes_out.saturating_add(t.bytes_in))
}

/// Ids of hosts with alerts.
pub fn alerted_ids(g: &GraphResponse) -> HashSet<String> {
    g.nodes
        .iter()
        .filter(|n| n.alerted)
        .map(|n| n.id.clone())
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct NodeDetail {
    pub id: String,
    pub label: String,
    pub bytes: String,
    pub rank: Option<u32>,
    /// Green ramp step 0..=3 for ranks 1..=10.
    pub step: Option<u8>,
    pub alerted: bool,
    pub internal: bool,
    /// False for folded "Autres" nodes: no host page.
    pub is_host: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EdgeDetail {
    /// `src → dst`.
    pub title: String,
    pub services: String,
    pub bytes: String,
    pub flows: String,
}

impl EdgeDetail {
    /// One line: `tls, dns · 1,60 Go · 2 310 flux`.
    pub fn summary(&self) -> String {
        format!("{} · {} · {}", self.services, self.bytes, self.flows)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Detail {
    Node(NodeDetail),
    Edge(EdgeDetail),
}

fn node_detail(n: &GraphNode) -> NodeDetail {
    NodeDetail {
        id: n.id.clone(),
        label: n.label.clone(),
        bytes: fmt_bytes(n.bytes),
        rank: n.rank,
        step: rank_step(n.rank),
        alerted: n.alerted,
        internal: n.internal,
        is_host: matches!(classify_pick(&n.id), Pick::Host(_)),
    }
}

fn edge_detail(e: &GraphEdge) -> EdgeDetail {
    EdgeDetail {
        title: format!("{} → {}", e.src, e.dst),
        services: if e.services.is_empty() {
            "service non identifié".to_string()
        } else {
            e.services.join(", ")
        },
        bytes: fmt_bytes(e.bytes),
        flows: format!("{} flux", fmt_count(e.flows)),
    }
}

/// Detail of a node id or `src→dst` edge id.
pub fn detail_for(id: &str, g: &GraphResponse) -> Option<Detail> {
    if id.contains(EDGE_SEP) {
        g.edges
            .iter()
            .find(|e| edge_id(&e.src, &e.dst) == id)
            .map(|e| Detail::Edge(edge_detail(e)))
    } else {
        g.nodes
            .iter()
            .find(|n| n.id == id)
            .map(|n| Detail::Node(node_detail(n)))
    }
}

/// Fixture for the `/_ds` gallery (never in the release build).
#[cfg(any(test, feature = "dev-gallery"))]
pub fn fixture() -> (GraphResponse, Vec<TopTalker>) {
    let g = crate::canvas::model::demo_graph(80, 160, 7);
    let mut top: Vec<TopTalker> = g
        .nodes
        .iter()
        .filter_map(|n| {
            n.rank.map(|rank| TopTalker {
                ip: n.id.clone(),
                label: n.label.clone(),
                rank,
                bytes_out: n.bytes * 6 / 10,
                bytes_in: n.bytes - n.bytes * 6 / 10,
            })
        })
        .collect();
    top.sort_unstable_by_key(|t| t.rank);
    (g, top)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Dur, FlowFilters};
    use chrono::{TimeZone, Utc};

    fn node(id: &str, rank: Option<u32>, alerted: bool) -> GraphNode {
        GraphNode {
            id: id.into(),
            label: format!("{id} · hôte"),
            bytes: 1_847_000_000,
            rank,
            internal: true,
            alerted,
        }
    }

    fn tt(ip: &str, rank: u32) -> TopTalker {
        TopTalker {
            ip: ip.into(),
            label: ip.into(),
            rank,
            bytes_out: 1000,
            bytes_in: 24,
        }
    }

    #[test]
    fn top_list_overrides_node_ranks() {
        let g = GraphResponse {
            nodes: vec![
                node("a", Some(7), false),
                node("b", None, false),
                node("c", Some(1), false),
            ],
            edges: vec![],
            ..Default::default()
        };
        let r = apply_top_ranks(&g, &[tt("b", 1), tt("a", 2)]);
        let ranks: Vec<_> = r.nodes.iter().map(|n| n.rank).collect();
        assert_eq!(ranks, vec![Some(2), Some(1), None], "c is not in the list");
        assert_eq!(apply_top_ranks(&g, &[]), g, "empty list keeps server ranks");
    }

    #[test]
    fn fixture_ranks_and_colours_agree_with_panel() {
        let (g, top) = fixture();
        assert_eq!(top.len(), 10);
        assert_eq!(top[0].rank, 1);
        let r = apply_top_ranks(&g, &top);
        assert_eq!(r, g, "fixture is already consistent");
        let m = crate::canvas::model::GraphModel::from_response(&r);
        for t in &top {
            let n = &m.nodes[m.index[&t.ip]];
            assert_eq!(n.rank, Some(t.rank));
            assert_eq!(
                crate::canvas::model::fill_for(&r.nodes[m.index[&t.ip]]),
                crate::canvas::model::Fill::Top(rank_step(Some(t.rank)).unwrap())
            );
        }
        assert_eq!(m.nodes.iter().filter(|n| n.rank.is_some()).count(), 10);
    }

    #[test]
    fn cache_key_ignores_the_sliding_window() {
        let a = ViewState::default();
        let mut b = a.clone();
        b.proto = Some("TCP".into());
        assert_eq!(cache_key(&a), cache_key(&a.clone()));
        assert_ne!(cache_key(&a), cache_key(&b));
        let mut c = a.clone();
        c.range = RangeSel::Last(Dur::D7);
        assert_ne!(cache_key(&a), cache_key(&c));
        let mut d = a.clone();
        d.selected = Some("10.0.0.1".into());
        assert_eq!(cache_key(&a), cache_key(&d), "selection is not part of it");
    }

    #[test]
    fn eyebrow_relative_and_custom() {
        assert_eq!(eyebrow(&RangeSel::Last(Dur::H1)), "Top talkers · 1 h");
        assert_eq!(eyebrow(&RangeSel::Last(Dur::D7)), "Top talkers · 7 j");
        let from = Utc.with_ymd_and_hms(2026, 12, 1, 8, 0, 0).unwrap();
        let to = Utc.with_ymd_and_hms(2026, 12, 2, 9, 30, 0).unwrap();
        assert_eq!(
            period_label(&RangeSel::Custom { from, to }),
            "01/12/2026 08:00 – 02/12/2026 09:30"
        );
    }

    #[test]
    fn host_path_keeps_the_query_but_not_the_selection() {
        let st = ViewState::default();
        assert_eq!(host_path("10.0.0.1", &st), "/hotes/10.0.0.1");
        let from = Utc.with_ymd_and_hms(2026, 12, 1, 8, 0, 0).unwrap();
        let to = Utc.with_ymd_and_hms(2026, 12, 2, 9, 30, 0).unwrap();
        let st = ViewState {
            dataset: "rejeu-1".into(),
            range: RangeSel::Custom { from, to },
            proto: Some("UDP".into()),
            port: Some(53),
            selected: Some("10.0.0.1→10.0.0.2".into()),
            group: Some("192.168.1.0/24".into()),
            paths: 50,
            flows: FlowFilters::default(),
            port_src: true,
            port_detail: Some(("tcp".into(), 445)),
        };
        let p = host_path("fe80::1", &st);
        let (path, q) = p.split_once('?').unwrap();
        assert_eq!(path, "/hotes/fe80%3A%3A1");
        let back = ViewState::from_query(q);
        assert_eq!(back.dataset, "rejeu-1");
        assert_eq!(back.range, st.range);
        assert_eq!((back.proto.as_deref(), back.port), (Some("UDP"), Some(53)));
        assert_eq!(back.selected, None);
        assert!(!back.port_src && back.port_detail.is_none());
        assert_eq!(back.group, None, "the group stays on the Networks page");
        let rel = ViewState {
            range: RangeSel::Last(Dur::H24),
            ..ViewState::default()
        };
        assert_eq!(host_path("10.0.0.1", &rel), "/hotes/10.0.0.1?a=24h");
    }

    #[test]
    fn selection_does_not_change_the_fetch_state() {
        let a = ViewState::default();
        let mut b = a.clone();
        b.selected = Some("10.0.0.1→10.0.0.2".into());
        assert_eq!(fetch_state(&a), fetch_state(&b));
        let mut c = a.clone();
        c.paths = 50;
        assert_eq!(
            fetch_state(&a),
            fetch_state(&c),
            "n is the paths page's own"
        );
        b.proto = Some("TCP".into());
        assert_ne!(fetch_state(&a), fetch_state(&b));
        assert_eq!(encode_segment("10.0.0.1"), "10.0.0.1");
        assert_eq!(encode_segment("a/b"), "a%2Fb");
    }

    #[test]
    fn folded_nodes_are_not_hosts() {
        let mk = |id: &str, label: &str| GraphNode {
            id: id.into(),
            label: label.into(),
            bytes: 5,
            rank: None,
            internal: id.ends_with("internal"),
            alerted: false,
        };
        let g = GraphResponse {
            nodes: vec![
                mk("autres:internal", "Autres (internes)"),
                mk("autres:external", "Autres (externes)"),
                node("10.0.0.1", None, false),
            ],
            edges: vec![],
            ..Default::default()
        };
        for id in ["autres:internal", "autres:external"] {
            let Some(Detail::Node(n)) = detail_for(id, &g) else {
                panic!()
            };
            assert!(!n.is_host, "{id}");
        }
        let Some(Detail::Node(n)) = detail_for("autres:external", &g) else {
            panic!()
        };
        assert_eq!(n.label, "Autres (externes)");
        let Some(Detail::Node(h)) = detail_for("10.0.0.1", &g) else {
            panic!()
        };
        assert!(h.is_host);
    }

    #[test]
    fn proto_chip_toggles() {
        assert_eq!(toggle_proto(Some("tcp"), "TCP"), None, "case-insensitive");
        assert_eq!(toggle_proto(None, "TCP"), Some("TCP".into()));
        assert_eq!(toggle_proto(Some("TCP"), "UDP"), Some("UDP".into()));
        assert_eq!(toggle_proto(Some("UDP"), "UDP"), None);
    }

    #[test]
    fn picks_distinguish_hosts_edges_and_folded_nodes() {
        assert_eq!(classify_pick("10.0.0.1"), Pick::Host("10.0.0.1".into()));
        assert_eq!(classify_pick("fe80::1"), Pick::Host("fe80::1".into()));
        assert_eq!(
            classify_pick("10.0.0.1→fe80::1"),
            Pick::Edge("10.0.0.1→fe80::1".into())
        );
        assert_eq!(
            classify_pick("autres-externes"),
            Pick::Other("autres-externes".into())
        );
    }

    #[test]
    fn edge_and_node_details() {
        let g = GraphResponse {
            nodes: vec![
                node("10.0.1.10", Some(1), true),
                node("10.0.1.42", None, false),
            ],
            edges: vec![
                GraphEdge {
                    src: "10.0.1.42".into(),
                    dst: "10.0.1.10".into(),
                    bytes: 1_847_000_000,
                    flows: 2310,
                    services: vec!["smb".into(), "dns".into()],
                },
                GraphEdge {
                    src: "10.0.1.10".into(),
                    dst: "10.0.1.42".into(),
                    bytes: 10,
                    flows: 1,
                    services: vec![],
                },
            ],
            ..Default::default()
        };
        let Some(Detail::Edge(e)) = detail_for("10.0.1.42→10.0.1.10", &g) else {
            panic!("edge")
        };
        assert_eq!(e.title, "10.0.1.42 → 10.0.1.10");
        assert_eq!(e.summary(), "smb, dns · 1,72 Go · 2\u{202f}310 flux");
        let Some(Detail::Edge(r)) = detail_for("10.0.1.10→10.0.1.42", &g) else {
            panic!("reverse edge")
        };
        assert_eq!(r.services, "service non identifié");
        let Some(Detail::Node(n)) = detail_for("10.0.1.10", &g) else {
            panic!("node")
        };
        assert!(n.alerted);
        assert_eq!((n.rank, n.step), (Some(1), Some(0)));
        assert_eq!(n.bytes, "1,72 Go");
        assert_eq!(detail_for("nope", &g), None);
        assert_eq!(detail_for("a→b", &g), None);
        assert_eq!(alerted_ids(&g), HashSet::from(["10.0.1.10".to_string()]));
    }

    #[test]
    fn talker_row_volume_is_out_plus_in() {
        assert_eq!(talker_bytes(&tt("a", 1)), "1,00 Ko");
        let big = TopTalker {
            bytes_out: u64::MAX,
            bytes_in: 5,
            ..tt("a", 1)
        };
        assert!(talker_bytes(&big).ends_with("To"), "saturates, no panic");
    }
}
