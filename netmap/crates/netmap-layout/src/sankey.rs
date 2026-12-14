//! Three-column Sankey layout: sources → services → destinations.
//!
//! Each column stacks its nodes top to bottom, sorted by value (descending,
//! ties by id), separated by `node_gap`. Node height is `max(in, out)` times
//! a single scale shared by all columns, so link widths are proportional to
//! value and a service node is exactly as tall as the links entering it and
//! the links leaving it. The output is deterministic.

use std::collections::HashMap;

/// A node in one column. `y0..y1` is its vertical extent.
#[derive(Debug, Clone, PartialEq)]
pub struct SNode {
    pub id: String,
    pub y0: f32,
    pub y1: f32,
    pub value: f64,
}

/// A link between two adjacent columns.
///
/// `col` is 0 for source → service links and 1 for service → destination
/// links; `from` indexes `columns[col]` and `to` indexes `columns[col + 1]`.
/// `y_from` / `y_to` are the vertical centres of the band at each end, and
/// `width` its thickness.
#[derive(Debug, Clone, PartialEq)]
pub struct SLink {
    pub col: u8,
    pub from: usize,
    pub to: usize,
    pub y_from: f32,
    pub y_to: f32,
    pub width: f32,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SankeyLayout {
    /// `[sources, services, destinations]`.
    pub columns: [Vec<SNode>; 3],
    pub links: Vec<SLink>,
}

/// Lays out `(source, service, destination, value)` paths in a box of the
/// given `height`. Identical paths are merged; paths whose value is not a
/// positive finite number are ignored. If `node_gap` leaves too little room
/// it is reduced so the gaps never take more than half the height.
pub fn layout(paths: &[(String, String, String, f64)], height: f32, node_gap: f32) -> SankeyLayout {
    let height = if height.is_finite() {
        height.max(0.0)
    } else {
        0.0
    };
    let node_gap = if node_gap.is_finite() {
        node_gap.max(0.0)
    } else {
        0.0
    };

    // Intern ids per column and aggregate link values.
    let mut ids: [Vec<&str>; 3] = Default::default();
    let mut index: [HashMap<&str, usize>; 3] = Default::default();
    let mut links: [HashMap<(usize, usize), f64>; 2] = Default::default();
    let mut total = 0.0f64;
    for (src, svc, dst, value) in paths {
        let value = *value;
        if !(value.is_finite() && value > 0.0) {
            continue;
        }
        let s = intern_id(&mut ids[0], &mut index[0], src);
        let m = intern_id(&mut ids[1], &mut index[1], svc);
        let d = intern_id(&mut ids[2], &mut index[2], dst);
        *links[0].entry((s, m)).or_default() += value;
        *links[1].entry((m, d)).or_default() += value;
        total += value;
    }
    if total <= 0.0 {
        return SankeyLayout::default();
    }
    // Fixed order from here on: HashMap iteration order is random, and float
    // sums must not depend on it.
    let links: [Vec<((usize, usize), f64)>; 2] = links.map(|map| {
        let mut list: Vec<_> = map.into_iter().collect();
        list.sort_unstable_by_key(|&(key, _)| key);
        list
    });

    // Node values: max(in, out).
    let mut inflow: [Vec<f64>; 3] = std::array::from_fn(|c| vec![0.0; ids[c].len()]);
    let mut outflow: [Vec<f64>; 3] = std::array::from_fn(|c| vec![0.0; ids[c].len()]);
    for (col, map) in links.iter().enumerate() {
        for &((a, b), v) in map {
            outflow[col][a] += v;
            inflow[col + 1][b] += v;
        }
    }

    // Order each column by value desc, then id; `rank[c][old] = new index`.
    let mut order: [Vec<usize>; 3] = Default::default();
    let mut rank: [Vec<usize>; 3] = Default::default();
    for c in 0..3 {
        let value = |i: usize| inflow[c][i].max(outflow[c][i]);
        let mut o: Vec<usize> = (0..ids[c].len()).collect();
        o.sort_unstable_by(|&a, &b| {
            value(b)
                .total_cmp(&value(a))
                .then_with(|| ids[c][a].cmp(ids[c][b]))
        });
        let mut r = vec![0; o.len()];
        for (new, &old) in o.iter().enumerate() {
            r[old] = new;
        }
        order[c] = o;
        rank[c] = r;
    }

    // One scale for all columns, sized for the column with the most nodes.
    let most = ids.iter().map(Vec::len).max().unwrap_or(0);
    let gap = if most > 1 {
        node_gap.min(height * 0.5 / (most - 1) as f32)
    } else {
        0.0
    };
    let scale = (f64::from(height) - f64::from(gap) * most.saturating_sub(1) as f64) / total;

    let mut columns: [Vec<SNode>; 3] = Default::default();
    for c in 0..3 {
        let values: Vec<f64> = order[c]
            .iter()
            .map(|&i| inflow[c][i].max(outflow[c][i]))
            .collect();
        let used: f64 = values.iter().sum::<f64>() * scale
            + f64::from(gap) * values.len().saturating_sub(1) as f64;
        // Centre shorter columns vertically.
        let mut y = ((f64::from(height) - used) / 2.0).max(0.0);
        for (&i, &v) in order[c].iter().zip(&values) {
            let y1 = y + v * scale;
            columns[c].push(SNode {
                id: ids[c][i].to_string(),
                y0: y as f32,
                y1: (y1 as f32).min(height),
                value: v,
            });
            y = y1 + f64::from(gap);
        }
    }

    // Stack link ends inside their nodes: links leaving a node are ordered by
    // the target's position, links entering a node by the source's position.
    let mut out = Vec::new();
    for (col, map) in links.iter().enumerate() {
        let mut list: Vec<(usize, usize, f64)> = map
            .iter()
            .map(|&((a, b), v)| (rank[col][a], rank[col + 1][b], v))
            .collect();
        list.sort_unstable_by_key(|x| (x.0, x.1));
        let mut from_cursor: Vec<f64> = columns[col].iter().map(|n| f64::from(n.y0)).collect();
        let mut to_cursor: Vec<f64> = columns[col + 1].iter().map(|n| f64::from(n.y0)).collect();
        let mut y_from = vec![0.0f64; list.len()];
        for (k, &(a, _, v)) in list.iter().enumerate() {
            y_from[k] = from_cursor[a] + v * scale / 2.0;
            from_cursor[a] += v * scale;
        }
        let mut by_target: Vec<usize> = (0..list.len()).collect();
        by_target.sort_unstable_by_key(|&k| (list[k].1, list[k].0));
        let mut y_to = vec![0.0f64; list.len()];
        for k in by_target {
            let (_, b, v) = list[k];
            y_to[k] = to_cursor[b] + v * scale / 2.0;
            to_cursor[b] += v * scale;
        }
        for (k, &(a, b, v)) in list.iter().enumerate() {
            out.push(SLink {
                col: col as u8,
                from: a,
                to: b,
                y_from: y_from[k] as f32,
                y_to: y_to[k] as f32,
                width: (v * scale) as f32,
            });
        }
    }

    SankeyLayout {
        columns,
        links: out,
    }
}

fn intern_id<'a>(
    ids: &mut Vec<&'a str>,
    index: &mut HashMap<&'a str, usize>,
    id: &'a str,
) -> usize {
    *index.entry(id).or_insert_with(|| {
        ids.push(id);
        ids.len() - 1
    })
}
