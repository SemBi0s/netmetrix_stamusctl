//! Graph data prepared for layout and drawing: index maps, node sizes and
//! colour roles, edge widths and draw batches. Pure: no web-sys.

use netmap_types::{GraphEdge, GraphNode, GraphResponse};
use std::collections::HashMap;

/// Ranks drawn with the green ramp (top talkers).
pub const TOP_RANKS: u32 = 10;
/// Separator in edge ids (`src→dst`); never appears in an IP or host label.
pub const EDGE_SEP: char = '→';

/// Shown and total edge counts (French groups) when `/graph` capped the
/// edges: "2 500 liens affichés sur 20 096 (les plus volumineux)". Not
/// "les 2 500 plus volumineux": fold edges and each node's heaviest edge
/// are kept beyond the cap.
pub fn edges_note(g: &GraphResponse) -> Option<(String, String)> {
    g.edges_truncated.then(|| {
        (
            crate::i18n::fmt_count(g.edges.len() as u64),
            crate::i18n::fmt_count(g.edges_total),
        )
    })
}

/// Colour role of a node; mapped to CSS tokens by `palette`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Fill {
    Internal,
    External,
    /// Top talker, ramp step 0 (`nmx-green-700`) … 3 (`nmx-green-400`).
    Top(u8),
}

#[derive(Clone, Debug, PartialEq)]
pub struct NodeView {
    pub id: String,
    pub label: String,
    pub bytes: u64,
    /// Radius in CSS pixels at zoom 1×.
    pub radius: f32,
    pub fill: Fill,
    /// Rank label (`#1` … `#10`) for top talkers.
    pub rank: Option<u32>,
    pub alerted: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EdgeView {
    pub a: usize,
    pub b: usize,
    pub bytes: u64,
    /// Width in CSS pixels at zoom 1×.
    pub width: f32,
}

/// Edges sharing one (quantised) width, stroked as one canvas path.
#[derive(Clone, Debug, PartialEq)]
pub struct Batch {
    pub width: f32,
    pub edges: Vec<usize>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GraphModel {
    pub nodes: Vec<NodeView>,
    pub edges: Vec<EdgeView>,
    pub index: HashMap<String, usize>,
    /// Edge indices incident to each node.
    pub incident: Vec<Vec<usize>>,
    /// Edge batches by increasing width.
    pub batches: Vec<Batch>,
    pub max_radius: f32,
    /// Original edge (src, dst) ids, for hover/selection callbacks.
    pub edge_ids: Vec<String>,
}

/// `4 + 22 * sqrt(bytes / max)` CSS pixels.
pub fn node_radius(bytes: u64, max: u64) -> f32 {
    4.0 + 22.0 * ratio(bytes, max)
}

/// `sqrt(bytes / max)` clamped to `[0, 1]` (0 when `max` is 0).
fn ratio(bytes: u64, max: u64) -> f32 {
    if max == 0 {
        0.0
    } else {
        (bytes as f64 / max as f64).min(1.0).sqrt() as f32
    }
}

/// `0.5 + 7 * sqrt(bytes / max)` CSS pixels.
pub fn edge_width(bytes: u64, max: u64) -> f32 {
    0.5 + 7.0 * ratio(bytes, max)
}

/// Green ramp step for a top-10 rank: 1–3 → 0 (700), 4–5 → 1 (600),
/// 6–8 → 2 (500), 9–10 → 3 (400). `None` outside the top 10.
pub fn rank_step(rank: Option<u32>) -> Option<u8> {
    match rank {
        Some(r @ 1..=TOP_RANKS) => Some(((r - 1) * 4 / TOP_RANKS) as u8),
        _ => None,
    }
}

pub fn fill_for(node: &GraphNode) -> Fill {
    match rank_step(node.rank) {
        Some(step) => Fill::Top(step),
        None if node.internal => Fill::Internal,
        None => Fill::External,
    }
}

pub fn edge_id(src: &str, dst: &str) -> String {
    format!("{src}{EDGE_SEP}{dst}")
}

/// Inverse of [`edge_id`].
pub fn split_edge_id(id: &str) -> Option<(&str, &str)> {
    id.split_once(EDGE_SEP)
}

impl GraphModel {
    /// Builds the model. Duplicate node ids keep the first; edges whose
    /// endpoints are unknown, and self-loops, are dropped.
    pub fn from_response(g: &GraphResponse) -> GraphModel {
        let mut index = HashMap::with_capacity(g.nodes.len());
        let mut kept: Vec<&GraphNode> = Vec::with_capacity(g.nodes.len());
        for n in &g.nodes {
            if !index.contains_key(&n.id) {
                index.insert(n.id.clone(), kept.len());
                kept.push(n);
            }
        }
        let max_node = kept.iter().map(|n| n.bytes).max().unwrap_or(0);
        let nodes: Vec<NodeView> = kept
            .iter()
            .map(|n| NodeView {
                id: n.id.clone(),
                label: n.label.clone(),
                bytes: n.bytes,
                radius: node_radius(n.bytes, max_node),
                fill: fill_for(n),
                rank: n.rank.filter(|r| (1..=TOP_RANKS).contains(r)),
                alerted: n.alerted,
            })
            .collect();

        let valid: Vec<(&GraphEdge, usize, usize)> = g
            .edges
            .iter()
            .filter_map(|e| {
                let (a, b) = (*index.get(&e.src)?, *index.get(&e.dst)?);
                (a != b).then_some((e, a, b))
            })
            .collect();
        let max_edge = valid.iter().map(|v| v.0.bytes).max().unwrap_or(0);
        let mut incident = vec![Vec::new(); nodes.len()];
        let mut edges = Vec::with_capacity(valid.len());
        let mut edge_ids = Vec::with_capacity(valid.len());
        // Widths quantised to 0.5 px: at most 15 strokes per frame.
        let mut by_key: std::collections::BTreeMap<u32, Vec<usize>> = Default::default();
        for (k, (e, a, b)) in valid.into_iter().enumerate() {
            let width = edge_width(e.bytes, max_edge);
            incident[a].push(k);
            incident[b].push(k);
            by_key
                .entry((width * 2.0).round() as u32)
                .or_default()
                .push(k);
            edges.push(EdgeView {
                a,
                b,
                bytes: e.bytes,
                width,
            });
            edge_ids.push(edge_id(&e.src, &e.dst));
        }
        let batches = by_key
            .into_iter()
            .map(|(key, edges)| Batch {
                width: key as f32 / 2.0,
                edges,
            })
            .collect();
        let max_radius = nodes.iter().map(|n| n.radius).fold(0.0, f32::max);
        GraphModel {
            nodes,
            edges,
            index,
            incident,
            batches,
            max_radius,
            edge_ids,
        }
    }

    /// Layout input: `(id, weight)` per node.
    pub fn layout_nodes(&self) -> Vec<(String, f32)> {
        self.nodes
            .iter()
            .map(|n| (n.id.clone(), n.bytes as f32))
            .collect()
    }

    /// Layout input: `(a, b, weight)` per kept edge.
    pub fn layout_edges(&self) -> Vec<(usize, usize, f32)> {
        self.edges
            .iter()
            .map(|e| (e.a, e.b, e.bytes as f32))
            .collect()
    }
}

/// Seeded synthetic graph for the `/_ds` gallery: `n` hosts, about `m`
/// edges with hubs (preferential attachment), heavy-tailed volumes, the
/// top 10 ranked and about 2 % alerted.
#[cfg(any(test, feature = "dev-gallery"))]
pub fn demo_graph(n: usize, m: usize, seed: u64) -> GraphResponse {
    use std::collections::HashSet;

    let mut state = seed;
    let mut next = move || {
        // splitmix64
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let mut unit = move || (next() >> 11) as f64 / (1u64 << 53) as f64;

    // Spanning tree first (every host connected), then extra links; both
    // favour low indices so a few hubs emerge.
    let mut seen = HashSet::new();
    let mut links: Vec<(usize, usize)> = Vec::with_capacity(m);
    let pick_older = |i: usize, unit: &mut dyn FnMut() -> f64| -> usize {
        ((i as f64) * unit().powi(2)) as usize
    };
    for i in 1..n {
        let j = pick_older(i, &mut unit);
        seen.insert((j, i));
        links.push((j, i));
    }
    let max_links = n * n.saturating_sub(1) / 2;
    while links.len() < m.min(max_links) {
        let i = 1 + (unit() * (n - 1) as f64) as usize;
        let j = pick_older(i, &mut unit);
        if seen.insert((j, i)) {
            links.push((j, i));
        }
    }

    let services = ["tls", "dns", "http", "smb", "ssh", "ntp"];
    let mut bytes = vec![0u64; n];
    let edges: Vec<GraphEdge> = links
        .iter()
        .map(|&(a, b)| {
            // Pareto-like volumes: most links small, a few huge.
            let v = (2_000.0 / (unit() + 1e-6).powf(1.3)) as u64;
            bytes[a] += v;
            bytes[b] += v;
            (a, b, v)
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|(a, b, v)| GraphEdge {
            src: demo_id(a),
            dst: demo_id(b),
            bytes: v,
            flows: 1 + v / 50_000,
            services: vec![services[(a + b) % services.len()].to_string()],
        })
        .collect();

    let mut order: Vec<usize> = (0..n).collect();
    order.sort_unstable_by(|&a, &b| bytes[b].cmp(&bytes[a]).then(a.cmp(&b)));
    let mut rank = vec![None; n];
    for (r, &i) in order.iter().take(TOP_RANKS as usize).enumerate() {
        rank[i] = Some(r as u32 + 1);
    }
    let nodes = (0..n)
        .map(|i| {
            let id = demo_id(i);
            GraphNode {
                label: if i % 5 == 0 {
                    format!("{id} · hote-{i}")
                } else {
                    id.clone()
                },
                id,
                bytes: bytes[i],
                rank: rank[i],
                internal: i % 7 != 3,
                alerted: unit() < 0.02,
            }
        })
        .collect();
    GraphResponse {
        nodes,
        edges,
        ..Default::default()
    }
}

#[cfg(any(test, feature = "dev-gallery"))]
fn demo_id(i: usize) -> String {
    let k = i + 1;
    if i % 7 == 3 {
        format!("198.51.{}.{}", (k >> 8) & 0xFF, k & 0xFF)
    } else {
        format!("10.{}.{}.{}", (k >> 16) & 0xFF, (k >> 8) & 0xFF, k & 0xFF)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, bytes: u64, rank: Option<u32>, internal: bool, alerted: bool) -> GraphNode {
        GraphNode {
            id: id.into(),
            label: format!("{id} · hôte"),
            bytes,
            rank,
            internal,
            alerted,
        }
    }

    fn edge(src: &str, dst: &str, bytes: u64) -> GraphEdge {
        GraphEdge {
            src: src.into(),
            dst: dst.into(),
            bytes,
            flows: 1,
            services: vec![],
        }
    }

    #[test]
    fn sizes_follow_sqrt_of_volume() {
        assert_eq!(node_radius(100, 100), 26.0);
        assert_eq!(node_radius(0, 100), 4.0);
        assert!((node_radius(25, 100) - 15.0).abs() < 1e-6);
        assert_eq!(node_radius(5, 0), 4.0, "max 0 is safe");
        assert_eq!(edge_width(400, 400), 7.5);
        assert_eq!(edge_width(0, 400), 0.5);
        assert!((edge_width(100, 400) - 4.0).abs() < 1e-6);
        assert_eq!(edge_width(1, 0), 0.5);
        assert_eq!(node_radius(200, 100), 26.0, "clamped");
    }

    #[test]
    fn rank_steps_cover_the_green_ramp() {
        let steps: Vec<Option<u8>> = (1..=11).map(|r| rank_step(Some(r))).collect();
        assert_eq!(
            steps,
            vec![
                Some(0),
                Some(0),
                Some(0),
                Some(1),
                Some(1),
                Some(2),
                Some(2),
                Some(2),
                Some(3),
                Some(3),
                None
            ]
        );
        assert_eq!(rank_step(Some(0)), None);
        assert_eq!(rank_step(None), None);
    }

    #[test]
    fn fill_roles() {
        assert_eq!(fill_for(&node("a", 1, None, true, false)), Fill::Internal);
        assert_eq!(fill_for(&node("a", 1, None, false, true)), Fill::External);
        assert_eq!(fill_for(&node("a", 1, Some(4), false, false)), Fill::Top(1));
        assert_eq!(
            fill_for(&node("a", 1, Some(12), true, false)),
            Fill::Internal
        );
    }

    #[test]
    fn truncation_note_only_when_capped() {
        let mut g = GraphResponse {
            edges: (0..3).map(|i| edge("a", &format!("n{i}"), 1)).collect(),
            ..Default::default()
        };
        g.edges_total = 3;
        assert_eq!(edges_note(&g), None);
        g.edges_total = 20_096;
        g.edges_truncated = true;
        assert_eq!(
            edges_note(&g),
            Some(("3".to_string(), "20\u{202f}096".to_string()))
        );
    }

    #[test]
    fn edge_ids_roundtrip_with_ipv6() {
        let id = edge_id("fe80::1", "10.0.0.1");
        assert_eq!(split_edge_id(&id), Some(("fe80::1", "10.0.0.1")));
        assert_eq!(split_edge_id("nope"), None);
    }

    #[test]
    fn model_indexes_and_drops_bad_edges() {
        let g = GraphResponse {
            nodes: vec![
                node("a", 100, Some(1), true, true),
                node("b", 25, None, false, false),
                node("a", 1, None, false, false),
                node("c", 0, None, true, false),
            ],
            edges: vec![
                edge("a", "b", 400),
                edge("a", "zz", 5),
                edge("c", "c", 5),
                edge("b", "c", 100),
            ],
            ..Default::default()
        };
        let m = GraphModel::from_response(&g);
        assert_eq!(m.nodes.len(), 3);
        assert_eq!(m.index["c"], 2);
        assert_eq!(m.nodes[0].fill, Fill::Top(0));
        assert_eq!(m.nodes[0].rank, Some(1));
        assert!(m.nodes[0].alerted);
        assert_eq!(m.nodes[0].radius, 26.0);
        assert_eq!(m.max_radius, 26.0);
        assert_eq!(m.edges.len(), 2);
        assert_eq!((m.edges[0].a, m.edges[0].b), (0, 1));
        assert_eq!(m.edges[0].width, 7.5);
        assert_eq!(m.edge_ids, vec!["a→b".to_string(), "b→c".to_string()]);
        assert_eq!(m.incident[1], vec![0, 1]);
        assert_eq!(m.incident[0], vec![0]);

        let ln = m.layout_nodes();
        assert_eq!(
            ln,
            vec![("a".into(), 100.0), ("b".into(), 25.0), ("c".into(), 0.0)]
        );
        assert_eq!(m.layout_edges(), vec![(0, 1, 400.0), (1, 2, 100.0)]);
    }

    #[test]
    fn batches_group_by_width_and_cover_every_edge() {
        let g = demo_graph(300, 600, 3);
        let m = GraphModel::from_response(&g);
        let mut all: Vec<usize> = m.batches.iter().flat_map(|b| b.edges.clone()).collect();
        all.sort();
        assert_eq!(all, (0..m.edges.len()).collect::<Vec<_>>());
        assert!(
            m.batches.len() <= 16,
            "few strokes per frame ({})",
            m.batches.len()
        );
        assert!(m.batches.windows(2).all(|w| w[0].width < w[1].width));
        for b in &m.batches {
            for &e in &b.edges {
                assert!((m.edges[e].width - b.width).abs() <= 0.25 + 1e-6);
            }
        }
    }

    #[test]
    fn demo_graph_shape() {
        let g = demo_graph(2000, 4000, 42);
        assert_eq!(g.nodes.len(), 2000);
        assert!((3800..=4200).contains(&g.edges.len()), "{}", g.edges.len());
        assert_eq!(g, demo_graph(2000, 4000, 42), "seeded");
        assert_ne!(g, demo_graph(2000, 4000, 43));
        let ranked: Vec<u32> = g.nodes.iter().filter_map(|n| n.rank).collect();
        assert_eq!(ranked.len(), 10);
        let alerted = g.nodes.iter().filter(|n| n.alerted).count();
        assert!((10..=80).contains(&alerted), "{alerted}");
        assert!(g.nodes.iter().any(|n| !n.internal));
        let m = GraphModel::from_response(&g);
        assert_eq!(
            m.edges.len(),
            g.edges.len(),
            "no dangling or duplicate edges"
        );
        // Rank 1 is the biggest talker.
        let top = g.nodes.iter().find(|n| n.rank == Some(1)).unwrap();
        assert_eq!(top.bytes, g.nodes.iter().map(|n| n.bytes).max().unwrap());
    }
}
