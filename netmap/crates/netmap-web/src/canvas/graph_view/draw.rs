//! Drawing of one frame (Canvas 2D). Called by the engine once the
//! canvas is cleared and scaled for the device pixel ratio; all coordinates
//! here are CSS pixels.

use super::{ALERT_WORD, Graph, MAX_LABELS, MAX_LABELS_COMPACT, Target};
use crate::canvas::engine::Stage;
use crate::canvas::labels::{self, Candidate, Priority};
use crate::canvas::view::size_scale;
use std::f64::consts::TAU;
use wasm_bindgen::JsValue;
use web_sys::CanvasRenderingContext2d;

/// Radius of the pinned-node marker, CSS px.
const PIN_MARK_R: f64 = 3.0;

pub(super) fn scene(e: &mut Graph, st: &Stage, g: &CanvasRenderingContext2d) {
    let n = e.model.nodes.len();
    let view = st.view;
    let zoom = view.zoom();
    let ss = size_scale(zoom);
    let (w, h) = (st.w, st.h);
    let mut screen = std::mem::take(&mut e.screen);
    screen.clear();
    screen
        .extend((0..n).map(|i| view.to_screen(f64::from(e.xy[2 * i]), f64::from(e.xy[2 * i + 1]))));
    let model = &e.model;
    let pal = &st.palette;
    let radius = |i: usize| f64::from(model.nodes[i].radius) * ss;
    let visible =
        |(x, y): (f64, f64), r: f64| x + r >= 0.0 && x - r <= w && y + r >= 0.0 && y - r <= h;
    let edge_visible = |a: (f64, f64), b: (f64, f64)| {
        !((a.0 < 0.0 && b.0 < 0.0)
            || (a.0 > w && b.0 > w)
            || (a.1 < 0.0 && b.1 < 0.0)
            || (a.1 > h && b.1 > h))
    };

    // Edges, one stroke per width batch.
    g.set_line_cap("round");
    g.set_stroke_style_str(&pal.edge);
    g.set_global_alpha(0.6);
    for batch in &model.batches {
        g.set_line_width((f64::from(batch.width) * ss).max(0.35));
        g.begin_path();
        for &k in &batch.edges {
            let ed = &model.edges[k];
            let (a, b) = (screen[ed.a], screen[ed.b]);
            if edge_visible(a, b) {
                g.move_to(a.0, a.1);
                g.line_to(b.0, b.1);
            }
        }
        g.stroke();
    }
    g.set_global_alpha(1.0);

    // Edges of the hovered (strong) and selected (accent) item on top: one
    // path per width batch that has any of them, no allocation.
    for (t, colour) in [(e.hover, &pal.strong), (e.selected, &pal.accent)] {
        let Some(t) = t else { continue };
        let focused = |k: usize| match t {
            Target::Node(i) => model.edges[k].a == i || model.edges[k].b == i,
            Target::Edge(j) => k == j,
        };
        g.set_stroke_style_str(colour);
        for batch in &model.batches {
            let mut any = false;
            g.begin_path();
            for &k in batch.edges.iter().filter(|&&k| focused(k)) {
                let ed = &model.edges[k];
                let (a, b) = (screen[ed.a], screen[ed.b]);
                g.move_to(a.0, a.1);
                g.line_to(b.0, b.1);
                any = true;
            }
            if any {
                g.set_line_width((f64::from(batch.width) * ss).max(1.5));
                g.stroke();
            }
        }
    }

    // Nodes, one fill per colour role, with a thin halo outline.
    g.set_line_width(1.0);
    g.set_stroke_style_str(&pal.halo);
    for (fill, idx) in &e.fills {
        g.set_fill_style_str(pal.fill(*fill));
        g.begin_path();
        for &i in idx {
            let (p, r) = (screen[i], radius(i));
            if visible(p, r) {
                g.move_to(p.0 + r, p.1);
                let _ = g.arc(p.0, p.1, r, 0.0, TAU);
            }
        }
        g.fill();
        g.stroke();
    }

    // Alerted hosts: dashed crit ring (shape cue, not colour alone) plus
    // the word "Alerte" in their label.
    let dash = js_sys::Array::of2(&JsValue::from(4.0), &JsValue::from(3.0));
    let _ = g.set_line_dash(&dash);
    g.set_stroke_style_str(&pal.crit);
    g.set_line_width(2.0);
    g.begin_path();
    for (i, nd) in model.nodes.iter().enumerate() {
        let (p, r) = (screen[i], radius(i) + 3.0);
        if nd.alerted && visible(p, r) {
            g.move_to(p.0 + r, p.1);
            let _ = g.arc(p.0, p.1, r, 0.0, TAU);
        }
    }
    g.stroke();
    let _ = g.set_line_dash(&js_sys::Array::new());

    for (t, colour, width, gap) in [
        (e.hover, &pal.strong, 1.5, 2.0),
        (e.selected, &pal.accent, 3.0, 4.5),
    ] {
        if let Some(Target::Node(i)) = t {
            let (p, r) = (screen[i], radius(i) + gap);
            g.set_stroke_style_str(colour);
            g.set_line_width(width);
            g.begin_path();
            let _ = g.arc(p.0, p.1, r, 0.0, TAU);
            g.stroke();
        }
    }

    // Pinned nodes: a small marker at the top-left (rank labels go
    // top-right), so users know a double-click releases them.
    g.set_fill_style_str(&pal.strong);
    g.set_stroke_style_str(&pal.halo);
    g.set_line_width(1.5);
    g.begin_path();
    for i in e.pins.indices() {
        let (p, r) = (screen[i], radius(i));
        if visible(p, r) {
            let k = r * std::f64::consts::FRAC_1_SQRT_2;
            let (x, y) = (p.0 - k - 1.0, p.1 - k - 1.0);
            g.move_to(x + PIN_MARK_R, y);
            let _ = g.arc(x, y, PIN_MARK_R, 0.0, TAU);
        }
    }
    g.stroke();
    g.fill();

    // Labels.
    let min_r = labels::min_label_radius(zoom);
    let cands: Vec<Candidate> = model
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(i, nd)| {
            let priority = if e.selected == Some(Target::Node(i)) {
                Priority::Selected
            } else if e.hover == Some(Target::Node(i)) {
                Priority::Hovered
            } else if nd.rank.is_some() {
                Priority::Top
            } else if nd.alerted {
                Priority::Alerted
            } else {
                Priority::Normal
            };
            let (p, r) = (screen[i], radius(i));
            if (priority == Priority::Normal && r < min_r) || !visible(p, r) {
                return None;
            }
            let extra = if nd.alerted { ALERT_WORD.len() + 3 } else { 0 };
            Some(Candidate {
                node: i,
                x: p.0,
                y: p.1,
                r,
                chars: nd.label.chars().count() + extra,
                priority,
            })
        })
        .collect();
    let max = if e.compact {
        MAX_LABELS_COMPACT
    } else {
        MAX_LABELS
    };
    let placed = labels::cull(cands, w, h, zoom, max);
    g.set_font(&format!("11px {}", pal.font_body));
    g.set_text_baseline("top");
    g.set_text_align("left");
    g.set_line_join("round");
    let text = |s: &str, x: f64, y: f64, colour: &str| {
        g.set_stroke_style_str(&pal.halo);
        g.set_line_width(3.0);
        let _ = g.stroke_text(s, x, y);
        g.set_fill_style_str(colour);
        let _ = g.fill_text(s, x, y);
    };
    let measure = |s: &str| g.measure_text(s).map(|m| m.width()).unwrap_or(0.0);
    for pl in &placed {
        let nd = &model.nodes[pl.node];
        let cx = pl.x + pl.w / 2.0;
        let y = pl.y + 1.0;
        if nd.alerted {
            let prefix = format!("{ALERT_WORD} · ");
            let (wp, wl) = (measure(&prefix), measure(&nd.label));
            let x0 = cx - (wp + wl) / 2.0;
            text(&prefix, x0, y, &pal.crit);
            text(&nd.label, x0 + wp, y, &pal.label);
        } else {
            let wl = measure(&nd.label);
            text(&nd.label, cx - wl / 2.0, y, &pal.label);
        }
    }

    // Rank labels of the top talkers (always shown when on screen).
    g.set_font(&format!("600 10px {}", pal.font_mono));
    g.set_text_baseline("bottom");
    for (i, nd) in model.nodes.iter().enumerate() {
        let Some(rank) = nd.rank else { continue };
        let (p, r) = (screen[i], radius(i));
        if visible(p, r) {
            let k = r * std::f64::consts::FRAC_1_SQRT_2;
            text(&format!("#{rank}"), p.0 + k + 2.0, p.1 - k, &pal.strong);
        }
    }
    e.screen = screen;
}
