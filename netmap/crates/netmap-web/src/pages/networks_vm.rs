//! Pure view-model of the Networks dashboard: no web-sys, native tests.

use super::graphe_vm::encode_segment;
use crate::canvas::model::{EDGE_SEP, edge_id, split_edge_id};
use crate::canvas::networks_geom::{box_label, hosts_text, layout_overview};
use crate::i18n::{fmt_bytes, fmt_count};
use crate::state::ViewState;
use netmap_types::{GraphNode, GroupEdge, NetGroup};
use std::cmp::Reverse;
use std::collections::HashMap;

#[cfg(any(test, feature = "dev-gallery"))]
use netmap_types::{NetworksResponse, TopTalker};

pub use super::graphe_vm::{TOP_LIMIT, eyebrow, fetch_state};

/// Rows of "Couples de réseaux".
pub const PAIRS_LIMIT: usize = 8;
/// Hosts listed (as keyboard links) in drill-down; the rest is counted.
pub const HOST_LIST_MAX: usize = 100;
/// Read-only "group by" label (grouping comes from `NETMAP_NETWORKS` and the
/// /24 rule for other internal IPv4).
pub const GROUP_BY_LABEL: &str = "Regroupement : /24";

/// `/networks` or `/networks?group=<id>`; ids hold `/` and `:`, so the id is
/// percent-encoded.
pub fn networks_path(group: Option<&str>) -> String {
    match group {
        None => "/networks".to_string(),
        Some(g) => format!("/networks?group={}", encode_segment(g)),
    }
}

/// localStorage key of host positions inside a box: per dataset and group
/// (not per range, so the map keeps its shape when the period changes).
pub fn cache_key(dataset: &str, group: &str) -> String {
    format!("reseaux|{dataset}|{group}")
}

/// [`cache_key`] of the current view: the range, filters and selection are
/// deliberately not part of it.
pub fn state_cache_key(st: &ViewState, group: &str) -> String {
    cache_key(&st.dataset, group)
}

/// What Escape does on the canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EscapeAction {
    ClearSelection,
    /// Back to the overview.
    UpLevel,
    Nothing,
}

pub fn escape_action(has_selection: bool, in_group: bool) -> EscapeAction {
    if has_selection {
        EscapeAction::ClearSelection
    } else if in_group {
        EscapeAction::UpLevel
    } else {
        EscapeAction::Nothing
    }
}

/// Short name of a group: its name, else its CIDR, else its id.
pub fn short_name(g: &NetGroup) -> String {
    let name = g.name.trim();
    if !name.is_empty() {
        name.to_string()
    } else {
        g.cidr.clone().unwrap_or_else(|| g.id.clone())
    }
}

fn name_of(id: &str, groups: &[NetGroup]) -> String {
    groups
        .iter()
        .find(|g| g.id == id)
        .map(short_name)
        .unwrap_or_else(|| id.to_string())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Crumb {
    pub label: String,
    /// `None`: current page (not a link). `Some(None)`: back to the
    /// overview. `Some(Some(id))`: another group.
    pub to: Option<Option<String>>,
}

/// `Réseaux` in the overview, `Réseaux › <groupe>` in drill-down.
pub fn breadcrumb(group: Option<&str>, groups: &[NetGroup]) -> Vec<Crumb> {
    match group {
        None => vec![Crumb {
            label: "Réseaux".into(),
            to: None,
        }],
        Some(id) => vec![
            Crumb {
                label: "Réseaux".into(),
                to: Some(None),
            },
            Crumb {
                label: name_of(id, groups),
                to: None,
            },
        ],
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    /// Group ids, ordered by name.
    pub a: String,
    pub b: String,
    /// `A ↔ B`.
    pub title: String,
    /// Id of the heavier direction (`src→dst`): what selecting the pair
    /// highlights on the canvas.
    pub focus: String,
    pub bytes: u64,
    pub flows: u64,
    pub volume: String,
}

/// "Couples de réseaux": both directions of a pair summed, intra-group
/// traffic left out, biggest first (ties by title).
pub fn top_pairs(groups: &[NetGroup], edges: &[GroupEdge], limit: usize) -> Vec<Pair> {
    // (bytes, flows, heaviest direction as (bytes, link id)).
    type Acc = (u64, u64, (u64, String));
    let mut acc: HashMap<(String, String), Acc> = HashMap::new();
    for e in edges.iter().filter(|e| e.src != e.dst) {
        let (na, nb) = (name_of(&e.src, groups), name_of(&e.dst, groups));
        let key = if (&na, &e.src) <= (&nb, &e.dst) {
            (e.src.clone(), e.dst.clone())
        } else {
            (e.dst.clone(), e.src.clone())
        };
        let v = acc.entry(key).or_default();
        v.0 = v.0.saturating_add(e.bytes);
        v.1 = v.1.saturating_add(e.flows);
        let id = link_id(e);
        if (Reverse(e.bytes), &id) < (Reverse(v.2.0), &v.2.1) || v.2.1.is_empty() {
            v.2 = (e.bytes, id);
        }
    }
    let mut pairs: Vec<Pair> = acc
        .into_iter()
        .map(|((a, b), (bytes, flows, (_, focus)))| Pair {
            title: format!("{} ↔ {}", name_of(&a, groups), name_of(&b, groups)),
            volume: fmt_bytes(bytes),
            focus,
            a,
            b,
            bytes,
            flows,
        })
        .collect();
    pairs.sort_unstable_by(|x, y| (Reverse(x.bytes), &x.title).cmp(&(Reverse(y.bytes), &y.title)));
    pairs.truncate(limit);
    pairs
}

#[derive(Clone, Debug, PartialEq)]
pub struct GroupDetail {
    pub title: String,
    pub cidr: Option<String>,
    pub hosts: String,
    pub bytes: String,
    pub internal: bool,
}

pub fn group_detail(id: &str, groups: &[NetGroup]) -> Option<GroupDetail> {
    groups.iter().find(|g| g.id == id).map(|g| GroupDetail {
        title: short_name(g),
        cidr: g.cidr.clone(),
        hosts: hosts_text(g.host_count),
        bytes: fmt_bytes(g.bytes),
        internal: g.internal,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct LinkDetail {
    pub title: String,
    pub bytes: String,
    pub flows: String,
}

/// Detail of an inter-group link by its `src→dst` id.
pub fn link_detail(id: &str, groups: &[NetGroup], edges: &[GroupEdge]) -> Option<LinkDetail> {
    let (src, dst) = split_edge_id(id)?;
    let e = edges.iter().find(|e| e.src == src && e.dst == dst)?;
    Some(LinkDetail {
        title: format!("{} → {}", name_of(src, groups), name_of(dst, groups)),
        bytes: fmt_bytes(e.bytes),
        flows: format!("{} flux", fmt_count(e.flows)),
    })
}

/// Id of the link `src → dst`, as the canvas reports it.
pub fn link_id(e: &GroupEdge) -> String {
    edge_id(&e.src, &e.dst)
}

/// True for an id built by [`link_id`] (or a host-link id).
pub fn is_link_id(id: &str) -> bool {
    id.contains(EDGE_SEP)
}

#[derive(Clone, Debug, PartialEq)]
pub struct GroupRow {
    pub id: String,
    pub label: String,
    pub volume: String,
}

/// Groups in layout order (internal by bytes, then Internet): the keyboard
/// path into the overview.
pub fn group_rows(groups: &[NetGroup]) -> Vec<GroupRow> {
    layout_overview(groups)
        .into_iter()
        .filter_map(|b| groups.iter().find(|g| g.id == b.id))
        .map(|g| GroupRow {
            id: g.id.clone(),
            label: box_label(g),
            volume: fmt_bytes(g.bytes),
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct HostRow {
    pub id: String,
    pub label: String,
    pub bytes: u64,
    pub volume: String,
    pub rank: Option<u32>,
    pub alerted: bool,
}

/// Hosts of a group by bytes desc (ties by id), at most `max`; also returns
/// how many were left out.
pub fn host_rows(hosts: &[GraphNode], max: usize) -> (Vec<HostRow>, usize) {
    let mut v: Vec<&GraphNode> = hosts.iter().collect();
    v.sort_unstable_by(|a, b| (Reverse(a.bytes), &a.id).cmp(&(Reverse(b.bytes), &b.id)));
    let hidden = v.len().saturating_sub(max);
    v.truncate(max);
    let rows = v
        .into_iter()
        .map(|h| HostRow {
            id: h.id.clone(),
            label: h.label.clone(),
            bytes: h.bytes,
            volume: fmt_bytes(h.bytes),
            rank: h.rank,
            alerted: h.alerted,
        })
        .collect();
    (rows, hidden)
}

/// Router path of the Networks page for `group` (overview when `None`),
/// keeping dataset, range and filters but not the selection.
pub fn networks_href(st: &ViewState, group: Option<&str>) -> String {
    let q = ViewState {
        selected: None,
        group: group.map(str::to_string),
        ..st.clone()
    }
    .to_query();
    if q.is_empty() {
        "/reseaux".to_string()
    } else {
        format!("/reseaux?{q}")
    }
}

/// Whether the current URL state may drill into `g` (defensive: ignores an
/// empty id).
pub fn drilled(st: &ViewState) -> Option<&str> {
    st.group.as_deref().filter(|g| !g.is_empty())
}

#[cfg(any(test, feature = "dev-gallery"))]
#[derive(Clone, Debug, PartialEq)]
pub struct Fixture {
    pub overview: NetworksResponse,
    pub top: Vec<TopTalker>,
}

/// Fixture for the `/_ds` gallery and the tests (never in the release build).
#[cfg(any(test, feature = "dev-gallery"))]
pub fn fixture() -> Fixture {
    let grp = |id: &str, name: &str, cidr: Option<&str>, internal, host_count, bytes| NetGroup {
        id: id.into(),
        name: name.into(),
        cidr: cidr.map(Into::into),
        internal,
        host_count,
        bytes,
    };
    let edge = |src: &str, dst: &str, bytes, flows| GroupEdge {
        src: src.into(),
        dst: dst.into(),
        bytes,
        flows,
    };
    let overview = NetworksResponse {
        groups: vec![
            grp(
                "Postes",
                "Postes",
                Some("10.0.2.0/24"),
                true,
                80,
                5_000_000_000,
            ),
            grp("internet", "Internet", None, false, 300, 7_000_000_000),
            grp(
                "Serveurs",
                "Serveurs",
                Some("10.0.1.0/24"),
                true,
                40,
                9_000_000_000,
            ),
            grp(
                "192.168.1.0/24",
                "192.168.1.0/24",
                Some("192.168.1.0/24"),
                true,
                12,
                800_000_000,
            ),
            grp(
                "2001:db8::/64",
                "2001:db8::/64",
                Some("2001:db8::/64"),
                true,
                3,
                40_000_000,
            ),
        ],
        edges: vec![
            edge("Postes", "Serveurs", 6_000_000_000, 4_000),
            edge("Serveurs", "Postes", 2_500_000_000, 900),
            edge("Postes", "internet", 3_000_000_000, 7_000),
            edge("internet", "Postes", 1_000_000_000, 2_000),
            edge("Serveurs", "internet", 500_000_000, 300),
            edge("192.168.1.0/24", "internet", 200_000_000, 150),
            edge("192.168.1.0/24", "Serveurs", 100_000_000, 80),
            edge("Serveurs", "Serveurs", 4_000_000_000, 1_000),
        ],
        hosts: vec![],
        host_edges: vec![],
    };
    let top = fixture_drill("Serveurs")
        .hosts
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
        .collect::<Vec<_>>();
    let mut top = top;
    top.sort_unstable_by_key(|t| t.rank);
    Fixture { overview, top }
}

/// Answer of `/networks?group=<id>` for the fixture: a seeded synthetic
/// group of 24 hosts.
#[cfg(any(test, feature = "dev-gallery"))]
pub fn fixture_drill(group: &str) -> NetworksResponse {
    let seed = group.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    let g = crate::canvas::model::demo_graph(24, 40, seed);
    NetworksResponse {
        groups: vec![],
        edges: vec![],
        hosts: g.nodes,
        host_edges: g.edges,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Dur, RangeSel, ViewState};

    #[test]
    fn group_ids_are_percent_encoded_in_the_api_path() {
        assert_eq!(networks_path(None), "/networks");
        assert_eq!(
            networks_path(Some("192.168.1.0/24")),
            "/networks?group=192.168.1.0%2F24"
        );
        assert_eq!(
            networks_path(Some("2001:db8::/64")),
            "/networks?group=2001%3Adb8%3A%3A%2F64"
        );
        assert_eq!(networks_path(Some("internet")), "/networks?group=internet");
        assert_eq!(
            networks_path(Some("Réseau & Co")),
            "/networks?group=R%C3%A9seau%20%26%20Co"
        );
    }

    #[test]
    fn fetch_state_ignores_selection_and_group() {
        let a = ViewState::default();
        let b = ViewState {
            selected: Some("a→b".into()),
            group: Some("Serveurs".into()),
            ..a.clone()
        };
        assert_eq!(fetch_state(&a), fetch_state(&b));
        let c = ViewState {
            proto: Some("TCP".into()),
            ..b
        };
        assert_ne!(fetch_state(&a), fetch_state(&c));
    }

    #[test]
    fn host_positions_are_cached_per_dataset_and_group_only() {
        assert_eq!(cache_key("live", "Serveurs"), cache_key("live", "Serveurs"));
        assert_ne!(cache_key("live", "Serveurs"), cache_key("live", "Postes"));
        assert_ne!(
            cache_key("live", "Serveurs"),
            cache_key("rejeu", "Serveurs")
        );
        assert!(cache_key("live", "10.0.1.0/24").starts_with("reseaux|"));
        let a = ViewState::default();
        let b = ViewState {
            range: RangeSel::Last(Dur::D7),
            proto: Some("TCP".into()),
            port: Some(443),
            selected: Some("a→b".into()),
            group: Some("Serveurs".into()),
            ..a.clone()
        };
        assert_eq!(
            state_cache_key(&a, "Serveurs"),
            state_cache_key(&b, "Serveurs")
        );
        let other_ds = ViewState {
            dataset: "rejeu".into(),
            ..a.clone()
        };
        assert_ne!(
            state_cache_key(&a, "Serveurs"),
            state_cache_key(&other_ds, "Serveurs")
        );
        assert_ne!(
            state_cache_key(&a, "Serveurs"),
            state_cache_key(&a, "Postes")
        );
    }

    #[test]
    fn breadcrumb_state() {
        let r = fixture().overview;
        let home = breadcrumb(None, &r.groups);
        assert_eq!(
            home,
            vec![Crumb {
                label: "Réseaux".into(),
                to: None
            }]
        );
        let drill = breadcrumb(Some("Serveurs"), &r.groups);
        assert_eq!(drill.len(), 2);
        assert_eq!(drill[0].label, "Réseaux");
        assert_eq!(drill[0].to, Some(None), "back to the overview");
        assert_eq!(drill[1].label, "Serveurs");
        assert_eq!(drill[1].to, None, "current page is not a link");
        // Unnamed subnet shows its CIDR, unknown id shows the id.
        assert_eq!(
            breadcrumb(Some("192.168.1.0/24"), &r.groups)[1].label,
            "192.168.1.0/24"
        );
        assert_eq!(breadcrumb(Some("???"), &r.groups)[1].label, "???");
        assert_eq!(breadcrumb(Some("internet"), &r.groups)[1].label, "Internet");
    }

    #[test]
    fn network_pairs_ranking() {
        let r = fixture().overview;
        let pairs = top_pairs(&r.groups, &r.edges, 3);
        assert_eq!(pairs.len(), 3);
        // Both directions of a pair are summed.
        let first = &pairs[0];
        assert_eq!(first.title, "Postes ↔ Serveurs");
        assert_eq!(first.bytes, 6_000_000_000 + 2_500_000_000);
        assert_eq!(first.flows, 4_000 + 900);
        assert_eq!(first.volume, "7,92 Go");
        assert!(pairs.windows(2).all(|w| w[0].bytes >= w[1].bytes));
        assert!(pairs.iter().all(|p| p.a != p.b), "no self pairs");
        // Titles are order-independent and ties are broken by title.
        let mut rev = r.edges.clone();
        rev.reverse();
        assert_eq!(top_pairs(&r.groups, &rev, 3), pairs);
        assert!(top_pairs(&r.groups, &[], 5).is_empty());
        assert_eq!(top_pairs(&r.groups, &r.edges, 0).len(), 0);
    }

    #[test]
    fn dominant_direction_is_the_pair_focus_link() {
        let r = fixture().overview;
        let pairs = top_pairs(&r.groups, &r.edges, 8);
        let p = pairs
            .iter()
            .find(|p| p.title == "Postes ↔ Serveurs")
            .unwrap();
        assert_eq!(p.focus, "Postes→Serveurs", "6 Go one way, 2,5 Go the other");
        let q = pairs
            .iter()
            .find(|p| p.title == "Internet ↔ Postes")
            .unwrap();
        assert_eq!(q.focus, "Postes→internet");
    }

    #[test]
    fn hrefs_keep_the_view_and_replace_the_group() {
        let st = ViewState {
            proto: Some("TCP".into()),
            selected: Some("a→b".into()),
            group: Some("internet".into()),
            range: RangeSel::Last(Dur::H24),
            ..ViewState::default()
        };
        assert_eq!(networks_href(&st, None), "/reseaux?a=24h&proto=TCP");
        assert_eq!(
            networks_href(&st, Some("192.168.1.0/24")),
            "/reseaux?a=24h&proto=TCP&g=192.168.1.0%2F24"
        );
        assert_eq!(networks_href(&ViewState::default(), None), "/reseaux");
        let back =
            ViewState::from_query(networks_href(&st, Some("x y")).split_once('?').unwrap().1);
        assert_eq!(back.group.as_deref(), Some("x y"));
        assert_eq!(back.selected, None);
    }

    #[test]
    fn escape_goes_up_one_level() {
        assert_eq!(escape_action(true, true), EscapeAction::ClearSelection);
        assert_eq!(escape_action(true, false), EscapeAction::ClearSelection);
        assert_eq!(escape_action(false, true), EscapeAction::UpLevel);
        assert_eq!(escape_action(false, false), EscapeAction::Nothing);
    }

    #[test]
    fn group_and_link_details() {
        let r = fixture().overview;
        let d = group_detail("Serveurs", &r.groups).unwrap();
        assert_eq!(d.title, "Serveurs");
        assert_eq!(d.cidr.as_deref(), Some("10.0.1.0/24"));
        assert_eq!(d.hosts, "40 hôtes");
        assert_eq!(d.bytes, "8,38 Go");
        assert!(d.internal);
        let i = group_detail("internet", &r.groups).unwrap();
        assert_eq!(i.cidr, None);
        assert!(!i.internal);
        assert_eq!(group_detail("nope", &r.groups), None);

        let l = link_detail("Serveurs→Postes", &r.groups, &r.edges).unwrap();
        assert_eq!(l.title, "Serveurs → Postes");
        assert_eq!(l.bytes, "2,33 Go");
        assert_eq!(l.flows, "900 flux");
        assert_eq!(link_detail("Postes→Nope", &r.groups, &r.edges), None);
    }

    #[test]
    fn group_rows_follow_the_layout_order() {
        let r = fixture().overview;
        let rows = group_rows(&r.groups);
        assert_eq!(rows.first().unwrap().id, "Serveurs");
        assert_eq!(rows.last().unwrap().id, "internet");
        assert_eq!(rows[0].label, "Serveurs · 10.0.1.0/24 (40 hôtes)");
        assert_eq!(rows[0].volume, "8,38 Go");
        let ids: Vec<_> = crate::canvas::networks_geom::layout_overview(&r.groups)
            .into_iter()
            .map(|b| b.id)
            .collect();
        assert_eq!(rows.iter().map(|r| r.id.clone()).collect::<Vec<_>>(), ids);
    }

    #[test]
    fn host_rows_sorted_and_capped() {
        let d = fixture_drill("Serveurs");
        let (rows, hidden) = host_rows(&d.hosts, 5);
        assert_eq!(rows.len(), 5);
        assert_eq!(hidden, d.hosts.len() - 5);
        assert!(rows.windows(2).all(|w| w[0].bytes >= w[1].bytes));
        let (all, none) = host_rows(&d.hosts, 1000);
        assert_eq!((all.len(), none), (d.hosts.len(), 0));
    }

    #[test]
    fn fixture_is_valid_and_deterministic() {
        let a = fixture();
        assert_eq!(a, fixture());
        assert!(
            a.overview
                .groups
                .iter()
                .any(|g| !g.internal && g.id == "internet")
        );
        assert!(
            a.overview
                .groups
                .iter()
                .any(|g| g.cidr.as_deref() == Some(&g.name))
        );
        assert!(!a.overview.groups.is_empty() && a.overview.hosts.is_empty());
        let d = fixture_drill("Serveurs");
        assert_eq!(d, fixture_drill("Serveurs"));
        assert!(!d.hosts.is_empty() && !d.host_edges.is_empty());
        assert!(d.groups.is_empty());
        assert_eq!(a.top.len(), 10);
        let _: &NetworksResponse = &d;
        let _: Option<&NetGroup> = a.overview.groups.first();
    }
}
