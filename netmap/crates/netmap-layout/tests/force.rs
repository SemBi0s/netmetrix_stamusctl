use std::collections::{HashMap, HashSet};
use std::time::Instant;

use netmap_layout::force::Layout;

/// Tiny deterministic generator for test fixtures (splitmix64).
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

type Nodes = Vec<(String, f32)>;
type Edges = Vec<(usize, usize, f32)>;

/// Random graph with `n` nodes and `m` distinct edges (no self-loops).
fn random_graph(n: usize, m: usize, seed: u64) -> (Nodes, Edges) {
    let mut rng = Rng(seed);
    let nodes = (0..n)
        .map(|i| (format!("n{i}"), 1.0 + rng.below(1000) as f32))
        .collect();
    let mut seen = HashSet::new();
    let mut edges = Vec::with_capacity(m);
    while edges.len() < m {
        let a = rng.below(n);
        let b = rng.below(n);
        if a == b || !seen.insert((a.min(b), a.max(b))) {
            continue;
        }
        edges.push((a, b, 1.0 + rng.below(100) as f32));
    }
    (nodes, edges)
}

fn dist(p: (f32, f32), q: (f32, f32)) -> f32 {
    ((p.0 - q.0).powi(2) + (p.1 - q.1).powi(2)).sqrt()
}

#[test]
fn deterministic_with_seed() {
    let (nodes, edges) = random_graph(150, 300, 7);
    let pinned = HashMap::new();
    let mut a = Layout::new(&nodes, &edges, 42, &pinned);
    let mut b = Layout::new(&nodes, &edges, 42, &pinned);
    a.step(200);
    b.step(200);
    assert_eq!(a.positions(), b.positions());
    assert!(
        a.positions()
            .iter()
            .all(|&(x, y)| x.is_finite() && y.is_finite())
    );

    let mut c = Layout::new(&nodes, &edges, 43, &pinned);
    c.step(200);
    assert_ne!(a.positions(), c.positions(), "seed must matter");
}

#[test]
fn converges() {
    let (nodes, edges) = random_graph(500, 1000, 11);
    let mut layout = Layout::new(&nodes, &edges, 1, &HashMap::new());
    let first = layout.step(1);
    layout.step(498);
    let last = layout.step(1);
    assert!(first > 0.0);
    assert!(
        last < 0.05 * first,
        "energy after 500 steps {last} not < 5% of first step {first}"
    );
}

#[test]
fn connected_nodes_closer_than_unconnected() {
    let (nodes, edges) = random_graph(300, 600, 3);
    let mut layout = Layout::new(&nodes, &edges, 9, &HashMap::new());
    layout.step(300);
    let pos = layout.positions();

    let adjacent: HashSet<(usize, usize)> = edges
        .iter()
        .map(|&(a, b, _)| (a.min(b), a.max(b)))
        .collect();
    let mean_edge = edges
        .iter()
        .map(|&(a, b, _)| dist(pos[a], pos[b]))
        .sum::<f32>()
        / edges.len() as f32;

    let mut rng = Rng(99);
    let mut total = 0.0;
    let mut count = 0;
    while count < 3000 {
        let a = rng.below(nodes.len());
        let b = rng.below(nodes.len());
        if a == b || adjacent.contains(&(a.min(b), a.max(b))) {
            continue;
        }
        total += dist(pos[a], pos[b]);
        count += 1;
    }
    let mean_other = total / count as f32;
    assert!(
        mean_edge < mean_other,
        "mean edge length {mean_edge} should be < mean non-adjacent distance {mean_other}"
    );
}

#[test]
fn pinned_start_positions_respected() {
    let (nodes, edges) = random_graph(50, 80, 5);
    let mut pinned = HashMap::new();
    pinned.insert("n0".to_string(), (10.0, -20.0));
    pinned.insert("n7".to_string(), (-3.5, 4.25));
    pinned.insert("n49".to_string(), (0.0, 0.0));
    pinned.insert("absent".to_string(), (1.0, 1.0));
    let layout = Layout::new(&nodes, &edges, 1, &pinned);
    let pos = layout.positions();
    assert_eq!(pos.len(), nodes.len());
    assert_eq!(pos[0], (10.0, -20.0));
    assert_eq!(pos[7], (-3.5, 4.25));
    assert_eq!(pos[49], (0.0, 0.0));
}

#[test]
fn fixed_nodes_do_not_move() {
    let (nodes, edges) = random_graph(200, 400, 13);
    let mut layout = Layout::new(&nodes, &edges, 3, &HashMap::new());
    layout.step(5);
    layout.set_fixed(0, Some((123.5, -42.0)));
    layout.set_fixed(17, Some((0.0, 0.0)));
    layout.set_fixed(9999, Some((1.0, 1.0))); // out of range: ignored
    assert_eq!(layout.positions()[0], (123.5, -42.0), "applied immediately");
    let before: Vec<(f32, f32)> = layout.positions().to_vec();
    let moved = layout.step(50);
    assert!(moved > 0.0, "free nodes still move");
    assert_eq!(layout.positions()[0], (123.5, -42.0));
    assert_eq!(layout.positions()[17], (0.0, 0.0));
    assert!(layout.is_fixed(0) && layout.is_fixed(17) && !layout.is_fixed(1));
    assert_ne!(layout.positions()[1], before[1]);

    // Releasing lets the node move again.
    layout.set_fixed(0, None);
    assert!(!layout.is_fixed(0));
    layout.group_bias(&[]); // reheat
    layout.step(20);
    assert_ne!(layout.positions()[0], (123.5, -42.0));
}

#[test]
fn all_fixed_means_zero_energy() {
    // Every node fixed: nothing moves, energy is zero.
    let (nodes, edges) = random_graph(30, 40, 2);
    let mut layout = Layout::new(&nodes, &edges, 3, &HashMap::new());
    let start: Vec<(f32, f32)> = layout.positions().to_vec();
    for (i, &p) in start.iter().enumerate() {
        layout.set_fixed(i, Some(p));
    }
    assert_eq!(layout.step(10), 0.0);
    assert_eq!(layout.positions(), &start[..]);
}

#[test]
fn fixed_nodes_do_not_drive_the_speed() {
    // One free node tied to 60 fixed nodes packed on a tiny ring: the fixed
    // nodes feel huge, constant repulsion. Only free nodes may steer FA2's
    // adaptive speed, so the free node must still settle smoothly.
    let n = 61;
    let nodes: Vec<(String, f32)> = (0..n).map(|i| (format!("n{i}"), 1.0)).collect();
    let edges: Vec<(usize, usize, f32)> = (1..n).map(|i| (0, i, 1.0)).collect();
    let mut layout = Layout::new(&nodes, &edges, 4, &HashMap::new());
    for i in 1..n {
        let a = i as f32 * 0.1;
        layout.set_fixed(i, Some((500.0 + 0.5 * a.cos(), 0.5 * a.sin())));
    }
    layout.step(60);
    // Settled within ~25 iterations once fixed nodes are left out of the
    // speed adaptation; with them it kept jumping by 1–4 units here.
    let worst = (0..40).map(|_| layout.step(1)).fold(0.0f32, f32::max);
    let p = layout.positions()[0];
    assert!(p.0.is_finite() && p.1.is_finite());
    assert!(
        worst < 0.01,
        "free node still jumping by {worst} after 60 steps"
    );
}

#[test]
fn group_bias_clusters() {
    let (nodes, edges) = random_graph(120, 200, 21);
    let groups: Vec<usize> = (0..nodes.len()).map(|i| i % 4).collect();
    let mut layout = Layout::new(&nodes, &edges, 5, &HashMap::new());
    layout.group_bias(&groups);
    layout.step(300);
    let pos = layout.positions();

    let (mut intra, mut n_intra, mut inter, mut n_inter) = (0.0, 0, 0.0, 0);
    for i in 0..pos.len() {
        for j in (i + 1)..pos.len() {
            let d = dist(pos[i], pos[j]);
            if groups[i] == groups[j] {
                intra += d;
                n_intra += 1;
            } else {
                inter += d;
                n_inter += 1;
            }
        }
    }
    let (intra, inter) = (intra / n_intra as f32, inter / n_inter as f32);
    assert!(
        intra < inter,
        "mean intra-group distance {intra} should be < inter-group {inter}"
    );
}

#[test]
fn degenerate_inputs_stay_finite() {
    // Coincident pinned nodes, self-loop, out-of-range edge, NaN / zero weights.
    let nodes = vec![
        ("a".to_string(), f32::NAN),
        ("b".to_string(), 0.0),
        ("c".to_string(), -5.0),
    ];
    let edges = vec![(0, 0, 1.0), (0, 1, f32::NAN), (1, 9, 1.0), (1, 2, 0.0)];
    let mut pinned = HashMap::new();
    pinned.insert("a".to_string(), (1.0, 1.0));
    pinned.insert("b".to_string(), (1.0, 1.0));
    let mut layout = Layout::new(&nodes, &edges, 0, &pinned);
    let moved = layout.step(100);
    assert!(moved.is_finite());
    assert!(
        layout
            .positions()
            .iter()
            .all(|&(x, y)| x.is_finite() && y.is_finite())
    );

    let mut empty = Layout::new(&[], &[], 0, &HashMap::new());
    assert_eq!(empty.step(10), 0.0);
    assert!(empty.positions().is_empty());
}

#[test]
#[ignore = "timing; run with: cargo test --release -p netmap-layout -- --ignored"]
fn scales_2000_nodes() {
    let (nodes, edges) = random_graph(2000, 4000, 17);
    let start = Instant::now();
    let mut layout = Layout::new(&nodes, &edges, 1, &HashMap::new());
    layout.step(300);
    let elapsed = start.elapsed();
    eprintln!("300 steps of 2000 nodes / 4000 edges: {elapsed:?}");
    assert!(
        elapsed.as_secs_f64() < 1.5,
        "300 steps took {elapsed:?} (budget 1.5 s)"
    );
}
