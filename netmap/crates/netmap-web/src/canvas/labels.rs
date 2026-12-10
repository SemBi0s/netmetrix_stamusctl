//! Label culling: which node labels to draw this frame. Pure: no web-sys.
//!
//! Labels go under their node. Candidates are taken by priority (selected,
//! hovered, top-10 talker, alerted, fold, then larger nodes first); a label
//! is dropped when it would overlap one already placed, when its node is off
//! screen, or when its node is too small at the current zoom. Fold nodes
//! ("Autres (internes)" / "Autres (externes)") are always labelled: above
//! their disc when the spot under it is taken, under it regardless when
//! both are, and outside the label budget.

/// Height of a label box in CSS pixels (11 px text plus padding).
pub const LABEL_HEIGHT: f64 = 14.0;
/// Average glyph advance used to estimate label widths (11 px body font).
pub const CHAR_WIDTH: f64 = 6.2;

/// Why a label must be considered before size-based ones (higher first).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Normal = 0,
    /// A fold node with no stronger reason (its label is never dropped:
    /// see [`Candidate::fold`]).
    Fold = 1,
    Alerted = 2,
    Top = 3,
    Hovered = 4,
    Selected = 5,
}

/// Whether a graph node id is a fold (`autres:internal` / `autres:external`).
pub fn is_fold(id: &str) -> bool {
    id.starts_with("autres:")
}

/// Label priority of a node from its state, strongest reason first.
pub fn priority(
    selected: bool,
    hovered: bool,
    fold: bool,
    ranked: bool,
    alerted: bool,
) -> Priority {
    if selected {
        Priority::Selected
    } else if hovered {
        Priority::Hovered
    } else if ranked {
        Priority::Top
    } else if alerted {
        Priority::Alerted
    } else if fold {
        Priority::Fold
    } else {
        Priority::Normal
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Candidate {
    pub node: usize,
    /// Node centre in CSS pixels.
    pub x: f64,
    pub y: f64,
    /// Node radius in CSS pixels.
    pub r: f64,
    /// Label length in characters.
    pub chars: usize,
    pub priority: Priority,
    /// A fold node: its label is never dropped, whatever its priority
    /// (hovered or selected folds included).
    pub fold: bool,
}

/// A placed label: text box top-left corner and size, in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placed {
    pub node: usize,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Smallest node radius (CSS px) that gets a size-based label at `zoom`.
/// Large nodes are labelled at 1×; every node is a candidate from ~3×.
pub fn min_label_radius(zoom: f64) -> f64 {
    (12.0 / zoom.max(1e-6)).min(20.0)
}

/// Chooses labels for a `w`×`h` canvas, at most `max` of them. Candidates
/// with a priority above `Normal` skip the size threshold.
pub fn cull(mut cands: Vec<Candidate>, w: f64, h: f64, zoom: f64, max: usize) -> Vec<Placed> {
    let min_r = min_label_radius(zoom);
    cands.retain(|c| {
        let visible = c.x + c.r >= 0.0 && c.x - c.r <= w && c.y + c.r >= 0.0 && c.y - c.r <= h;
        visible && (c.priority > Priority::Normal || c.r >= min_r)
    });
    cands.sort_unstable_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then(b.r.total_cmp(&a.r))
            .then(a.node.cmp(&b.node))
    });

    // Coarse occupancy grid of placed boxes (64 px cells, clamped to the
    // canvas so boxes hanging over an edge still collide).
    const CELL: f64 = 64.0;
    let cols = (w / CELL).ceil().max(1.0) as usize;
    let rows = (h / CELL).ceil().max(1.0) as usize;
    let mut occ: Vec<Vec<usize>> = vec![Vec::new(); cols * rows];
    let range = |lo: f64, hi: f64, len: usize| {
        let a = (lo / CELL).floor().clamp(0.0, (len - 1) as f64) as usize;
        let b = (hi / CELL).floor().clamp(0.0, (len - 1) as f64) as usize;
        a..=b
    };
    let mut placed: Vec<Placed> = Vec::new();
    for c in cands {
        let fold = c.fold;
        if placed.len() >= max && !fold {
            continue;
        }
        let bw = c.chars as f64 * CHAR_WIDTH;
        let below = Placed {
            node: c.node,
            x: c.x - bw / 2.0,
            y: c.y + c.r + 2.0,
            w: bw,
            h: LABEL_HEIGHT,
        };
        let overlaps = |b: &Placed| {
            let (cx, cy) = (range(b.x, b.x + b.w, cols), range(b.y, b.y + b.h, rows));
            cy.clone().any(|r| {
                cx.clone().any(|col| {
                    occ[r * cols + col].iter().any(|&k| {
                        let o = &placed[k];
                        b.x < o.x + o.w && o.x < b.x + b.w && b.y < o.y + o.h && o.y < b.y + b.h
                    })
                })
            })
        };
        let b = if !overlaps(&below) {
            below
        } else if fold {
            let above = Placed {
                y: c.y - c.r - 2.0 - LABEL_HEIGHT,
                ..below
            };
            if overlaps(&above) { below } else { above }
        } else {
            continue;
        };
        let (cx, cy) = (range(b.x, b.x + b.w, cols), range(b.y, b.y + b.h, rows));
        for r in cy {
            for col in cx.clone() {
                occ[r * cols + col].push(placed.len());
            }
        }
        placed.push(b);
    }
    placed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(node: usize, x: f64, y: f64, r: f64, priority: Priority) -> Candidate {
        Candidate {
            node,
            x,
            y,
            r,
            chars: 10,
            priority,
            fold: priority == Priority::Fold,
        }
    }

    fn nodes(p: &[Placed]) -> Vec<usize> {
        p.iter().map(|p| p.node).collect()
    }

    #[test]
    fn threshold_shrinks_with_zoom() {
        assert!(min_label_radius(1.0) > 10.0);
        assert!(min_label_radius(2.0) < min_label_radius(1.0));
        assert!(min_label_radius(3.0) <= 4.0, "all nodes eligible from ~3×");
        assert!(
            min_label_radius(0.1) <= 30.0,
            "big nodes still labelled when zoomed out"
        );
    }

    #[test]
    fn small_nodes_unlabelled_unless_prioritised() {
        let c = vec![
            cand(0, 100.0, 100.0, 4.0, Priority::Normal),
            cand(1, 300.0, 100.0, 4.0, Priority::Top),
            cand(2, 500.0, 100.0, 4.0, Priority::Alerted),
            cand(3, 100.0, 300.0, 25.0, Priority::Normal),
        ];
        let mut got = nodes(&cull(c, 800.0, 600.0, 1.0, 100));
        got.sort();
        assert_eq!(got, vec![1, 2, 3]);
    }

    #[test]
    fn overlapping_labels_keep_highest_priority() {
        // Three nodes stacked closely: labels would collide.
        let c = vec![
            cand(0, 200.0, 200.0, 20.0, Priority::Normal),
            cand(1, 204.0, 203.0, 20.0, Priority::Selected),
            cand(2, 202.0, 201.0, 26.0, Priority::Normal),
        ];
        assert_eq!(nodes(&cull(c, 800.0, 600.0, 1.0, 100)), vec![1]);
    }

    #[test]
    fn larger_nodes_win_among_normals() {
        let c = vec![
            cand(0, 200.0, 200.0, 15.0, Priority::Normal),
            cand(1, 205.0, 200.0, 24.0, Priority::Normal),
        ];
        assert_eq!(nodes(&cull(c, 800.0, 600.0, 1.0, 100)), vec![1]);
    }

    #[test]
    fn offscreen_dropped_and_max_respected() {
        let c = vec![
            cand(0, -100.0, 100.0, 30.0, Priority::Selected),
            cand(1, 100.0, 900.0, 30.0, Priority::Top),
        ];
        assert!(cull(c, 800.0, 600.0, 1.0, 100).is_empty());
        let many: Vec<Candidate> = (0..50)
            .map(|i| {
                cand(
                    i,
                    40.0 + (i % 10) as f64 * 75.0,
                    40.0 + (i / 10) as f64 * 60.0,
                    20.0,
                    Priority::Normal,
                )
            })
            .collect();
        assert_eq!(cull(many, 800.0, 600.0, 1.0, 7).len(), 7);
    }

    #[test]
    fn placed_box_sits_under_the_node() {
        let c = vec![cand(0, 200.0, 100.0, 10.0, Priority::Top)];
        let p = cull(c, 800.0, 600.0, 1.0, 10)[0];
        assert!((p.w - 10.0 * CHAR_WIDTH).abs() < 1e-9);
        assert!((p.x + p.w / 2.0 - 200.0).abs() < 1e-9, "centred");
        assert!(p.y >= 110.0 && p.y <= 116.0, "just below the disc");
        assert_eq!(p.h, LABEL_HEIGHT);
    }

    #[test]
    fn fold_ids_get_the_fold_priority_below_hosts_with_a_reason() {
        assert!(is_fold("autres:internal") && is_fold("autres:external"));
        assert!(!is_fold("10.0.0.1") && !is_fold("autres"));
        assert_eq!(priority(false, false, true, false, false), Priority::Fold);
        assert_eq!(
            priority(true, false, true, false, false),
            Priority::Selected
        );
        assert_eq!(priority(false, true, true, false, false), Priority::Hovered);
        assert_eq!(priority(false, false, false, true, false), Priority::Top);
        assert_eq!(
            priority(false, false, false, false, true),
            Priority::Alerted
        );
        assert_eq!(
            priority(false, false, false, false, false),
            Priority::Normal
        );
        assert!(Priority::Fold > Priority::Normal && Priority::Fold < Priority::Alerted);
    }

    #[test]
    fn fold_next_to_a_top_talker_is_labelled_above() {
        // Graph screenshot bug: the internal fold sits right by #1, whose
        // label took the spot under it. The fold label moves above.
        let c = vec![
            cand(0, 200.0, 200.0, 20.0, Priority::Top),
            cand(1, 205.0, 190.0, 30.0, Priority::Fold),
        ];
        let p = cull(c, 800.0, 600.0, 1.0, 100);
        assert_eq!(nodes(&p), vec![0, 1]);
        let fold = p[1];
        assert!(fold.y + fold.h <= 190.0 - 30.0, "above the disc: {fold:?}");
    }

    #[test]
    fn fold_is_labelled_even_when_crowded_or_over_max() {
        // Labels both under and above the fold are taken: it is drawn
        // anyway (under its disc), and the label budget does not apply.
        let c = vec![
            cand(0, 200.0, 210.0, 4.0, Priority::Selected),
            cand(1, 200.0, 160.0, 4.0, Priority::Top),
            cand(2, 200.0, 200.0, 25.0, Priority::Fold),
            cand(3, 600.0, 200.0, 25.0, Priority::Fold),
        ];
        let p = cull(c, 800.0, 600.0, 1.0, 2);
        let mut got = nodes(&p);
        got.sort();
        assert_eq!(got, vec![0, 1, 2, 3]);
        let f = p.iter().find(|p| p.node == 2).unwrap();
        assert!(f.y >= 225.0, "under the disc: {f:?}");
        // Off screen, a fold has nothing to label.
        let off = vec![cand(0, -500.0, 100.0, 20.0, Priority::Fold)];
        assert!(cull(off, 800.0, 600.0, 1.0, 10).is_empty());
    }

    #[test]
    fn hovered_or_selected_fold_keeps_its_label() {
        // Review M4: hovering "Autres (internes)" while a selected node's
        // label covers the spot under it must not drop the fold label.
        for p in [Priority::Hovered, Priority::Selected] {
            let mut fold = cand(1, 200.0, 200.0, 25.0, p);
            fold.fold = true;
            let other = Priority::Selected.max(p);
            let c = vec![
                cand(0, 200.0, 210.0, 4.0, other),
                cand(2, 200.0, 160.0, 4.0, Priority::Top),
                fold,
            ];
            let got = nodes(&cull(c, 800.0, 600.0, 1.0, 1));
            assert!(got.contains(&1), "{p:?}: {got:?}");
        }
    }

    #[test]
    fn ties_are_deterministic() {
        let c: Vec<Candidate> = (0..4)
            .map(|i| cand(i, 300.0, 300.0, 20.0, Priority::Normal))
            .collect();
        let mut rev = c.clone();
        rev.reverse();
        assert_eq!(
            nodes(&cull(c, 800.0, 600.0, 1.0, 10)),
            nodes(&cull(rev, 800.0, 600.0, 1.0, 10))
        );
    }
}
