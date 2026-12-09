//! Geometry of the Networks dashboard: overview grid, labels, curves,
//! host layout inside a box. Pure: no web-sys, native tests.

use crate::i18n::fmt_count;
use netmap_layout::force::Layout;
use netmap_types::NetGroup;
use std::cmp::Reverse;
use std::collections::HashMap;

/// Group box size in world units (CSS pixels at zoom 1x).
pub const BOX_W: f64 = 260.0;
pub const BOX_H: f64 = 160.0;
/// Space between boxes of the internal grid.
pub const GAP: f64 = 56.0;
/// Space between the internal grid and the Internet column (room for links).
pub const INTERNET_GAP: f64 = 200.0;
/// Height reserved for the label at the top of a box.
pub const HEADER_H: f64 = 30.0;
/// Size of the opened box in drill-down.
pub const DRILL_W: f64 = 900.0;
pub const DRILL_H: f64 = 600.0;
/// Margin between a host and the box border.
pub const HOST_PAD: f64 = 24.0;
/// Bow of a link: control point offset, as a fraction of its length.
pub const CURVE_BOW: f64 = 0.18;
pub const LINK_MIN_W: f64 = 1.0;
pub const LINK_MAX_W: f64 = 10.0;
/// Force iterations: bounded work for big groups.
const ITER_BUDGET: u32 = 60_000;
const ITER_MIN: u32 = 80;
const ITER_MAX: u32 = 300;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    pub fn contains(&self, p: (f64, f64)) -> bool {
        p.0 >= self.x && p.0 <= self.x + self.w && p.1 >= self.y && p.1 <= self.y + self.h
    }

    pub fn intersects(&self, o: &Rect) -> bool {
        self.x < o.x + o.w && o.x < self.x + self.w && self.y < o.y + o.h && o.y < self.y + self.h
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacedBox {
    pub id: String,
    pub rect: Rect,
}

/// Internal groups by bytes desc (ties by id), then the others likewise.
fn sorted(groups: &[NetGroup], internal: bool) -> Vec<&NetGroup> {
    let mut v: Vec<&NetGroup> = groups.iter().filter(|g| g.internal == internal).collect();
    v.sort_unstable_by(|a, b| (Reverse(a.bytes), &a.id).cmp(&(Reverse(b.bytes), &b.id)));
    v
}

/// Deterministic overview: internal groups in a grid on the left (biggest
/// first, row by row), external ones (Internet) stacked on the right,
/// vertically centred on the grid. Only bytes and ids matter, never the
/// input order.
pub fn layout_overview(groups: &[NetGroup]) -> Vec<PlacedBox> {
    let internal = sorted(groups, true);
    let external = sorted(groups, false);
    let n = internal.len();
    let cols = (n as f64).sqrt().ceil() as usize;
    let rows = if cols == 0 { 0 } else { n.div_ceil(cols) };
    let mut out = Vec::with_capacity(groups.len());
    for (i, g) in internal.iter().enumerate() {
        out.push(PlacedBox {
            id: g.id.clone(),
            rect: Rect {
                x: (i % cols) as f64 * (BOX_W + GAP),
                y: (i / cols) as f64 * (BOX_H + GAP),
                w: BOX_W,
                h: BOX_H,
            },
        });
    }
    // Without internal groups the external column starts at the origin.
    let grid_h = if rows == 0 {
        external.len() as f64 * (BOX_H + GAP) - GAP
    } else {
        rows as f64 * (BOX_H + GAP) - GAP
    };
    let ext_x = if cols == 0 {
        0.0
    } else {
        cols as f64 * (BOX_W + GAP) - GAP + INTERNET_GAP
    };
    let ext_h = if external.is_empty() {
        0.0
    } else {
        external.len() as f64 * (BOX_H + GAP) - GAP
    };
    let y0 = (grid_h - ext_h) / 2.0;
    for (k, g) in external.iter().enumerate() {
        out.push(PlacedBox {
            id: g.id.clone(),
            rect: Rect {
                x: ext_x,
                y: y0 + k as f64 * (BOX_H + GAP),
                w: BOX_W,
                h: BOX_H,
            },
        });
    }
    out
}

pub fn hosts_text(n: u64) -> String {
    format!("{} {}", fmt_count(n), if n <= 1 { "hôte" } else { "hôtes" })
}

/// `Serveurs · 10.0.1.0/24 (40 hôtes)`; an unnamed group is its CIDR and
/// does not repeat it; Internet has no CIDR.
pub fn box_label(g: &NetGroup) -> String {
    let hosts = hosts_text(g.host_count);
    let name = g.name.trim();
    match (&g.cidr, name) {
        (Some(c), "") => format!("{c} ({hosts})"),
        (Some(c), n) if n == c => format!("{c} ({hosts})"),
        (Some(c), n) => format!("{n} · {c} ({hosts})"),
        (None, "") => format!("{} ({hosts})", g.id),
        (None, n) => format!("{n} ({hosts})"),
    }
}

/// Point where the line from the centre of `r` toward `toward` leaves `r`.
pub fn rect_anchor(r: &Rect, toward: (f64, f64)) -> (f64, f64) {
    let (cx, cy) = r.center();
    let (dx, dy) = (toward.0 - cx, toward.1 - cy);
    if dx.abs() < 1e-9 && dy.abs() < 1e-9 {
        return (cx, cy);
    }
    let sx = if dx.abs() < 1e-9 {
        f64::INFINITY
    } else {
        (r.w / 2.0) / dx.abs()
    };
    let sy = if dy.abs() < 1e-9 {
        f64::INFINITY
    } else {
        (r.h / 2.0) / dy.abs()
    };
    let s = sx.min(sy);
    (cx + dx * s, cy + dy * s)
}

/// Link end points on the borders of two boxes.
pub fn link_ends(a: &Rect, b: &Rect) -> ((f64, f64), (f64, f64)) {
    (rect_anchor(a, b.center()), rect_anchor(b, a.center()))
}

/// Control point of the quadratic curve `p0 -> p1`: offset to the left of
/// the direction, so the two directions of a pair bow apart.
pub fn curve_control(p0: (f64, f64), p1: (f64, f64)) -> (f64, f64) {
    let (dx, dy) = (p1.0 - p0.0, p1.1 - p0.1);
    let (mx, my) = ((p0.0 + p1.0) / 2.0, (p0.1 + p1.1) / 2.0);
    // Left normal of (dx, dy) is (dy, -dx) in screen coordinates (y down).
    (mx + dy * CURVE_BOW, my - dx * CURVE_BOW)
}

pub fn quad_at(p0: (f64, f64), c: (f64, f64), p1: (f64, f64), t: f64) -> (f64, f64) {
    let u = 1.0 - t;
    (
        u * u * p0.0 + 2.0 * u * t * c.0 + t * t * p1.0,
        u * u * p0.1 + 2.0 * u * t * c.1 + t * t * p1.1,
    )
}

/// Distance from `p` to the curve (polyline of 24 segments).
pub fn dist_to_curve(p0: (f64, f64), c: (f64, f64), p1: (f64, f64), p: (f64, f64)) -> f64 {
    const N: usize = 24;
    let mut best = f64::INFINITY;
    let mut prev = p0;
    for i in 1..=N {
        let cur = quad_at(p0, c, p1, i as f64 / N as f64);
        let d = super::hit::dist_to_segment(
            (p.0 as f32, p.1 as f32),
            (prev.0 as f32, prev.1 as f32),
            (cur.0 as f32, cur.1 as f32),
        );
        best = best.min(f64::from(d));
        prev = cur;
    }
    best
}

/// Link width in CSS pixels, `sqrt` scale between [`LINK_MIN_W`] and
/// [`LINK_MAX_W`].
pub fn link_width(bytes: u64, max: u64) -> f64 {
    if max == 0 {
        return LINK_MIN_W;
    }
    let r = (bytes as f64 / max as f64).clamp(0.0, 1.0).sqrt();
    LINK_MIN_W + (LINK_MAX_W - LINK_MIN_W) * r
}

/// Area of a box where hosts are drawn (below the label).
pub fn inner_rect(b: &Rect) -> Rect {
    Rect {
        x: b.x + HOST_PAD,
        y: b.y + HEADER_H + HOST_PAD / 2.0,
        w: (b.w - 2.0 * HOST_PAD).max(1.0),
        h: (b.h - HEADER_H - 1.5 * HOST_PAD).max(1.0),
    }
}

/// Maps raw layout coordinates into `r` (minus `pad`): uniform scale, so the
/// shape is kept, centred.
pub fn fit_into(raw: &[(f32, f32)], r: &Rect, pad: f64) -> Vec<(f64, f64)> {
    let pts: Vec<(f64, f64)> = raw
        .iter()
        .map(|p| (f64::from(p.0), f64::from(p.1)))
        .collect();
    let finite = pts.iter().filter(|p| p.0.is_finite() && p.1.is_finite());
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for p in finite {
        x0 = x0.min(p.0);
        y0 = y0.min(p.1);
        x1 = x1.max(p.0);
        y1 = y1.max(p.1);
    }
    let c = r.center();
    if x0 > x1 {
        return pts.iter().map(|_| c).collect();
    }
    let (bw, bh) = (x1 - x0, y1 - y0);
    let (aw, ah) = ((r.w - 2.0 * pad).max(1.0), (r.h - 2.0 * pad).max(1.0));
    let sx = if bw > 1e-9 { aw / bw } else { f64::INFINITY };
    let sy = if bh > 1e-9 { ah / bh } else { f64::INFINITY };
    let s = sx.min(sy);
    let s = if s.is_finite() { s } else { 0.0 };
    let (mx, my) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    pts.iter()
        .map(|p| {
            if p.0.is_finite() && p.1.is_finite() {
                (c.0 + (p.0 - mx) * s, c.1 + (p.1 - my) * s)
            } else {
                c
            }
        })
        .collect()
}

/// Raw force coordinates for the hosts of one group. Hosts present in
/// `pinned` (saved positions) start there; when all of them are, the saved
/// layout is returned as is, so a reload never moves anything. Same input,
/// same output.
pub fn layout_hosts(
    nodes: &[(String, f32)],
    edges: &[(usize, usize, f32)],
    seed: u64,
    pinned: &HashMap<String, (f32, f32)>,
) -> Vec<(f32, f32)> {
    let ok = |p: &(f32, f32)| p.0.is_finite() && p.1.is_finite();
    if !nodes.is_empty() && nodes.iter().all(|(id, _)| pinned.get(id).is_some_and(ok)) {
        return nodes.iter().map(|(id, _)| pinned[id]).collect();
    }
    let mut l = Layout::new(nodes, edges, seed, pinned);
    // Saved hosts stay where they were; only the new ones find their place.
    for (i, (id, _)) in nodes.iter().enumerate() {
        if let Some(p) = pinned.get(id).filter(|p| ok(p)) {
            l.set_fixed(i, Some(*p));
        }
    }
    let iters = (ITER_BUDGET / nodes.len().max(1) as u32).clamp(ITER_MIN, ITER_MAX);
    l.step(iters);
    l.positions().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(
        id: &str,
        name: &str,
        cidr: Option<&str>,
        internal: bool,
        hosts: u64,
        bytes: u64,
    ) -> NetGroup {
        NetGroup {
            id: id.into(),
            name: name.into(),
            cidr: cidr.map(Into::into),
            internal,
            host_count: hosts,
            bytes,
        }
    }

    fn sample() -> Vec<NetGroup> {
        vec![
            g(
                "192.168.1.0/24",
                "192.168.1.0/24",
                Some("192.168.1.0/24"),
                true,
                12,
                500,
            ),
            g("Serveurs", "Serveurs", Some("10.0.1.0/24"), true, 40, 9_000),
            g("internet", "Internet", None, false, 300, 7_000),
            g("Postes", "Postes", Some("10.0.2.0/24"), true, 80, 9_000),
            g(
                "2001:db8::/64",
                "2001:db8::/64",
                Some("2001:db8::/64"),
                true,
                3,
                10,
            ),
        ]
    }

    #[test]
    fn internal_groups_sorted_by_bytes_then_id_internet_last() {
        let boxes = layout_overview(&sample());
        let ids: Vec<&str> = boxes.iter().map(|b| b.id.as_str()).collect();
        // Equal bytes (9 000): "Postes" < "Serveurs" by id.
        assert_eq!(
            ids,
            [
                "Postes",
                "Serveurs",
                "192.168.1.0/24",
                "2001:db8::/64",
                "internet"
            ]
        );
    }

    #[test]
    fn layout_is_stable_and_independent_of_input_order() {
        let a = layout_overview(&sample());
        let mut rev = sample();
        rev.reverse();
        assert_eq!(a, layout_overview(&rev));
        assert_eq!(a, layout_overview(&sample()));
    }

    #[test]
    fn internal_grid_on_the_left_internet_on_the_right() {
        let boxes = layout_overview(&sample());
        // 4 internal groups: 2 columns x 2 rows.
        let by = |id: &str| boxes.iter().find(|b| b.id == id).unwrap().rect;
        assert_eq!((by("Postes").x, by("Postes").y), (0.0, 0.0));
        assert!(by("Serveurs").x > by("Postes").x);
        assert_eq!(by("Serveurs").y, 0.0);
        assert_eq!(by("192.168.1.0/24").x, 0.0);
        assert!(by("192.168.1.0/24").y > 0.0);
        let right_edge = boxes
            .iter()
            .filter(|b| b.id != "internet")
            .map(|b| b.rect.x + b.rect.w)
            .fold(0.0, f64::max);
        assert!(by("internet").x > right_edge, "Internet is to the right");
        // Vertically centred on the grid.
        let grid_h = 2.0 * BOX_H + GAP;
        let c = by("internet").y + by("internet").h / 2.0;
        assert!((c - grid_h / 2.0).abs() < 1e-9);
        for (i, a) in boxes.iter().enumerate() {
            for b in &boxes[i + 1..] {
                assert!(!a.rect.intersects(&b.rect), "{} / {}", a.id, b.id);
            }
        }
    }

    #[test]
    fn degenerate_inputs() {
        assert!(layout_overview(&[]).is_empty());
        let only_net = layout_overview(&[g("internet", "Internet", None, false, 2, 1)]);
        assert_eq!((only_net[0].rect.x, only_net[0].rect.y), (0.0, 0.0));
        let one = layout_overview(&[g("a", "a", None, true, 1, 1)]);
        assert_eq!((one[0].rect.x, one[0].rect.y), (0.0, 0.0));
    }

    #[test]
    fn labels() {
        let all = sample();
        assert_eq!(box_label(&all[1]), "Serveurs · 10.0.1.0/24 (40 hôtes)");
        assert_eq!(
            box_label(&all[0]),
            "192.168.1.0/24 (12 hôtes)",
            "no duplicated cidr"
        );
        assert_eq!(box_label(&all[2]), "Internet (300 hôtes)");
        assert_eq!(
            box_label(&g("x", "", Some("10.9.0.0/24"), true, 1, 0)),
            "10.9.0.0/24 (1 hôte)"
        );
        assert_eq!(box_label(&g("x", "", None, true, 0, 0)), "x (0 hôte)");
        assert_eq!(
            box_label(&g("big", "Big", Some("10.0.0.0/16"), true, 12_345, 0)),
            "Big · 10.0.0.0/16 (12\u{202f}345 hôtes)"
        );
    }

    fn r(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect { x, y, w, h }
    }

    #[test]
    fn anchors_sit_on_the_box_border() {
        let a = r(0.0, 0.0, 100.0, 50.0);
        assert_eq!(rect_anchor(&a, (500.0, 25.0)), (100.0, 25.0));
        assert_eq!(rect_anchor(&a, (50.0, -500.0)), (50.0, 0.0));
        let (p0, p1) = link_ends(&a, &r(300.0, 0.0, 100.0, 50.0));
        assert_eq!((p0, p1), ((100.0, 25.0), (300.0, 25.0)));
        // Coincident centres: no NaN.
        let p = rect_anchor(&a, a.center());
        assert!(p.0.is_finite() && p.1.is_finite());
    }

    #[test]
    fn opposite_curves_bow_to_opposite_sides() {
        let (a, b) = ((0.0, 0.0), (100.0, 0.0));
        let c1 = curve_control(a, b);
        let c2 = curve_control(b, a);
        assert_eq!(c1.0, 50.0);
        assert!(c1.1 * c2.1 < 0.0, "{c1:?} {c2:?}");
        assert!((c1.1.abs() - 100.0 * CURVE_BOW).abs() < 1e-9);
        assert_eq!(quad_at(a, c1, b, 0.0), a);
        assert_eq!(quad_at(a, c1, b, 1.0), b);
        let mid = quad_at(a, c1, b, 0.5);
        assert_eq!(mid, (50.0, c1.1 / 2.0));
    }

    #[test]
    fn curve_hit_distance() {
        let (a, b) = ((0.0, 0.0), (100.0, 0.0));
        let c = curve_control(a, b);
        let mid = quad_at(a, c, b, 0.5);
        assert!(dist_to_curve(a, c, b, mid) < 0.5);
        assert!(dist_to_curve(a, c, b, (mid.0, mid.1 + 30.0)) > 20.0);
        assert!(dist_to_curve(a, c, b, (-50.0, 0.0)) > 40.0);
    }

    #[test]
    fn link_width_scales_with_bytes() {
        assert_eq!(link_width(0, 0), LINK_MIN_W);
        assert_eq!(link_width(0, 100), LINK_MIN_W);
        assert!((link_width(100, 100) - LINK_MAX_W).abs() < 1e-9);
        let (lo, mid, hi) = (
            link_width(1, 100),
            link_width(25, 100),
            link_width(100, 100),
        );
        assert!(lo < mid && mid < hi);
        assert!(
            (mid - (LINK_MIN_W + (LINK_MAX_W - LINK_MIN_W) * 0.5)).abs() < 1e-9,
            "sqrt scale"
        );
        assert_eq!(link_width(500, 100), link_width(100, 100), "clamped");
    }

    #[test]
    fn fit_into_keeps_aspect_and_stays_inside() {
        let inner = r(10.0, 20.0, 400.0, 200.0);
        let pts = [(-5.0f32, -1.0), (5.0, -1.0), (0.0, 1.0)];
        let out = fit_into(&pts, &inner, 8.0);
        for p in &out {
            assert!(p.0 >= inner.x + 8.0 - 1e-6 && p.0 <= inner.x + inner.w - 8.0 + 1e-6);
            assert!(p.1 >= inner.y + 8.0 - 1e-6 && p.1 <= inner.y + inner.h - 8.0 + 1e-6);
        }
        let (dx, dy) = (out[1].0 - out[0].0, out[2].1 - out[0].1);
        assert!(
            (dx / dy - 5.0).abs() < 1e-6,
            "10 : 2 aspect kept ({dx} {dy})"
        );
        let c = inner.center();
        let mid = ((out[0].0 + out[1].0) / 2.0, (out[0].1 + out[2].1) / 2.0);
        assert!(
            (mid.0 - c.0).abs() < 1e-6 && (mid.1 - c.1).abs() < 1e-6,
            "centred"
        );
        assert_eq!(fit_into(&[(3.0, 3.0)], &inner, 8.0), vec![inner.center()]);
        assert!(fit_into(&[], &inner, 8.0).is_empty());
        let line = fit_into(&[(0.0, 0.0), (10.0, 0.0)], &inner, 8.0);
        assert!(line.iter().all(|p| p.0.is_finite() && p.1.is_finite()));
        assert_eq!(line[0].1, inner.center().1);
    }

    #[allow(clippy::type_complexity)]
    fn ring(n: usize) -> (Vec<(String, f32)>, Vec<(usize, usize, f32)>) {
        let nodes = (0..n)
            .map(|i| (format!("10.0.0.{i}"), 1000.0 + i as f32))
            .collect();
        let edges = (0..n).map(|i| (i, (i + 1) % n, 10.0)).collect();
        (nodes, edges)
    }

    #[test]
    fn host_layout_is_deterministic_and_finite() {
        let (nodes, edges) = ring(30);
        let a = layout_hosts(&nodes, &edges, 7, &Default::default());
        let b = layout_hosts(&nodes, &edges, 7, &Default::default());
        assert_eq!(a, b, "same input, same layout");
        assert_eq!(a.len(), 30);
        assert!(a.iter().all(|p| p.0.is_finite() && p.1.is_finite()));
        let c = layout_hosts(&nodes, &edges, 8, &Default::default());
        assert_ne!(a, c, "the seed matters");
        assert!(layout_hosts(&[], &[], 1, &Default::default()).is_empty());
    }

    #[test]
    fn complete_saved_positions_are_returned_untouched() {
        let (nodes, edges) = ring(5);
        let pinned: std::collections::HashMap<String, (f32, f32)> = nodes
            .iter()
            .enumerate()
            .map(|(i, (id, _))| (id.clone(), (i as f32 * 10.0, 1.0)))
            .collect();
        let out = layout_hosts(&nodes, &edges, 1, &pinned);
        assert_eq!(
            out,
            (0..5).map(|i| (i as f32 * 10.0, 1.0)).collect::<Vec<_>>()
        );
        // One new host: the others stay close to where they were saved.
        let mut more = nodes.clone();
        more.push(("10.0.0.99".into(), 5.0));
        let out = layout_hosts(&more, &edges, 1, &pinned);
        assert_eq!(out.len(), 6);
        for (i, p) in out.iter().take(5).enumerate() {
            let saved = (i as f32 * 10.0, 1.0);
            let d = ((p.0 - saved.0).powi(2) + (p.1 - saved.1).powi(2)).sqrt();
            assert!(d <= 0.01, "host {i} moved {d} from its saved position");
        }
        assert!(out[5].0.is_finite() && out[5].1.is_finite());
    }

    #[test]
    fn inner_rect_leaves_room_for_the_label() {
        let b = r(100.0, 200.0, 300.0, 200.0);
        let i = inner_rect(&b);
        assert!(i.y >= b.y + HEADER_H && i.x > b.x);
        assert!(i.x + i.w < b.x + b.w && i.y + i.h < b.y + b.h);
    }
}
