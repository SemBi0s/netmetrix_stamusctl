//! What the Networks canvas draws and what a pointer hits: built from the
//! API answer, in world units. Pure: no web-sys, native tests.

use super::hit::dist_to_segment;
use super::model::{EDGE_SEP, Fill, edge_id, edge_width, fill_for, node_radius};
use super::networks_geom::{
    DRILL_H, DRILL_W, Rect, box_label, curve_control, dist_to_curve, fit_into, inner_rect,
    layout_overview, link_ends, link_width, quad_at,
};
use super::view::Bounds;
use crate::i18n::fmt_bytes;
use netmap_types::{GraphEdge, GraphNode, NetGroup, NetworksResponse};
use std::collections::HashMap;

/// Hosts are drawn a bit smaller than in the Graph: they share one box.
const HOST_RADIUS_SCALE: f32 = 0.7;
/// Room kept around the biggest host when fitting positions into the box.
const HOST_FIT_PAD: f64 = 30.0;

/// What the pointer is on. Ids: a group id, a `src→dst` link id (group or
/// host ids), a host IP.
#[derive(Clone, Debug, PartialEq)]
pub enum NetPick {
    Box(String),
    Link(String),
    Host(String),
    HostLink(String),
}

impl NetPick {
    pub fn id(&self) -> &str {
        match self {
            NetPick::Box(s) | NetPick::Link(s) | NetPick::Host(s) | NetPick::HostLink(s) => s,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BoxItem {
    pub id: String,
    pub label: String,
    /// Mono line under the label: group volume.
    pub volume: String,
    pub rect: Rect,
    pub internal: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LinkItem {
    /// `src→dst` group ids.
    pub id: String,
    pub src: String,
    pub dst: String,
    pub p0: (f64, f64),
    pub c: (f64, f64),
    pub p1: (f64, f64),
    /// CSS pixels at zoom 1x.
    pub width: f64,
    /// Mono label: `5,59 Go`.
    pub volume: String,
    /// Where the label sits: the point of the curve closest to its middle
    /// that is not hidden under a box.
    pub label_pos: (f64, f64),
}

impl LinkItem {
    pub fn mid(&self) -> (f64, f64) {
        quad_at(self.p0, self.c, self.p1, 0.5)
    }
}

/// Point of the curve nearest to `t = 0.5` outside every rect (the middle
/// itself when none is free).
fn free_label_pos(p0: (f64, f64), c: (f64, f64), p1: (f64, f64), rects: &[&Rect]) -> (f64, f64) {
    for step in 0..=8 {
        let off = f64::from(step) * 0.05;
        for t in [0.5 - off, 0.5 + off] {
            let q = quad_at(p0, c, p1, t);
            if !rects.iter().any(|r| r.contains(q)) {
                return q;
            }
        }
    }
    quad_at(p0, c, p1, 0.5)
}

#[derive(Clone, Debug, PartialEq)]
pub struct HostItem {
    pub id: String,
    pub label: String,
    pub pos: (f64, f64),
    /// CSS pixels at zoom 1x.
    pub radius: f32,
    pub fill: Fill,
    pub rank: Option<u32>,
    pub alerted: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HostLinkItem {
    pub id: String,
    /// Indices into `Scene::hosts`.
    pub a: usize,
    pub b: usize,
    pub width: f32,
}

impl HostLinkItem {
    pub fn mid(&self, hosts: &[HostItem]) -> (f64, f64) {
        let (a, b) = (hosts[self.a].pos, hosts[self.b].pos);
        ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scene {
    /// Drill-down: one open box with its hosts.
    pub drill: bool,
    pub boxes: Vec<BoxItem>,
    pub links: Vec<LinkItem>,
    pub hosts: Vec<HostItem>,
    pub host_links: Vec<HostLinkItem>,
}

/// Nodes `(id, weight)` and edges `(a, b, weight)` of a force layout.
pub type LayoutInput = (Vec<(String, f32)>, Vec<(usize, usize, f32)>);

/// `(id, weight)` and `(a, b, weight)` for the force layout of a group's
/// hosts. Self-loops and edges to unknown hosts are dropped.
pub fn host_layout_input(hosts: &[GraphNode], edges: &[GraphEdge]) -> LayoutInput {
    let nodes = hosts
        .iter()
        .map(|h| (h.id.clone(), h.bytes as f32))
        .collect();
    (
        nodes,
        host_edge_indices(hosts, edges)
            .into_iter()
            .map(|(a, b, e)| (a, b, e.bytes as f32))
            .collect(),
    )
}

fn host_edge_indices<'a>(
    hosts: &[GraphNode],
    edges: &'a [GraphEdge],
) -> Vec<(usize, usize, &'a GraphEdge)> {
    let mut index: HashMap<&str, usize> = HashMap::new();
    for (i, h) in hosts.iter().enumerate() {
        index.entry(h.id.as_str()).or_insert(i);
    }
    edges
        .iter()
        .filter_map(|e| {
            let (a, b) = (*index.get(e.src.as_str())?, *index.get(e.dst.as_str())?);
            (a != b).then_some((a, b, e))
        })
        .collect()
}

impl Scene {
    /// Group boxes in the deterministic grid and the curves between them.
    pub fn overview(r: &NetworksResponse) -> Scene {
        let placed = layout_overview(&r.groups);
        let boxes: Vec<BoxItem> = placed
            .iter()
            .filter_map(|p| {
                let g = r.groups.iter().find(|g| g.id == p.id)?;
                Some(BoxItem {
                    id: g.id.clone(),
                    label: box_label(g),
                    volume: fmt_bytes(g.bytes),
                    rect: p.rect,
                    internal: g.internal,
                })
            })
            .collect();
        let rect_of: HashMap<&str, &Rect> =
            boxes.iter().map(|b| (b.id.as_str(), &b.rect)).collect();
        let drawn: Vec<_> = r
            .edges
            .iter()
            .filter(|e| {
                e.src != e.dst
                    && rect_of.contains_key(e.src.as_str())
                    && rect_of.contains_key(e.dst.as_str())
            })
            .collect();
        let max = drawn.iter().map(|e| e.bytes).max().unwrap_or(0);
        let all_rects: Vec<&Rect> = boxes.iter().map(|b| &b.rect).collect();
        let links = drawn
            .into_iter()
            .map(|e| {
                let (p0, p1) = link_ends(rect_of[e.src.as_str()], rect_of[e.dst.as_str()]);
                let c = curve_control(p0, p1);
                LinkItem {
                    label_pos: free_label_pos(p0, c, p1, &all_rects),
                    id: edge_id(&e.src, &e.dst),
                    src: e.src.clone(),
                    dst: e.dst.clone(),
                    p0,
                    c,
                    p1,
                    width: link_width(e.bytes, max),
                    volume: fmt_bytes(e.bytes),
                }
            })
            .collect();
        Scene {
            drill: false,
            boxes,
            links,
            hosts: vec![],
            host_links: vec![],
        }
    }

    /// One open box with the hosts of `group`; `raw` are force-layout
    /// coordinates in the order of `r.hosts`, scaled into the box here.
    pub fn drill(
        group: &str,
        groups: &[NetGroup],
        r: &NetworksResponse,
        raw: &[(f32, f32)],
    ) -> Scene {
        let rect = Rect {
            x: 0.0,
            y: 0.0,
            w: DRILL_W,
            h: DRILL_H,
        };
        let known = groups.iter().find(|g| g.id == group);
        let b = BoxItem {
            id: group.to_string(),
            label: known.map(box_label).unwrap_or_else(|| group.to_string()),
            volume: known.map(|g| fmt_bytes(g.bytes)).unwrap_or_default(),
            rect,
            internal: known.is_none_or(|g| g.internal),
        };
        let inner = inner_rect(&rect);
        let pos = if raw.len() == r.hosts.len() {
            fit_into(raw, &inner, HOST_FIT_PAD)
        } else {
            vec![inner.center(); r.hosts.len()]
        };
        let max = r.hosts.iter().map(|h| h.bytes).max().unwrap_or(0);
        let hosts: Vec<HostItem> = r
            .hosts
            .iter()
            .zip(pos)
            .map(|(h, pos)| HostItem {
                id: h.id.clone(),
                label: h.label.clone(),
                pos,
                radius: node_radius(h.bytes, max) * HOST_RADIUS_SCALE,
                fill: fill_for(h),
                rank: h.rank,
                alerted: h.alerted,
            })
            .collect();
        let edges = host_edge_indices(&r.hosts, &r.host_edges);
        let emax = edges.iter().map(|e| e.2.bytes).max().unwrap_or(0);
        let host_links = edges
            .into_iter()
            .map(|(a, b, e)| HostLinkItem {
                id: edge_id(&e.src, &e.dst),
                a,
                b,
                width: edge_width(e.bytes, emax),
            })
            .collect();
        Scene {
            drill: true,
            boxes: vec![b],
            links: vec![],
            hosts,
            host_links,
        }
    }

    /// World bounds of everything drawn; `None` when empty.
    pub fn bounds(&self) -> Option<Bounds> {
        let mut pts: Vec<(f64, f64)> = Vec::new();
        for b in &self.boxes {
            pts.push((b.rect.x, b.rect.y));
            pts.push((b.rect.x + b.rect.w, b.rect.y + b.rect.h));
        }
        pts.extend(self.links.iter().map(|l| l.label_pos));
        let first = *pts.first()?;
        let init = Bounds {
            x0: first.0,
            y0: first.1,
            x1: first.0,
            y1: first.1,
        };
        Some(pts.into_iter().fold(init, |b, p| Bounds {
            x0: b.x0.min(p.0),
            y0: b.y0.min(p.1),
            x1: b.x1.max(p.0),
            y1: b.y1.max(p.1),
        }))
    }

    /// What is under world point `p`. `k` is world units per CSS pixel of
    /// drawn size (sizes are given in CSS pixels), `tol` the extra reach in
    /// world units. Hosts win over links, links over boxes. In drill-down
    /// the box background is not clickable.
    pub fn hit(&self, p: (f64, f64), k: f64, tol: f64) -> Option<NetPick> {
        let d2 = |a: (f64, f64)| (a.0 - p.0).powi(2) + (a.1 - p.1).powi(2);
        // Later hosts are drawn on top.
        if let Some(h) = self
            .hosts
            .iter()
            .rev()
            .find(|h| d2(h.pos).sqrt() <= f64::from(h.radius) * k + tol)
        {
            return Some(NetPick::Host(h.id.clone()));
        }
        // Boxes are opaque and drawn over the links: a curve that crosses
        // another box is hidden there, so inside a box the box wins.
        let in_box = !self.drill && self.boxes.iter().any(|b| b.rect.contains(p));
        let near_link = self
            .links
            .iter()
            .filter(|_| !in_box)
            .map(|l| (dist_to_curve(l.p0, l.c, l.p1, p) - l.width * k / 2.0, l))
            .filter(|(d, _)| *d <= tol)
            .min_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((_, l)) = near_link {
            return Some(NetPick::Link(l.id.clone()));
        }
        let near_host_link = self
            .host_links
            .iter()
            .map(|l| {
                let (a, b) = (self.hosts[l.a].pos, self.hosts[l.b].pos);
                let d = f64::from(dist_to_segment(
                    (p.0 as f32, p.1 as f32),
                    (a.0 as f32, a.1 as f32),
                    (b.0 as f32, b.1 as f32),
                ));
                (d - f64::from(l.width) * k / 2.0, l)
            })
            .filter(|(d, _)| *d <= tol)
            .min_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((_, l)) = near_host_link {
            return Some(NetPick::HostLink(l.id.clone()));
        }
        if !self.drill {
            return self
                .boxes
                .iter()
                .find(|b| b.rect.contains(p))
                .map(|b| NetPick::Box(b.id.clone()));
        }
        None
    }
}

/// True for ids of links (`src→dst`).
pub fn is_link(id: &str) -> bool {
    id.contains(EDGE_SEP)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::networks_geom::{BOX_H, BOX_W, DRILL_H, DRILL_W, inner_rect};
    use crate::pages::networks_vm::{fixture, fixture_drill};

    fn overview() -> (Scene, NetworksResponse) {
        let r = fixture().overview;
        (Scene::overview(&r), r)
    }

    fn drill() -> (Scene, NetworksResponse) {
        let r = fixture().overview;
        let d = fixture_drill("Serveurs");
        let (nodes, edges) = host_layout_input(&d.hosts, &d.host_edges);
        let raw =
            crate::canvas::networks_geom::layout_hosts(&nodes, &edges, 3, &Default::default());
        (Scene::drill("Serveurs", &r.groups, &d, &raw), d)
    }

    #[test]
    fn overview_has_one_box_per_group_and_skips_intra_group_links() {
        let (s, r) = overview();
        assert!(!s.drill);
        assert_eq!(s.boxes.len(), r.groups.len());
        // 8 edges, one of them Serveurs -> Serveurs.
        assert_eq!(s.links.len(), r.edges.len() - 1);
        assert!(s.links.iter().all(|l| l.src != l.dst));
        assert!(s.hosts.is_empty());
        let b = s.boxes.iter().find(|b| b.id == "Serveurs").unwrap();
        assert_eq!(b.label, "Serveurs · 10.0.1.0/24 (40 hôtes)");
        assert_eq!((b.rect.w, b.rect.h), (BOX_W, BOX_H));
        assert!(b.internal);
    }

    #[test]
    fn links_end_on_box_borders_and_width_follows_bytes() {
        let (s, _) = overview();
        let l = s.links.iter().find(|l| l.id == "Postes→Serveurs").unwrap();
        let (a, b) = (
            s.boxes.iter().find(|b| b.id == "Postes").unwrap(),
            s.boxes.iter().find(|b| b.id == "Serveurs").unwrap(),
        );
        let on_border = |r: &Rect, p: (f64, f64)| {
            let inside = p.0 > r.x + 1e-6
                && p.0 < r.x + r.w - 1e-6
                && p.1 > r.y + 1e-6
                && p.1 < r.y + r.h - 1e-6;
            !inside
                && r.x - 1e-6 <= p.0
                && p.0 <= r.x + r.w + 1e-6
                && r.y - 1e-6 <= p.1
                && p.1 <= r.y + r.h + 1e-6
        };
        assert!(on_border(&a.rect, l.p0), "{:?}", l.p0);
        assert!(on_border(&b.rect, l.p1), "{:?}", l.p1);
        assert_eq!(l.volume, "5,59 Go");
        let widest = s
            .links
            .iter()
            .max_by(|x, y| x.width.total_cmp(&y.width))
            .unwrap();
        assert_eq!(widest.id, "Postes→Serveurs");
        let thinnest = s
            .links
            .iter()
            .min_by(|x, y| x.width.total_cmp(&y.width))
            .unwrap();
        assert_eq!(thinnest.id, "192.168.1.0/24→Serveurs");
        // The two directions of a pair do not overlap.
        let back = s.links.iter().find(|l| l.id == "Serveurs→Postes").unwrap();
        assert!(back.mid().1 != l.mid().1 || back.mid().0 != l.mid().0);
    }

    #[test]
    fn overview_hits() {
        let (s, _) = overview();
        let b = s.boxes.iter().find(|b| b.id == "Postes").unwrap();
        assert_eq!(
            s.hit(b.rect.center(), 1.0, 3.0),
            Some(NetPick::Box("Postes".into()))
        );
        let l = s.links.iter().find(|l| l.id == "Postes→internet").unwrap();
        assert_eq!(
            s.hit(l.mid(), 1.0, 3.0),
            Some(NetPick::Link("Postes→internet".into()))
        );
        assert_eq!(s.hit((-5_000.0, -5_000.0), 1.0, 3.0), None);
        // Just outside every box and link.
        let bd = s.bounds().unwrap();
        assert_eq!(s.hit((bd.x1 + 100.0, bd.y1 + 100.0), 1.0, 3.0), None);
    }

    #[test]
    fn bounds_cover_everything() {
        let (s, _) = overview();
        let bd = s.bounds().unwrap();
        for b in &s.boxes {
            assert!(b.rect.x >= bd.x0 && b.rect.x + b.rect.w <= bd.x1);
            assert!(b.rect.y >= bd.y0 && b.rect.y + b.rect.h <= bd.y1);
        }
        assert!(
            Scene::overview(&NetworksResponse {
                groups: vec![],
                edges: vec![],
                hosts: vec![],
                host_edges: vec![]
            })
            .bounds()
            .is_none()
        );
    }

    #[test]
    fn drill_lays_hosts_inside_the_box() {
        let (s, d) = drill();
        assert!(s.drill);
        assert_eq!(s.boxes.len(), 1);
        let b = &s.boxes[0];
        assert_eq!(b.id, "Serveurs");
        assert_eq!((b.rect.w, b.rect.h), (DRILL_W, DRILL_H));
        assert_eq!(s.hosts.len(), d.hosts.len());
        let inner = inner_rect(&b.rect);
        for h in &s.hosts {
            assert!(
                inner.contains(h.pos),
                "{} at {:?} not in {:?}",
                h.id,
                h.pos,
                inner
            );
        }
        assert!(s.links.is_empty());
        assert_eq!(s.host_links.len(), d.host_edges.len());
    }

    #[test]
    fn drill_keeps_ranks_alerts_and_colours() {
        let (s, d) = drill();
        for (item, node) in s.hosts.iter().zip(&d.hosts) {
            assert_eq!(item.id, node.id);
            assert_eq!(item.rank, node.rank);
            assert_eq!(item.alerted, node.alerted);
            assert_eq!(item.fill, crate::canvas::model::fill_for(node));
        }
        assert!(s.hosts.iter().any(|h| matches!(h.fill, Fill::Top(_))));
        let max = s.hosts.iter().map(|h| h.radius).fold(0.0, f32::max);
        let top = s.hosts.iter().find(|h| h.radius == max).unwrap();
        assert!(top.radius > s.hosts.iter().map(|h| h.radius).fold(f32::MAX, f32::min));
    }

    #[test]
    fn drill_hits_hosts_but_not_the_box_background() {
        let (s, _) = drill();
        let h = &s.hosts[0];
        assert_eq!(s.hit(h.pos, 1.0, 3.0), Some(NetPick::Host(h.id.clone())));
        // Box corner: nothing clickable there.
        let r = &s.boxes[0].rect;
        assert_eq!(s.hit((r.x + 2.0, r.y + 2.0), 1.0, 3.0), None);
        // A host link, away from every host.
        let hl = s
            .host_links
            .iter()
            .find(|l| {
                let m = l.mid(&s.hosts);
                s.hosts
                    .iter()
                    .all(|h| ((h.pos.0 - m.0).powi(2) + (h.pos.1 - m.1).powi(2)).sqrt() > 40.0)
            })
            .expect("a link away from hosts");
        let m = hl.mid(&s.hosts);
        assert_eq!(s.hit(m, 1.0, 3.0), Some(NetPick::HostLink(hl.id.clone())));
    }

    #[test]
    fn dangling_host_edges_are_dropped() {
        let d = NetworksResponse {
            groups: vec![],
            edges: vec![],
            hosts: vec![node("10.0.0.1"), node("10.0.0.2")],
            host_edges: vec![
                edge("10.0.0.1", "10.0.0.2"),
                edge("10.0.0.1", "10.9.9.9"),
                edge("10.0.0.2", "10.0.0.2"),
            ],
        };
        let (nodes, edges) = host_layout_input(&d.hosts, &d.host_edges);
        assert_eq!(nodes.len(), 2);
        assert_eq!(edges.len(), 1);
        let s = Scene::drill("x", &[], &d, &[(0.0, 0.0), (10.0, 5.0)]);
        assert_eq!(s.host_links.len(), 1);
        // Unknown group: the box is named after its id.
        assert_eq!(s.boxes[0].label, "x");
        // Positions missing (layout not ready): hosts sit at the box centre, no panic.
        let s = Scene::drill("x", &[], &d, &[]);
        assert_eq!(s.hosts.len(), 2);
    }

    fn node(id: &str) -> GraphNode {
        GraphNode {
            id: id.into(),
            label: id.into(),
            bytes: 10,
            rank: None,
            internal: true,
            alerted: false,
        }
    }

    fn edge(a: &str, b: &str) -> GraphEdge {
        GraphEdge {
            src: a.into(),
            dst: b.into(),
            bytes: 5,
            flows: 1,
            services: vec![],
        }
    }
}
