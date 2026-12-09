//! Hit-testing in world coordinates: a uniform grid over node centres, and
//! point-to-segment distance for edges. Pure: no web-sys.

/// Uniform grid of node indices, rebuilt whenever positions change
/// (O(n), counting sort into a compressed row layout).
#[derive(Clone, Debug, Default)]
pub struct SpatialGrid {
    x0: f32,
    y0: f32,
    cell: f32,
    cols: usize,
    rows: usize,
    /// `starts[c]..starts[c + 1]` indexes `items` for cell `c`.
    starts: Vec<u32>,
    items: Vec<u32>,
}

impl SpatialGrid {
    /// Builds a grid over interleaved `xy` with roughly one node per cell
    /// (at most 256 × 256 cells). Non-finite points are left out.
    pub fn build(xy: &[f32]) -> SpatialGrid {
        let Some(b) = super::view::Bounds::of(xy) else {
            return SpatialGrid::default();
        };
        let n = xy.len() / 2;
        let side = ((n as f64).sqrt().ceil() as usize).clamp(1, 256);
        let extent = b.width().max(b.height()).max(1e-3);
        let cell = (extent / side as f64) as f32 * 1.0001;
        let (x0, y0) = (b.x0 as f32, b.y0 as f32);
        let cols = ((b.width() as f32 / cell) as usize + 1).min(256);
        let rows = ((b.height() as f32 / cell) as usize + 1).min(256);
        let mut grid = SpatialGrid {
            x0,
            y0,
            cell,
            cols,
            rows,
            starts: vec![0; cols * rows + 1],
            items: Vec::with_capacity(n),
        };
        let cell_of = |i: usize| -> Option<usize> {
            let (x, y) = (xy[2 * i], xy[2 * i + 1]);
            if !(x.is_finite() && y.is_finite()) {
                return None;
            }
            let c = (((x - x0) / cell) as usize).min(cols - 1);
            let r = (((y - y0) / cell) as usize).min(rows - 1);
            Some(r * cols + c)
        };
        for i in 0..n {
            if let Some(c) = cell_of(i) {
                grid.starts[c + 1] += 1;
            }
        }
        for c in 0..cols * rows {
            grid.starts[c + 1] += grid.starts[c];
        }
        let mut next = grid.starts.clone();
        grid.items.resize(grid.starts[cols * rows] as usize, 0);
        for i in 0..n {
            if let Some(c) = cell_of(i) {
                grid.items[next[c] as usize] = i as u32;
                next[c] += 1;
            }
        }
        grid
    }

    /// Calls `f` with every node whose centre may lie within `r` of `(x, y)`
    /// (a superset: callers check the exact distance).
    pub fn for_each_near(&self, x: f32, y: f32, r: f32, mut f: impl FnMut(usize)) {
        if self.items.is_empty() || !(x.is_finite() && y.is_finite() && r >= 0.0) {
            return;
        }
        let span = |v: f32, origin: f32, len: usize| -> Option<(usize, usize)> {
            let lo = ((v - r - origin) / self.cell).floor();
            let hi = ((v + r - origin) / self.cell).floor();
            if hi < 0.0 || lo >= len as f32 {
                return None;
            }
            Some((lo.max(0.0) as usize, (hi as usize).min(len - 1)))
        };
        let (Some((c0, c1)), Some((r0, r1))) =
            (span(x, self.x0, self.cols), span(y, self.y0, self.rows))
        else {
            return;
        };
        for row in r0..=r1 {
            for col in c0..=c1 {
                let c = row * self.cols + col;
                for &i in &self.items[self.starts[c] as usize..self.starts[c + 1] as usize] {
                    f(i as usize);
                }
            }
        }
    }
}

/// Node under `(x, y)`: the closest centre among nodes whose disc (radius
/// `radius(i)` plus `tol`, all in world units) contains the point. Ties go to
/// the higher index (drawn last, so on top). `max_r` bounds `radius(i)`.
pub fn hit_node(
    grid: &SpatialGrid,
    xy: &[f32],
    x: f32,
    y: f32,
    max_r: f32,
    tol: f32,
    radius: impl Fn(usize) -> f32,
) -> Option<usize> {
    let mut best: Option<(f32, usize)> = None;
    grid.for_each_near(x, y, max_r + tol, |i| {
        let d = ((xy[2 * i] - x).powi(2) + (xy[2 * i + 1] - y).powi(2)).sqrt();
        if d <= radius(i) + tol && best.is_none_or(|(bd, bi)| d < bd || (d == bd && i > bi)) {
            best = Some((d, i));
        }
    });
    best.map(|b| b.1)
}

/// Distance from `p` to segment `a`–`b`.
pub fn dist_to_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (cx, cy) = (a.0 + t * dx, a.1 + t * dy);
    ((p.0 - cx).powi(2) + (p.1 - cy).powi(2)).sqrt()
}

/// Edge under `(x, y)`: the closest edge whose half width plus `tol` covers
/// the point. `edges` yields `(a, b, half_width)` in world units.
pub fn hit_edge(
    xy: &[f32],
    x: f32,
    y: f32,
    tol: f32,
    edges: impl Iterator<Item = (usize, usize, f32)>,
) -> Option<usize> {
    let mut best: Option<(f32, usize)> = None;
    let pt = |i: usize| (xy[2 * i], xy[2 * i + 1]);
    for (k, (a, b, half)) in edges.enumerate() {
        let reach = half + tol;
        let (pa, pb) = (pt(a), pt(b));
        // Cheap bounding-box reject before the exact distance.
        if x < pa.0.min(pb.0) - reach
            || x > pa.0.max(pb.0) + reach
            || y < pa.1.min(pb.1) - reach
            || y > pa.1.max(pb.1) + reach
        {
            continue;
        }
        let d = dist_to_segment((x, y), pa, pb);
        if d <= reach && best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, k));
        }
    }
    best.map(|b| b.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic pseudo-random points.
    fn points(n: usize, seed: u64, spread: f32) -> Vec<f32> {
        let mut s = seed;
        (0..2 * n)
            .map(|_| {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                ((s >> 40) as f32 / (1u64 << 24) as f32 - 0.5) * spread
            })
            .collect()
    }

    fn brute_hit(xy: &[f32], x: f32, y: f32, tol: f32, r: impl Fn(usize) -> f32) -> Option<usize> {
        let mut best: Option<(f32, usize)> = None;
        for i in 0..xy.len() / 2 {
            let d = ((xy[2 * i] - x).powi(2) + (xy[2 * i + 1] - y).powi(2)).sqrt();
            if d <= r(i) + tol && best.is_none_or(|(bd, _)| d <= bd) {
                best = Some((d, i));
            }
        }
        best.map(|b| b.1)
    }

    #[test]
    fn grid_matches_brute_force() {
        let xy = points(2000, 7, 8000.0);
        let grid = SpatialGrid::build(&xy);
        let radius = |i: usize| 20.0 + (i % 7) as f32 * 30.0;
        let probes = points(500, 99, 8400.0);
        let mut hits = 0;
        for p in probes.chunks(2) {
            let got = hit_node(&grid, &xy, p[0], p[1], 200.0, 5.0, radius);
            assert_eq!(got, brute_hit(&xy, p[0], p[1], 5.0, radius), "probe {p:?}");
            hits += got.is_some() as u32;
        }
        assert!(hits > 20, "probes should hit something ({hits})");
    }

    #[test]
    fn exact_centre_hits_and_far_point_misses() {
        let xy = vec![0.0, 0.0, 100.0, 0.0, 100.0, 100.0];
        let grid = SpatialGrid::build(&xy);
        let r = |_| 10.0;
        assert_eq!(hit_node(&grid, &xy, 100.0, 100.0, 10.0, 0.0, r), Some(2));
        assert_eq!(hit_node(&grid, &xy, 104.0, 3.0, 10.0, 0.0, r), Some(1));
        assert_eq!(hit_node(&grid, &xy, 50.0, 50.0, 10.0, 0.0, r), None);
        assert_eq!(
            hit_node(&grid, &xy, 50.0, 50.0, 10.0, 60.0, r),
            None,
            "tol 60 < 70.7"
        );
        assert_eq!(
            hit_node(&grid, &xy, 50.0, 50.0, 10.0, 61.0, r),
            Some(2),
            "tie → topmost"
        );
        // Outside the grid's bounds but within a radius.
        assert_eq!(hit_node(&grid, &xy, -8.0, 0.0, 10.0, 0.0, r), Some(0));
    }

    #[test]
    fn overlapping_nodes_prefer_topmost_on_tie() {
        let xy = vec![5.0, 5.0, 5.0, 5.0];
        let grid = SpatialGrid::build(&xy);
        assert_eq!(hit_node(&grid, &xy, 5.0, 5.0, 4.0, 0.0, |_| 4.0), Some(1));
    }

    #[test]
    fn degenerate_inputs() {
        let empty = SpatialGrid::build(&[]);
        assert_eq!(hit_node(&empty, &[], 0.0, 0.0, 1.0, 1.0, |_| 1.0), None);
        let one = vec![f32::NAN, 0.0, 3.0, 3.0];
        let grid = SpatialGrid::build(&one);
        assert_eq!(hit_node(&grid, &one, 3.0, 3.0, 1.0, 0.0, |_| 1.0), Some(1));
        // All points coincident.
        let same = vec![1.0; 20];
        let grid = SpatialGrid::build(&same);
        assert!(hit_node(&grid, &same, 1.0, 1.0, 1.0, 0.0, |_| 1.0).is_some());
    }

    #[test]
    fn segment_distance() {
        assert_eq!(dist_to_segment((5.0, 3.0), (0.0, 0.0), (10.0, 0.0)), 3.0);
        assert_eq!(dist_to_segment((-3.0, 4.0), (0.0, 0.0), (10.0, 0.0)), 5.0);
        assert_eq!(dist_to_segment((13.0, 4.0), (0.0, 0.0), (10.0, 0.0)), 5.0);
        assert_eq!(dist_to_segment((3.0, 4.0), (0.0, 0.0), (0.0, 0.0)), 5.0);
    }

    #[test]
    fn edge_hit_respects_width_and_picks_closest() {
        let xy = vec![0.0, 0.0, 100.0, 0.0, 0.0, 10.0, 100.0, 10.0];
        let edges = [(0, 1, 1.0), (2, 3, 4.0)];
        let hit = |x, y| hit_edge(&xy, x, y, 1.0, edges.iter().copied());
        assert_eq!(hit(50.0, 1.5), Some(0));
        assert_eq!(hit(50.0, 6.0), Some(1), "thick edge reaches further");
        assert_eq!(hit(50.0, -3.0), None);
        assert_eq!(hit(150.0, 0.0), None);
        let thick = [(0, 1, 6.0), (2, 3, 6.0)];
        assert_eq!(
            hit_edge(&xy, 50.0, 4.0, 1.0, thick.iter().copied()),
            Some(0),
            "closest wins"
        );
        assert_eq!(
            hit_edge(&xy, 50.0, 6.0, 1.0, thick.iter().copied()),
            Some(1)
        );
    }
}
