//! Force-directed graph layout.
//!
//! ForceAtlas2-style model: lin-log attraction along edges, repulsion scaled
//! by node mass (degree + 1, boosted by node weight), constant gravity toward
//! the origin, and FA2's adaptive (swing/traction) speed. Repulsion uses a
//! Barnes–Hut quadtree with θ = 0.9, so one iteration costs O(n log n + e).
//! A global cooling factor makes the layout settle, so the total movement
//! returned by [`Layout::step`] decreases toward zero.
//!
//! Everything is deterministic for a given input and seed: no hash-map
//! iteration order, no clock and no thread is involved.

use std::collections::HashMap;

/// Barnes–Hut opening criterion: a cell is approximated when `size / d < θ`.
const THETA: f32 = 0.9;
/// Repulsion strength (FA2 "scaling ratio").
const SCALING: f32 = 2.0;
/// Gravity strength toward the origin (FA2 standard gravity).
const GRAVITY: f32 = 1.0;
/// Strength of the pull toward the node's group centroid (`group_bias`).
const GROUP_PULL: f32 = 0.5;
/// Strength of the repulsion between group centroids (`group_bias`).
const GROUP_REPULSION: f32 = 4.0;
/// FA2 jitter tolerance.
const JITTER_TOLERANCE: f64 = 1.0;
/// Cooling: multiplied into every displacement, decays each iteration.
const ALPHA_DECAY: f32 = 0.99;
/// Starting temperature when every node is pinned (restored layout).
const ALPHA_RESTORED: f32 = 0.1;
/// Distance floor used for force computations.
const MIN_DIST: f32 = 0.01;
/// Quadtree depth limit (coincident points end up in one leaf).
const MAX_DEPTH: u32 = 24;
const NONE: u32 = u32::MAX;

/// An incremental force-directed layout.
#[derive(Debug, Clone)]
pub struct Layout {
    pos: Vec<(f32, f32)>,
    mass: Vec<f32>,
    /// Edges with normalised attraction coefficients.
    edges: Vec<(usize, usize, f32)>,
    /// Group index per node (`NONE` = no group); empty when no bias is set.
    groups: Vec<u32>,
    group_count: usize,
    /// Nodes held in place (e.g. dragged by the user): they exert forces but
    /// never move.
    fixed: Vec<bool>,
    prev_force: Vec<(f32, f32)>,
    force: Vec<(f32, f32)>,
    speed: f64,
    speed_efficiency: f64,
    /// False until one iteration has produced `prev_force`.
    warm: bool,
    alpha: f32,
    max_step: f32,
    tree: QuadTree,
}

impl Layout {
    /// Builds a layout.
    ///
    /// `nodes` are `(id, weight)`; the weight (e.g. bytes) gives heavier nodes
    /// more room. `edges` are `(from, to, weight)` indices into `nodes`;
    /// self-loops and out-of-range indices are ignored. Nodes whose id is in
    /// `pinned` start at that position; the others start at seeded random
    /// positions.
    pub fn new(
        nodes: &[(String, f32)],
        edges: &[(usize, usize, f32)],
        seed: u64,
        pinned: &HashMap<String, (f32, f32)>,
    ) -> Layout {
        let n = nodes.len();
        let mut rng = SplitMix64(seed);

        let mut degree = vec![0u32; n];
        let mut kept = Vec::with_capacity(edges.len());
        let max_edge = edges.iter().map(|e| sanitize(e.2)).fold(0.0f32, f32::max);
        for &(a, b, w) in edges {
            if a == b || a >= n || b >= n {
                continue;
            }
            degree[a] += 1;
            degree[b] += 1;
            let coef = if max_edge > 0.0 {
                0.25 + 0.75 * (sanitize(w) / max_edge).sqrt()
            } else {
                1.0
            };
            kept.push((a, b, coef));
        }

        let max_weight = nodes.iter().map(|n| sanitize(n.1)).fold(0.0f32, f32::max);
        let mass = nodes
            .iter()
            .zip(&degree)
            .map(|(node, &deg)| {
                let boost = if max_weight > 0.0 {
                    (sanitize(node.1) / max_weight).sqrt()
                } else {
                    0.0
                };
                (deg as f32 + 1.0) * (1.0 + boost)
            })
            .collect::<Vec<f32>>();

        // With constant gravity, a cloud of total mass M settles at a radius
        // of about SCALING * M / GRAVITY: start there so the layout does not
        // spend its first iterations expanding.
        let total_mass: f32 = mass.iter().sum();
        let radius = (SCALING * total_mass / GRAVITY).max(1.0);
        let pinned_pos: Vec<Option<(f32, f32)>> = nodes
            .iter()
            .map(|(id, _)| {
                pinned
                    .get(id)
                    .copied()
                    .filter(|p| p.0.is_finite() && p.1.is_finite())
            })
            .collect();
        let (mut cx, mut cy, mut count) = (0.0f32, 0.0f32, 0u32);
        for p in pinned_pos.iter().flatten() {
            cx += p.0;
            cy += p.1;
            count += 1;
        }
        if count > 0 {
            cx /= count as f32;
            cy /= count as f32;
        }
        let pos = pinned_pos
            .iter()
            .map(|p| {
                // Always draw, so unpinned positions do not depend on which
                // other nodes are pinned.
                let r = radius * rng.unit().sqrt();
                let a = std::f32::consts::TAU * rng.unit();
                p.unwrap_or((cx + r * a.cos(), cy + r * a.sin()))
            })
            .collect();

        Layout {
            pos,
            mass,
            edges: kept,
            groups: Vec::new(),
            group_count: 0,
            fixed: vec![false; n],
            prev_force: vec![(0.0, 0.0); n],
            force: vec![(0.0, 0.0); n],
            // FA2 starts at speed 1 and ramps up by 50 % per iteration; seed
            // it at the scale the speed settles at instead (empirically
            // ~radius² / n / 100), so the first iterations are not wasted.
            speed: (0.01 * f64::from(radius).powi(2) / n.max(1) as f64).max(1.0),
            speed_efficiency: 1.0,
            warm: false,
            // A mostly-restored layout only needs to settle, not re-form.
            alpha: 1.0 - (1.0 - ALPHA_RESTORED) * count as f32 / n.max(1) as f32,
            max_step: radius,
            tree: QuadTree::default(),
        }
    }

    /// Runs `iterations` iterations and returns the total movement (sum of
    /// all node displacements). Returns 0 when there is nothing to move.
    pub fn step(&mut self, iterations: u32) -> f32 {
        let mut moved = 0.0f64;
        for _ in 0..iterations {
            moved += self.iterate();
        }
        moved as f32
    }

    /// Current positions, in node order.
    pub fn positions(&self) -> &[(f32, f32)] {
        &self.pos
    }

    /// Holds node `idx` at `pos` (`Some`) or releases it (`None`). A fixed
    /// node is moved there immediately, still exerts forces on the others and
    /// is never displaced by [`Layout::step`]. Out-of-range indices and
    /// non-finite positions are ignored. Pinned start positions given to
    /// [`Layout::new`] are only initial: use this to keep a node in place.
    pub fn set_fixed(&mut self, idx: usize, pos: Option<(f32, f32)>) {
        let Some(slot) = self.fixed.get_mut(idx) else {
            return;
        };
        match pos {
            Some((x, y)) if x.is_finite() && y.is_finite() => {
                *slot = true;
                self.pos[idx] = (x, y);
            }
            Some(_) => {}
            None => *slot = false,
        }
    }

    /// Whether node `idx` is held in place by [`Layout::set_fixed`].
    pub fn is_fixed(&self, idx: usize) -> bool {
        self.fixed.get(idx).copied().unwrap_or(false)
    }

    /// Assigns a group index to each node (missing entries and `usize::MAX`
    /// mean "no group"). Nodes are pulled toward their group's centroid and
    /// group centroids repel each other, so groups form separate clusters.
    /// Re-heats the layout so the bias takes effect.
    pub fn group_bias(&mut self, groups: &[usize]) {
        let n = self.pos.len();
        // Dense ids in order of first appearance (lookups only: deterministic).
        let mut remap: HashMap<usize, u32> = HashMap::new();
        self.groups = (0..n)
            .map(|i| match groups.get(i) {
                Some(&g) if g != usize::MAX => {
                    let next = remap.len() as u32;
                    *remap.entry(g).or_insert(next)
                }
                _ => NONE,
            })
            .collect();
        self.group_count = remap.len();
        if self.group_count == 0 {
            self.groups.clear();
        }
        self.alpha = 1.0;
    }

    fn iterate(&mut self) -> f64 {
        let n = self.pos.len();
        if n == 0 {
            return 0.0;
        }
        self.force.iter_mut().for_each(|f| *f = (0.0, 0.0));

        self.tree.build(&self.pos, &self.mass);
        for i in 0..n {
            self.force[i] = self.tree.repulsion(i, &self.pos, &self.mass);
        }

        for &(a, b, coef) in &self.edges {
            let (dx, dy) = (self.pos[b].0 - self.pos[a].0, self.pos[b].1 - self.pos[a].1);
            let d = (dx * dx + dy * dy).sqrt();
            if d > 0.0 {
                let f = coef * (1.0 + d).ln() / d;
                self.force[a].0 += dx * f;
                self.force[a].1 += dy * f;
                self.force[b].0 -= dx * f;
                self.force[b].1 -= dy * f;
            }
        }

        for i in 0..n {
            let (x, y) = self.pos[i];
            let d = (x * x + y * y).sqrt();
            if d > 0.0 {
                let f = GRAVITY * self.mass[i] / d;
                self.force[i].0 -= x * f;
                self.force[i].1 -= y * f;
            }
        }

        if self.group_count > 0 {
            self.apply_groups();
        }

        // FA2 adaptive speed (Jacomy et al. 2014, Gephi implementation).
        // Fixed nodes never move, so they must not steer the speed: their
        // forces can be huge (held far from equilibrium) and constant.
        let mut total_swing = 0.0f64;
        let mut total_traction = 0.0f64;
        let mut free = 0usize;
        for i in 0..n {
            if self.fixed[i] {
                continue;
            }
            free += 1;
            let (f, p) = (self.force[i], self.prev_force[i]);
            let m = self.mass[i] as f64;
            total_swing += m * (((f.0 - p.0).powi(2) + (f.1 - p.1).powi(2)) as f64).sqrt();
            total_traction += m * (((f.0 + p.0).powi(2) + (f.1 + p.1).powi(2)) as f64).sqrt() / 2.0;
        }
        // Without a previous force, swing/traction is always exactly 2 and
        // would collapse the speed: adapt only from the second iteration.
        if self.warm && free > 0 {
            self.adapt_speed(free, total_swing, total_traction);
        }
        self.warm = true;

        let mut moved = 0.0f64;
        for i in 0..n {
            if self.fixed[i] {
                continue;
            }
            let (f, p) = (self.force[i], self.prev_force[i]);
            let swing =
                self.mass[i] as f64 * (((f.0 - p.0).powi(2) + (f.1 - p.1).powi(2)) as f64).sqrt();
            let factor = (self.speed / (1.0 + (self.speed * swing).sqrt())) as f32 * self.alpha;
            let (mut dx, mut dy) = (f.0 * factor, f.1 * factor);
            let len = (dx * dx + dy * dy).sqrt();
            if !len.is_finite() {
                continue;
            }
            if len > self.max_step {
                let s = self.max_step / len;
                dx *= s;
                dy *= s;
            }
            self.pos[i].0 += dx;
            self.pos[i].1 += dy;
            moved += (dx * dx + dy * dy).sqrt() as f64;
        }
        std::mem::swap(&mut self.prev_force, &mut self.force);
        self.alpha *= ALPHA_DECAY;
        moved
    }

    fn adapt_speed(&mut self, n: usize, total_swing: f64, total_traction: f64) {
        let n = n as f64;
        let optimal_jt = 0.05 * n.sqrt();
        let min_jt = optimal_jt.sqrt();
        let max_jt: f64 = 10.0;
        let mut jt =
            JITTER_TOLERANCE * min_jt.max(max_jt.min(optimal_jt * total_traction / (n * n)));
        let min_efficiency = 0.05;
        if total_traction > 0.0 && total_swing / total_traction > 2.0 {
            if self.speed_efficiency > min_efficiency {
                self.speed_efficiency *= 0.5;
            }
            jt = jt.max(JITTER_TOLERANCE);
        }
        let target = if total_swing == 0.0 {
            f64::INFINITY
        } else {
            jt * self.speed_efficiency * total_traction / total_swing
        };
        if total_swing > jt * total_traction {
            if self.speed_efficiency > min_efficiency {
                self.speed_efficiency *= 0.7;
            }
        } else if self.speed < 1000.0 {
            self.speed_efficiency *= 1.3;
        }
        let max_rise = 0.5;
        self.speed += (target - self.speed).min(max_rise * self.speed);
        if !self.speed.is_finite() || self.speed <= 0.0 {
            self.speed = 1.0;
        }
    }

    /// Pull toward the group centroid plus repulsion between group centroids.
    fn apply_groups(&mut self) {
        let g = self.group_count;
        let mut centre = vec![(0.0f32, 0.0f32); g];
        let mut gmass = vec![0.0f32; g];
        let mut count = vec![0u32; g];
        for (i, &grp) in self.groups.iter().enumerate() {
            if grp != NONE {
                let k = grp as usize;
                centre[k].0 += self.pos[i].0;
                centre[k].1 += self.pos[i].1;
                gmass[k] += self.mass[i];
                count[k] += 1;
            }
        }
        for k in 0..g {
            if count[k] > 0 {
                centre[k].0 /= count[k] as f32;
                centre[k].1 /= count[k] as f32;
            }
        }
        // Force per unit of node mass, for each group.
        let mut push = vec![(0.0f32, 0.0f32); g];
        for a in 0..g {
            for b in (a + 1)..g {
                if count[a] == 0 || count[b] == 0 {
                    continue;
                }
                let (dx, dy) = (centre[a].0 - centre[b].0, centre[a].1 - centre[b].1);
                let (ux, uy, d) = direction(dx, dy, a, b);
                let f = GROUP_REPULSION / d;
                push[a].0 += ux * f * gmass[b] / count[a] as f32;
                push[a].1 += uy * f * gmass[b] / count[a] as f32;
                push[b].0 -= ux * f * gmass[a] / count[b] as f32;
                push[b].1 -= uy * f * gmass[a] / count[b] as f32;
            }
        }
        for (i, &grp) in self.groups.iter().enumerate() {
            if grp == NONE {
                continue;
            }
            let k = grp as usize;
            let m = self.mass[i];
            let (dx, dy) = (centre[k].0 - self.pos[i].0, centre[k].1 - self.pos[i].1);
            self.force[i].0 += m * (GROUP_PULL * dx + push[k].0);
            self.force[i].1 += m * (GROUP_PULL * dy + push[k].1);
        }
    }
}

fn sanitize(w: f32) -> f32 {
    if w.is_finite() && w > 0.0 { w } else { 0.0 }
}

/// Unit vector from `b` to `a` for the offset `(dx, dy)`, with the distance
/// floored at `MIN_DIST`. Coincident points get a deterministic direction
/// that is opposite for `(a, b)` and `(b, a)`.
fn direction(dx: f32, dy: f32, a: usize, b: usize) -> (f32, f32, f32) {
    let d2 = dx * dx + dy * dy;
    if d2 > 1e-12 {
        let d = d2.sqrt();
        (dx / d, dy / d, d.max(MIN_DIST))
    } else {
        let (lo, hi) = (a.min(b), a.max(b));
        let angle = (lo.wrapping_mul(31).wrapping_add(hi) % 4096) as f32 * 2.399_963;
        let sign = if a < b { 1.0 } else { -1.0 };
        (sign * angle.cos(), sign * angle.sin(), MIN_DIST)
    }
}

/// splitmix64, seeded by the layout seed.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)`.
    fn unit(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }
}

#[derive(Debug, Clone, Copy)]
struct Cell {
    x0: f32,
    y0: f32,
    size: f32,
    mass: f32,
    cx: f32,
    cy: f32,
    child: [u32; 4],
    /// Range of `QuadTree::order` holding this cell's bodies.
    start: u32,
    end: u32,
}

impl Cell {
    fn is_leaf(&self) -> bool {
        self.child == [NONE; 4]
    }

    fn contains(&self, (x, y): (f32, f32)) -> bool {
        x >= self.x0 && x <= self.x0 + self.size && y >= self.y0 && y <= self.y0 + self.size
    }
}

/// Barnes–Hut quadtree, rebuilt every iteration (buffers are reused).
#[derive(Debug, Clone, Default)]
struct QuadTree {
    cells: Vec<Cell>,
    order: Vec<usize>,
    scratch: Vec<usize>,
    stack: Vec<u32>,
}

impl QuadTree {
    fn build(&mut self, pos: &[(f32, f32)], mass: &[f32]) {
        self.cells.clear();
        self.order.clear();
        self.order.extend(0..pos.len());
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &(x, y) in pos {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
        let size = (x1 - x0).max(y1 - y0).max(MIN_DIST) * 1.000_1;
        self.build_cell(pos, mass, 0, pos.len(), x0, y0, size, 0);
    }

    #[allow(clippy::too_many_arguments)]
    fn build_cell(
        &mut self,
        pos: &[(f32, f32)],
        mass: &[f32],
        lo: usize,
        hi: usize,
        x0: f32,
        y0: f32,
        size: f32,
        depth: u32,
    ) -> u32 {
        let (mut m, mut mx, mut my) = (0.0f32, 0.0f32, 0.0f32);
        for &i in &self.order[lo..hi] {
            m += mass[i];
            mx += mass[i] * pos[i].0;
            my += mass[i] * pos[i].1;
        }
        let (cx, cy) = if m > 0.0 { (mx / m, my / m) } else { (x0, y0) };
        let id = self.cells.len() as u32;
        self.cells.push(Cell {
            x0,
            y0,
            size,
            mass: m,
            cx,
            cy,
            child: [NONE; 4],
            start: lo as u32,
            end: hi as u32,
        });
        if hi - lo <= 1 || depth >= MAX_DEPTH {
            return id;
        }

        // Stable counting partition of order[lo..hi] into the four quadrants.
        let half = size / 2.0;
        let (mx, my) = (x0 + half, y0 + half);
        let quadrant = |i: usize| (pos[i].0 >= mx) as usize | ((pos[i].1 >= my) as usize) << 1;
        let mut counts = [0usize; 4];
        for &i in &self.order[lo..hi] {
            counts[quadrant(i)] += 1;
        }
        let mut starts = [lo; 4];
        for q in 1..4 {
            starts[q] = starts[q - 1] + counts[q - 1];
        }
        self.scratch.clear();
        self.scratch.extend_from_slice(&self.order[lo..hi]);
        let mut next = starts;
        for k in 0..self.scratch.len() {
            let i = self.scratch[k];
            let q = quadrant(i);
            self.order[next[q]] = i;
            next[q] += 1;
        }

        for q in 0..4 {
            if counts[q] == 0 {
                continue;
            }
            let qx = if q & 1 == 1 { mx } else { x0 };
            let qy = if q & 2 == 2 { my } else { y0 };
            let child = self.build_cell(
                pos,
                mass,
                starts[q],
                starts[q] + counts[q],
                qx,
                qy,
                half,
                depth + 1,
            );
            self.cells[id as usize].child[q] = child;
        }
        id
    }

    /// Repulsive force on node `i`: `SCALING * m_i * m_j / d`.
    fn repulsion(&mut self, i: usize, pos: &[(f32, f32)], mass: &[f32]) -> (f32, f32) {
        let (px, py) = pos[i];
        let mi = mass[i];
        let (mut fx, mut fy) = (0.0f32, 0.0f32);
        self.stack.clear();
        if !self.cells.is_empty() {
            self.stack.push(0);
        }
        while let Some(c) = self.stack.pop() {
            let cell = self.cells[c as usize];
            if cell.mass <= 0.0 {
                continue;
            }
            if cell.is_leaf() {
                for k in cell.start..cell.end {
                    let j = self.order[k as usize];
                    if j == i {
                        continue;
                    }
                    let (ux, uy, d) = direction(px - pos[j].0, py - pos[j].1, i, j);
                    let f = SCALING * mi * mass[j] / d;
                    fx += ux * f;
                    fy += uy * f;
                }
                continue;
            }
            let (dx, dy) = (px - cell.cx, py - cell.cy);
            let d2 = dx * dx + dy * dy;
            if cell.size * cell.size < THETA * THETA * d2 && !cell.contains((px, py)) {
                let d = d2.sqrt();
                let f = SCALING * mi * cell.mass / d;
                fx += dx / d * f;
                fy += dy / d * f;
            } else {
                self.stack
                    .extend(cell.child.iter().copied().filter(|&ch| ch != NONE));
            }
        }
        (fx, fy)
    }
}
