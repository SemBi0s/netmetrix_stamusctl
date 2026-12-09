//! Pure view-model of the Flow paths dashboard: no web-sys, native tests.

use super::graphe_vm::{Pick, classify_pick, host_path};
use crate::i18n::{fmt_bytes, fmt_count, fmt_time_local};
use crate::state::ViewState;
use netmap_layout::sankey::{self, SLink, SankeyLayout};
use netmap_types::FlowPath;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

pub use super::graphe_vm::{TOP_LIMIT, eyebrow, fetch_state};

/// Column titles, in order.
pub const COLUMN_TITLES: [&str; 3] = ["SOURCE", "SERVICE", "DESTINATION"];
/// Gap between two nodes of a column (px).
pub const NODE_GAP: f32 = 8.0;
pub const NODE_W: f32 = 14.0;
/// Room for the column titles above the nodes.
pub const HEAD: f32 = 30.0;
const PAD_X: f32 = 12.0;
const PAD_BOTTOM: f32 = 12.0;
/// Average advance of a 12 px mono glyph.
const CHAR_PX: f32 = 7.4;

/// Text shown for a node id: folded nodes get their French name.
pub fn display_label(id: &str) -> &str {
    match id {
        "autres:internal" => "Autres (internes)",
        "autres:external" => "Autres (externes)",
        _ => id,
    }
}

/// `/paths?limit=<n>`.
pub fn paths_path(n: u32) -> String {
    format!("/paths?limit={n}")
}

/// Identity of a path in the URL (`sel`) and in the keyboard list.
pub fn path_id(p: &FlowPath) -> String {
    format!("{}|{}|{}", p.src, p.service, p.dst)
}

/// `FlowPath`s as the Sankey layout wants them: bytes are the value.
pub fn sankey_input(paths: &[FlowPath]) -> Vec<(String, String, String, f64)> {
    paths
        .iter()
        .map(|p| {
            (
                p.src.clone(),
                p.service.clone(),
                p.dst.clone(),
                p.bytes as f64,
            )
        })
        .collect()
}

/// Where one path sits in the layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathRef {
    /// Index in the `FlowPath` list.
    pub path: usize,
    /// Node index in each column.
    pub nodes: [usize; 3],
    /// Link indices: source → service, service → destination.
    pub links: [usize; 2],
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Model {
    pub layout: SankeyLayout,
    /// One entry per path the layout kept (zero-byte paths have none).
    pub refs: Vec<PathRef>,
}

/// Lays the paths out and maps each one to its nodes and its two links.
pub fn build_model(paths: &[FlowPath], height: f32) -> Model {
    let layout = sankey::layout(&sankey_input(paths), height, NODE_GAP);
    let index: [HashMap<&str, usize>; 3] = std::array::from_fn(|c| {
        layout.columns[c]
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.as_str(), i))
            .collect()
    });
    let links: HashMap<(u8, usize, usize), usize> = layout
        .links
        .iter()
        .enumerate()
        .map(|(i, l)| ((l.col, l.from, l.to), i))
        .collect();
    let refs = paths
        .iter()
        .enumerate()
        .filter_map(|(path, p)| {
            let s = *index[0].get(p.src.as_str())?;
            let m = *index[1].get(p.service.as_str())?;
            let d = *index[2].get(p.dst.as_str())?;
            Some(PathRef {
                path,
                nodes: [s, m, d],
                links: [*links.get(&(0, s, m))?, *links.get(&(1, m, d))?],
            })
        })
        .collect();
    Model { layout, refs }
}

/// What the pointer or the keyboard is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    /// A whole path, by index in the `FlowPath` list.
    Path(usize),
    /// A node: column and index.
    Node(u8, usize),
    /// A link, by index: every path through it.
    Link(usize),
}

/// Links and nodes to draw at full strength; everything else is dimmed.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Highlight {
    pub links: HashSet<usize>,
    pub nodes: HashSet<(u8, usize)>,
}

/// `None` when nothing is focused: nothing is dimmed.
pub fn highlight(m: &Model, focus: Option<Focus>) -> Option<Highlight> {
    let focus = focus?;
    let mut h = Highlight::default();
    for r in &m.refs {
        let hit = match focus {
            Focus::Path(i) => r.path == i,
            Focus::Node(c, i) => r.nodes.get(c as usize) == Some(&i),
            Focus::Link(l) => r.links.contains(&l),
        };
        if hit {
            h.links.extend(r.links);
            h.nodes.extend((0u8..).zip(r.nodes));
        }
    }
    Some(h)
}

/// Paths going through a link (indices in the `FlowPath` list).
pub fn link_paths(m: &Model, link: usize) -> Vec<usize> {
    m.refs
        .iter()
        .filter(|r| r.links.contains(&link))
        .map(|r| r.path)
        .collect()
}

/// The path a click on a link selects: only when it is the sole one.
pub fn link_click_target(m: &Model, link: usize) -> Option<usize> {
    match link_paths(m, link)[..] {
        [p] => Some(p),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LinkDetail {
    /// `src → service` or `service → dst`.
    pub title: String,
    pub bytes: String,
    pub flows: String,
    /// `3 chemins`.
    pub paths: String,
    /// Set when the link carries exactly one path.
    pub single: Option<usize>,
}

pub fn link_detail(m: &Model, paths: &[FlowPath], link: usize) -> Option<LinkDetail> {
    let l = m.layout.links.get(link)?;
    let ps = link_paths(m, link);
    let first = paths.get(*ps.first()?)?;
    let (a, b) = if l.col == 0 {
        (display_label(&first.src), first.service.as_str())
    } else {
        (first.service.as_str(), display_label(&first.dst))
    };
    let (bytes, flows) = ps
        .iter()
        .filter_map(|&i| paths.get(i))
        .fold((0u64, 0u64), |(b, f), p| {
            (b.saturating_add(p.bytes), f.saturating_add(p.flows))
        });
    Some(LinkDetail {
        title: format!("{a} → {b}"),
        bytes: fmt_bytes(bytes),
        flows: format!("{} flux", fmt_count(flows)),
        paths: format!("{} chemin{}", ps.len(), if ps.len() > 1 { "s" } else { "" }),
        single: (ps.len() == 1).then(|| ps[0]),
    })
}

/// Pixel geometry of the three columns for a given width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geom {
    pub width: f32,
    pub xs: [f32; 3],
}

pub fn geom(width: f32) -> Geom {
    let width = if width.is_finite() {
        width.max(0.0)
    } else {
        0.0
    };
    let right = (width - PAD_X - NODE_W).max(PAD_X + 1.0);
    Geom {
        width,
        xs: [PAD_X, (PAD_X + right) / 2.0, right],
    }
}

/// Height left for the nodes in a box `height` tall.
pub fn layout_height(height: f32) -> f32 {
    if height.is_finite() {
        (height - HEAD - PAD_BOTTOM).max(0.0)
    } else {
        0.0
    }
}

/// One decimal at most, none when it is zero; never `NaN` or `inf`.
fn num(out: &mut String, v: f32) {
    use std::fmt::Write;
    let v = if v.is_finite() {
        (v * 10.0).round() / 10.0
    } else {
        0.0
    };
    if v.fract() == 0.0 {
        let _ = write!(out, "{}", v as i64);
    } else {
        let _ = write!(out, "{v:.1}");
    }
}

/// SVG `d` of a link: a horizontal cubic from `(x0, y0)` to `(x1, y1)`.
pub fn link_d(x0: f32, y0: f32, x1: f32, y1: f32) -> String {
    let mx = (x0 + x1) / 2.0;
    let mut d = String::with_capacity(48);
    d.push('M');
    num(&mut d, x0);
    d.push(' ');
    num(&mut d, y0);
    d.push('C');
    for (x, y) in [(mx, y0), (mx, y1), (x1, y1)] {
        num(&mut d, x);
        d.push(' ');
        num(&mut d, y);
        d.push(' ');
    }
    d.pop();
    d
}

/// `(x0, y0, x1, y1)` of a link's centre line, in SVG pixels.
pub fn link_ends(g: &Geom, l: &SLink) -> (f32, f32, f32, f32) {
    let c = (l.col as usize).min(1);
    (
        g.xs[c] + NODE_W,
        l.y_from + HEAD,
        g.xs[c + 1],
        l.y_to + HEAD,
    )
}

/// Longest label of a column, in characters.
pub fn label_chars(g: &Geom) -> usize {
    // Half of a gap each: the service label and the destination label share
    // the second one.
    let gap = g.xs[1] - g.xs[0] - NODE_W;
    let room = if g.width <= 0.0 {
        0.0
    } else {
        gap / 2.0 - 18.0
    };
    (room.max(0.0) / CHAR_PX) as usize
}

/// Keeps `max` characters, the last one being `…` when something was cut.
pub fn truncate_label(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelMode {
    Hidden,
    Name,
    NameAndBytes,
}

/// How much text a node of this height can carry.
pub fn label_mode(h: f32) -> LabelMode {
    if h >= 26.0 {
        LabelMode::NameAndBytes
    } else if h >= 11.0 {
        LabelMode::Name
    } else {
        LabelMode::Hidden
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PathDetail {
    /// `src → service → dst`.
    pub title: String,
    pub bytes: String,
    pub flows: String,
    pub first: String,
    pub last: String,
}

pub fn path_detail(p: &FlowPath) -> PathDetail {
    PathDetail {
        title: format!(
            "{} → {} → {}",
            display_label(&p.src),
            p.service,
            display_label(&p.dst)
        ),
        bytes: fmt_bytes(p.bytes),
        flows: format!("{} flux", fmt_count(p.flows)),
        first: fmt_time_local(p.first),
        last: fmt_time_local(p.last),
    }
}

/// French accessible name of a path.
pub fn path_aria(p: &FlowPath) -> String {
    format!(
        "Chemin de {} vers {} par {} : {}, {} flux",
        display_label(&p.src),
        display_label(&p.dst),
        p.service,
        fmt_bytes(p.bytes),
        fmt_count(p.flows)
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct NodeDetail {
    pub id: String,
    pub column: &'static str,
    pub bytes: String,
    /// Paths going through the node.
    pub paths: usize,
    /// Router path of the host page, for source and destination hosts.
    pub host: Option<String>,
}

pub fn node_detail(m: &Model, st: &ViewState, col: u8, idx: usize) -> Option<NodeDetail> {
    let column = *["Source", "Service", "Destination"].get(col as usize)?;
    let n = m.layout.columns.get(col as usize)?.get(idx)?;
    Some(NodeDetail {
        id: display_label(&n.id).to_string(),
        column,
        bytes: fmt_bytes(n.value as u64),
        paths: m
            .refs
            .iter()
            .filter(|r| r.nodes[col as usize] == idx)
            .count(),
        host: node_target(col, &n.id, st),
    })
}

/// Index of the path whose id is `sel`.
pub fn selected_path(paths: &[FlowPath], sel: Option<&str>) -> Option<usize> {
    let sel = sel?;
    paths.iter().position(|p| path_id(p) == sel)
}

/// What Enter on a node does: only source and destination hosts open a page.
pub fn node_target(col: u8, id: &str, st: &ViewState) -> Option<String> {
    (col != 1 && matches!(classify_pick(id), Pick::Host(_))).then(|| host_path(id, st))
}

#[cfg(any(test, feature = "dev-gallery"))]
pub fn fixture() -> (Vec<FlowPath>, Vec<netmap_types::TopTalker>) {
    use chrono::{TimeZone, Utc};
    let t = |h, m| Utc.with_ymd_and_hms(2026, 12, 9, h, m, 0).unwrap();
    let rows: [(&str, &str, &str, u64, u64); 14] = [
        ("10.0.1.42", "SMB/445", "10.0.1.10", 1_717_986_918, 2310),
        (
            "10.0.1.10",
            "HTTPS/443",
            "autres:external",
            1_100_000_000,
            1840,
        ),
        (
            "10.0.1.42",
            "HTTPS/443",
            "autres:external",
            900_000_000,
            960,
        ),
        ("10.0.2.15", "HTTPS/443", "203.0.113.20", 640_000_000, 410),
        ("10.0.2.15", "DNS/53", "10.0.1.1", 90_000_000, 18_420),
        ("10.0.2.7", "DNS/53", "10.0.1.1", 60_000_000, 9100),
        ("10.0.2.7", "SSH/22", "10.0.1.10", 48_000_000, 12),
        ("10.0.3.4", "NTP/123", "autres:external", 2_000_000, 3600),
        (
            "autres:internal",
            "HTTPS/443",
            "10.0.1.10",
            420_000_000,
            7300,
        ),
        ("autres:external", "SMB/445", "10.0.1.10", 330_000_000, 55),
        (
            "2001:db8:85a3::8a2e:370:7334",
            "HTTPS/443",
            "10.0.1.10",
            150_000_000,
            120,
        ),
        ("10.0.1.10", "SYSLOG/514", "10.0.1.200", 25_000_000, 4400),
        ("10.0.2.15", "ICMP", "10.0.1.1", 1_000_000, 800),
        ("10.0.1.42", "DNS/53", "10.0.1.1", 30_000_000, 5200),
    ];
    let paths = rows
        .into_iter()
        .map(|(src, svc, dst, bytes, flows)| FlowPath {
            src: src.into(),
            service: svc.into(),
            dst: dst.into(),
            bytes,
            flows,
            first: t(9, 2),
            last: t(9, 58),
        })
        .collect();
    let top = [
        ("10.0.1.10", 4_200_000_000u64),
        ("10.0.1.42", 1_900_000_000),
        ("10.0.2.15", 700_000_000),
        ("10.0.1.1", 180_000_000),
        ("10.0.2.7", 108_000_000),
    ]
    .into_iter()
    .chain((0..5).map(|i| ("10.0.9.1", 10_000_000 - i * 1_000_000)))
    .enumerate()
    .map(|(i, (ip, b))| netmap_types::TopTalker {
        ip: if i < 5 {
            ip.into()
        } else {
            format!("10.0.9.{}", i + 1)
        },
        label: if i < 5 {
            ip.into()
        } else {
            format!("10.0.9.{}", i + 1)
        },
        rank: i as u32 + 1,
        bytes_out: b * 6 / 10,
        bytes_in: b - b * 6 / 10,
    })
    .collect();
    (paths, top)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn fp(src: &str, svc: &str, dst: &str, bytes: u64) -> FlowPath {
        FlowPath {
            src: src.into(),
            service: svc.into(),
            dst: dst.into(),
            bytes,
            flows: bytes / 1000,
            first: Utc.with_ymd_and_hms(2026, 12, 9, 9, 2, 0).unwrap(),
            last: Utc.with_ymd_and_hms(2026, 12, 9, 9, 58, 0).unwrap(),
        }
    }

    fn sample() -> Vec<FlowPath> {
        vec![
            fp("10.0.1.42", "SMB/445", "10.0.1.10", 1_600_000),
            fp("10.0.1.42", "HTTPS/443", "autres:external", 900_000),
            fp("10.0.2.15", "HTTPS/443", "autres:external", 300_000),
            fp("10.0.2.15", "DNS/53", "10.0.1.1", 100_000),
        ]
    }

    fn node_ids(m: &Model, col: usize) -> Vec<&str> {
        m.layout.columns[col]
            .iter()
            .map(|n| n.id.as_str())
            .collect()
    }

    #[test]
    fn input_uses_bytes_as_value_in_order() {
        let i = sankey_input(&sample());
        assert_eq!(i.len(), 4);
        assert_eq!(
            i[0],
            (
                "10.0.1.42".into(),
                "SMB/445".into(),
                "10.0.1.10".into(),
                1_600_000.0
            )
        );
        assert!(sankey_input(&[]).is_empty());
    }

    #[test]
    fn every_path_maps_to_its_nodes_and_two_links() {
        let paths = sample();
        let m = build_model(&paths, 400.0);
        assert_eq!(m.refs.len(), 4);
        for r in &m.refs {
            let p = &paths[r.path];
            assert_eq!(m.layout.columns[0][r.nodes[0]].id, p.src);
            assert_eq!(m.layout.columns[1][r.nodes[1]].id, p.service);
            assert_eq!(m.layout.columns[2][r.nodes[2]].id, p.dst);
            let (a, b) = (&m.layout.links[r.links[0]], &m.layout.links[r.links[1]]);
            assert_eq!((a.col, a.from, a.to), (0, r.nodes[0], r.nodes[1]));
            assert_eq!((b.col, b.from, b.to), (1, r.nodes[1], r.nodes[2]));
        }
    }

    #[test]
    fn paths_sharing_a_link_share_its_index() {
        let paths = sample();
        let m = build_model(&paths, 400.0);
        // 10.0.1.42 -> HTTPS and 10.0.2.15 -> HTTPS both end on the same
        // HTTPS -> autres:external link.
        assert_eq!(m.refs[1].links[1], m.refs[2].links[1]);
        assert_ne!(m.refs[0].links[0], m.refs[1].links[0]);
    }

    #[test]
    fn duplicates_merge_and_zero_byte_paths_are_unmapped() {
        let mut paths = sample();
        paths.push(fp("10.0.1.42", "SMB/445", "10.0.1.10", 400_000));
        paths.push(fp("10.0.9.9", "SSH/22", "10.0.9.8", 0));
        let m = build_model(&paths, 400.0);
        assert_eq!(m.refs.len(), 5, "the zero-byte path has no links");
        assert!(m.refs.iter().all(|r| r.path != 5));
        assert_eq!(m.refs[0].links, m.refs[4].links, "duplicates merge");
        assert!(!node_ids(&m, 0).contains(&"10.0.9.9"));
        assert!(build_model(&[], 400.0).refs.is_empty());
    }

    #[test]
    fn path_highlight_is_the_three_nodes_and_two_links() {
        let m = build_model(&sample(), 400.0);
        let r = &m.refs[1];
        let h = highlight(&m, Some(Focus::Path(1))).unwrap();
        assert_eq!(h.links, HashSet::from(r.links));
        assert_eq!(
            h.nodes,
            HashSet::from([(0, r.nodes[0]), (1, r.nodes[1]), (2, r.nodes[2])])
        );
    }

    #[test]
    fn node_highlight_covers_every_path_through_it() {
        let m = build_model(&sample(), 400.0);
        let https = m.layout.columns[1]
            .iter()
            .position(|n| n.id == "HTTPS/443")
            .unwrap();
        let h = highlight(&m, Some(Focus::Node(1, https))).unwrap();
        // paths 1 and 2 go through HTTPS; 0 and 3 do not.
        for (i, r) in m.refs.iter().enumerate() {
            let through = i == 1 || i == 2;
            assert_eq!(h.links.contains(&r.links[0]), through, "path {i}");
            assert_eq!(h.links.contains(&r.links[1]), through, "path {i}");
            assert_eq!(h.nodes.contains(&(1, r.nodes[1])), through, "path {i}");
        }
        assert!(h.nodes.contains(&(1, https)));
        // a destination node
        let ext = m.layout.columns[2]
            .iter()
            .position(|n| n.id == "autres:external")
            .unwrap();
        let h = highlight(&m, Some(Focus::Node(2, ext))).unwrap();
        assert_eq!(
            h.links.len(),
            3,
            "two source links and the shared service link"
        );
    }

    #[test]
    fn no_focus_dims_nothing_and_unknown_focus_is_empty() {
        let m = build_model(&sample(), 400.0);
        assert_eq!(highlight(&m, None), None);
        let h = highlight(&m, Some(Focus::Path(99))).unwrap();
        assert!(h.links.is_empty() && h.nodes.is_empty());
        let h = highlight(&m, Some(Focus::Node(1, 99))).unwrap();
        assert!(h.links.is_empty() && h.nodes.is_empty());
    }

    #[test]
    fn link_highlight_is_the_union_of_its_paths() {
        let m = build_model(&sample(), 400.0);
        // HTTPS -> external is shared by paths 1 and 2.
        let shared = m.refs[1].links[1];
        assert_eq!(link_paths(&m, shared), vec![1, 2]);
        let h = highlight(&m, Some(Focus::Link(shared))).unwrap();
        for i in [1, 2] {
            assert!(h.links.contains(&m.refs[i].links[0]));
            assert!(h.nodes.contains(&(0, m.refs[i].nodes[0])));
        }
        assert!(!h.links.contains(&m.refs[0].links[0]));
        assert!(!h.links.contains(&m.refs[3].links[1]));
        let h = highlight(&m, Some(Focus::Link(999))).unwrap();
        assert!(h.links.is_empty() && h.nodes.is_empty());
    }

    #[test]
    fn link_summary_totals_and_counts_paths() {
        let paths = sample();
        let m = build_model(&paths, 400.0);
        let d = link_detail(&m, &paths, m.refs[1].links[1]).unwrap();
        assert_eq!(d.title, "HTTPS/443 → Autres (externes)");
        assert_eq!(d.paths, "2 chemins");
        assert_eq!(d.bytes, fmt_bytes(1_200_000));
        assert_eq!(d.flows, "1\u{202f}200 flux");
        assert_eq!(d.single, None);
        let d = link_detail(&m, &paths, m.refs[1].links[0]).unwrap();
        assert_eq!(d.title, "10.0.1.42 → HTTPS/443");
        assert_eq!((d.paths.as_str(), d.single), ("1 chemin", Some(1)));
        assert!(link_detail(&m, &paths, 999).is_none());
    }

    #[test]
    fn click_selects_only_an_unshared_link() {
        let m = build_model(&sample(), 400.0);
        assert_eq!(link_click_target(&m, m.refs[1].links[1]), None, "shared");
        assert_eq!(link_click_target(&m, m.refs[2].links[0]), Some(2));
        assert_eq!(link_click_target(&m, m.refs[0].links[0]), Some(0));
        assert_eq!(link_click_target(&m, 999), None);
    }

    #[test]
    fn link_d_is_a_horizontal_cubic() {
        assert_eq!(
            link_d(54.0, 100.0, 340.0, 105.0),
            "M54 100C197 100 197 105 340 105"
        );
        assert_eq!(
            link_d(0.0, 10.5, 10.0, 10.5),
            "M0 10.5C5 10.5 5 10.5 10 10.5"
        );
        let d = link_d(1.234, 2.0, 3.0, 4.567);
        assert_eq!(d, "M1.2 2C2.1 2 2.1 4.6 3 4.6");
    }

    #[test]
    fn link_d_never_prints_non_finite_numbers() {
        let d = link_d(f32::NAN, 1.0, f32::INFINITY, 2.0);
        assert!(!d.contains("NaN") && !d.contains("inf"), "{d}");
    }

    #[test]
    fn geometry_places_three_ordered_columns_inside_the_width() {
        let g = geom(900.0);
        assert!(g.xs[0] < g.xs[1] && g.xs[1] < g.xs[2]);
        assert!(g.xs[0] >= 0.0 && g.xs[2] + NODE_W <= 900.0);
        let m = build_model(&sample(), layout_height(400.0));
        for l in &m.layout.links {
            let (x0, _, x1, _) = link_ends(&g, l);
            assert!(x1 > x0);
            assert_eq!(x0, g.xs[l.col as usize] + NODE_W);
            assert_eq!(x1, g.xs[l.col as usize + 1]);
        }
        let narrow = geom(0.0);
        assert!(narrow.xs.iter().all(|x| x.is_finite()));
    }

    #[test]
    fn nodes_fit_below_the_titles() {
        assert_eq!(layout_height(400.0), 400.0 - HEAD - 12.0);
        assert_eq!(layout_height(10.0), 0.0);
        let h = layout_height(400.0);
        let m = build_model(&sample(), h);
        for col in &m.layout.columns {
            for n in col {
                assert!(n.y0 >= 0.0 && n.y1 <= h + 0.01);
            }
        }
    }

    #[test]
    fn truncate_keeps_short_labels_and_cuts_long_ones_with_an_ellipsis() {
        assert_eq!(truncate_label("10.0.1.42", 20), "10.0.1.42");
        assert_eq!(truncate_label("10.0.1.42", 9), "10.0.1.42");
        assert_eq!(
            truncate_label("2001:db8:85a3::8a2e:370:7334", 12),
            "2001:db8:85…"
        );
        assert_eq!(truncate_label("abcdef", 1), "…");
        assert_eq!(truncate_label("abcdef", 0), "");
        assert_eq!(truncate_label("Données", 4), "Don…");
        assert_eq!(truncate_label("", 5), "");
    }

    #[test]
    fn label_budget_grows_with_width_and_is_never_negative() {
        assert!(label_chars(&geom(1200.0)) > label_chars(&geom(700.0)));
        assert_eq!(label_chars(&geom(0.0)), 0);
        assert!(
            label_chars(&geom(200.0)) <= 3,
            "narrow boxes get short labels"
        );
        assert_eq!(label_chars(&geom(f32::NAN)), 0);
        assert!(label_chars(&geom(900.0)) >= 20);
    }

    #[test]
    fn small_nodes_lose_their_text_first() {
        assert_eq!(label_mode(4.0), LabelMode::Hidden);
        assert_eq!(label_mode(14.0), LabelMode::Name);
        assert_eq!(label_mode(40.0), LabelMode::NameAndBytes);
        assert_eq!(label_mode(f32::NAN), LabelMode::Hidden);
    }

    #[test]
    fn detail_text_has_arrows_volume_flows_and_both_times() {
        let p = fp("10.0.1.42", "SMB/445", "10.0.1.10", 1_717_986_918);
        let d = path_detail(&p);
        assert_eq!(d.title, "10.0.1.42 → SMB/445 → 10.0.1.10");
        assert_eq!(d.bytes, "1,60 Go");
        assert_eq!(d.flows, "1\u{202f}717\u{202f}986 flux");
        assert_eq!(d.first, "09/12/2026 09:02");
        assert_eq!(d.last, "09/12/2026 09:58");
        let one = FlowPath { flows: 1, ..p };
        assert_eq!(path_detail(&one).flows, "1 flux");
    }

    #[test]
    fn aria_label_is_french_and_complete() {
        let p = fp("10.0.1.42", "SMB/445", "10.0.1.10", 1_717_986_918);
        assert_eq!(
            path_aria(&p),
            "Chemin de 10.0.1.42 vers 10.0.1.10 par SMB/445 : 1,60 Go, 1\u{202f}717\u{202f}986 flux"
        );
    }

    #[test]
    fn node_detail_counts_paths_and_links_hosts_only() {
        let m = build_model(&sample(), 400.0);
        let st = ViewState::default();
        let i = m.layout.columns[0]
            .iter()
            .position(|n| n.id == "10.0.1.42")
            .unwrap();
        let d = node_detail(&m, &st, 0, i).unwrap();
        assert_eq!(
            (d.id.as_str(), d.column, d.paths),
            ("10.0.1.42", "Source", 2)
        );
        assert_eq!(d.host.as_deref(), Some("/hotes/10.0.1.42"));
        let s = m.layout.columns[1]
            .iter()
            .position(|n| n.id == "HTTPS/443")
            .unwrap();
        let d = node_detail(&m, &st, 1, s).unwrap();
        assert_eq!((d.column, d.paths, d.host), ("Service", 2, None));
        let e = m.layout.columns[2]
            .iter()
            .position(|n| n.id == "autres:external")
            .unwrap();
        let d = node_detail(&m, &st, 2, e).unwrap();
        assert_eq!((d.column, d.host), ("Destination", None));
        assert!(node_detail(&m, &st, 2, 99).is_none());
        assert!(node_detail(&m, &st, 3, 0).is_none());
    }

    #[test]
    fn host_target_keeps_the_query_and_encodes_ipv6() {
        let st = ViewState {
            proto: Some("TCP".into()),
            paths: 50,
            selected: Some("a|b|c".into()),
            ..ViewState::default()
        };
        assert_eq!(
            node_target(0, "10.0.1.42", &st).as_deref(),
            Some("/hotes/10.0.1.42?proto=TCP")
        );
        assert_eq!(
            node_target(2, "fe80::1", &st).as_deref(),
            Some("/hotes/fe80%3A%3A1?proto=TCP")
        );
        assert_eq!(
            node_target(1, "10.0.1.42", &st),
            None,
            "services are never links"
        );
        assert_eq!(node_target(2, "autres:external", &st), None);
        assert_eq!(node_target(0, "autres:internal", &st), None);
        assert_eq!(node_target(1, "HTTPS/443", &st), None);
    }

    #[test]
    fn selection_is_found_by_id() {
        let paths = sample();
        let id = path_id(&paths[2]);
        assert_eq!(id, "10.0.2.15|HTTPS/443|autres:external");
        assert_eq!(selected_path(&paths, Some(&id)), Some(2));
        assert_eq!(selected_path(&paths, Some("10.0.0.1")), None);
        assert_eq!(selected_path(&paths, None), None);
    }

    #[test]
    fn selection_survives_the_url() {
        let paths = sample();
        let st = ViewState {
            selected: Some(path_id(&paths[1])),
            ..ViewState::default()
        };
        let back = ViewState::from_query(&st.to_query());
        assert_eq!(selected_path(&paths, back.selected.as_deref()), Some(1));
    }

    #[test]
    fn fixture_is_a_valid_full_page() {
        let (paths, top) = fixture();
        assert!(paths.len() >= 12);
        assert_eq!(top.len(), 10);
        let m = build_model(&paths, layout_height(520.0));
        assert_eq!(m.refs.len(), paths.len());
        assert!(
            paths
                .iter()
                .any(|p| p.src.starts_with("autres:") || p.dst.starts_with("autres:"))
        );
    }

    #[test]
    fn folded_nodes_get_their_french_label_everywhere() {
        assert_eq!(display_label("autres:internal"), "Autres (internes)");
        assert_eq!(display_label("autres:external"), "Autres (externes)");
        assert_eq!(display_label("10.0.1.42"), "10.0.1.42");
        assert_eq!(display_label("HTTPS/443"), "HTTPS/443");
        let p = fp("10.0.1.42", "HTTPS/443", "autres:external", 1000);
        assert_eq!(
            path_detail(&p).title,
            "10.0.1.42 → HTTPS/443 → Autres (externes)"
        );
        assert!(path_aria(&p).contains("vers Autres (externes) par"));
        let m = build_model(&[p], 100.0);
        let d = node_detail(&m, &ViewState::default(), 2, 0).unwrap();
        assert_eq!(d.id, "Autres (externes)");
    }

    #[test]
    fn query_path_carries_the_limit() {
        assert_eq!(paths_path(20), "/paths?limit=20");
        assert_eq!(paths_path(50), "/paths?limit=50");
    }
}
