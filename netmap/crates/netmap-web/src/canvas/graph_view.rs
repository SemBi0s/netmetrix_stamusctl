//! `GraphView`: the network graph drawn with Canvas 2D.
//!
//! The force layout runs in a Web Worker (`worker_bridge`); this file is the
//! thin browser glue: canvas sizing (device-pixel-ratio aware), pointer,
//! wheel and keyboard input, drawing, and saving positions. Every decision
//! (transform, hit-testing, label culling, colours, persistence format) is
//! made by the pure, natively tested modules next to it.

mod draw;

use super::hit::{SpatialGrid, hit_edge, hit_node};
use super::model::{Fill, GraphModel};
use super::palette::{self, Palette};
use super::pins::Pins;
use super::protocol::seed_for;
use super::store;
use super::view::{Bounds, View, size_scale, wheel_factor};
use super::worker_bridge::{LayoutEvent, LayoutHandle};
use gloo_timers::callback::Timeout;
use leptos::html::{Canvas, Div};
use leptos::prelude::*;
use netmap_types::GraphResponse;
use nmx_ds::{Button, ButtonVariant, Size};
use send_wrapper::SendWrapper;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use wasm_bindgen::prelude::*;
use web_sys::{
    AddEventListenerOptions, CanvasRenderingContext2d, Event, HtmlCanvasElement, HtmlElement,
    KeyboardEvent, MouseEvent, MutationObserver, MutationObserverInit, PointerEvent,
    ResizeObserver, WheelEvent,
};

/// Hit tolerance around nodes and edges, in CSS pixels.
const HIT_TOL_PX: f64 = 3.0;
/// Movement (CSS px) before a press becomes a drag instead of a click.
const DRAG_THRESHOLD_PX: f64 = 3.0;
const MAX_LABELS: usize = 150;
const MAX_LABELS_COMPACT: usize = 40;
const ALERT_WORD: &str = "Alerte";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoverKind {
    Node,
    Edge,
}

/// What the pointer is over. `id` is the node id, or for an edge
/// `model::edge_id(src, dst)` (`src→dst`). `x`/`y` are the pointer position
/// in CSS pixels relative to the canvas (for placing a tooltip).
#[derive(Clone, Debug, PartialEq)]
pub struct HoverInfo {
    pub kind: HoverKind,
    pub id: String,
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Node(usize),
    Edge(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Gesture {
    None,
    Pan {
        last: (f64, f64),
        start: (f64, f64),
        moved: bool,
    },
    Node {
        idx: usize,
        /// Node centre minus pointer, in world units.
        grab: (f64, f64),
        start: (f64, f64),
        dragging: bool,
    },
    Pinch,
}

struct Engine {
    model: GraphModel,
    /// Node indices per fill, in draw order (top talkers last, on top).
    fills: Vec<(Fill, Vec<usize>)>,
    /// World positions, interleaved; empty until the first layout frame.
    xy: Vec<f32>,
    /// Screen positions (scratch buffer reused by `draw`).
    screen: Vec<(f64, f64)>,
    /// Nodes held in place by the user (dragged; released by double-click
    /// or "Libérer toutes les positions").
    pins: Pins,
    view: View,
    /// Keep the graph framed until the user pans or zooms.
    auto_fit: bool,
    grid: SpatialGrid,
    grid_dirty: bool,
    hover: Option<Target>,
    selected: Option<Target>,
    /// Selected id, kept across data refreshes.
    selected_id: Option<String>,
    gesture: Gesture,
    pointers: Vec<(i32, f64, f64)>,
    palette: Palette,
    w: f64,
    h: f64,
    dpr: f64,
    key: Option<String>,
    compact: bool,
}

impl Engine {
    fn positioned(&self) -> bool {
        !self.model.nodes.is_empty() && self.xy.len() == 2 * self.model.nodes.len()
    }

    fn fit(&mut self) {
        if let Some(b) = Bounds::of(&self.xy) {
            self.view = View::fit(b, self.w, self.h);
        }
    }

    fn hit(&mut self, p: (f64, f64)) -> Option<Target> {
        if !self.positioned() {
            return None;
        }
        if self.grid_dirty {
            self.grid = SpatialGrid::build(&self.xy);
            self.grid_dirty = false;
        }
        let s = self.view.scale;
        // CSS px at zoom 1× → world units.
        let k = (size_scale(self.view.zoom()) / s) as f32;
        let tol = (HIT_TOL_PX / s) as f32;
        let (wx, wy) = self.view.to_world(p.0, p.1);
        let (wx, wy) = (wx as f32, wy as f32);
        let nodes = &self.model.nodes;
        let max_r = self.model.max_radius * k;
        if let Some(i) = hit_node(&self.grid, &self.xy, wx, wy, max_r, tol, |i| {
            nodes[i].radius * k
        }) {
            return Some(Target::Node(i));
        }
        let edges = self
            .model
            .edges
            .iter()
            .map(|e| (e.a, e.b, e.width * k / 2.0));
        hit_edge(&self.xy, wx, wy, tol, edges).map(Target::Edge)
    }

    fn target_id(&self, t: Target) -> String {
        match t {
            Target::Node(i) => self.model.nodes[i].id.clone(),
            Target::Edge(k) => self.model.edge_ids[k].clone(),
        }
    }

    fn find_id(&self, id: &str) -> Option<Target> {
        if let Some(&i) = self.model.index.get(id) {
            return Some(Target::Node(i));
        }
        self.model
            .edge_ids
            .iter()
            .position(|e| e == id)
            .map(Target::Edge)
    }

    fn hover_info(&self, t: Target, p: (f64, f64)) -> HoverInfo {
        HoverInfo {
            kind: match t {
                Target::Node(_) => HoverKind::Node,
                Target::Edge(_) => HoverKind::Edge,
            },
            id: self.target_id(t),
            x: p.0,
            y: p.1,
        }
    }

    fn fixed_ids(&self) -> Vec<String> {
        self.pins
            .indices()
            .map(|i| self.model.nodes[i].id.clone())
            .collect()
    }
}

/// Shared state behind every listener. Closures stored inside hold only a
/// `Weak` to it, so dropping [`Mounted`] frees everything.
struct Ctx {
    engine: RefCell<Engine>,
    layout: RefCell<Option<LayoutHandle>>,
    canvas: HtmlCanvasElement,
    wrap: HtmlElement,
    g: CanvasRenderingContext2d,
    raf: Cell<Option<i32>>,
    raf_cb: RefCell<Option<Closure<dyn FnMut()>>>,
    on_select: Callback<Option<String>>,
    on_hover: Callback<Option<HoverInfo>>,
    running: RwSignal<bool>,
    failed: RwSignal<bool>,
    /// Number of pinned nodes (shows "Libérer toutes les positions").
    pinned: RwSignal<usize>,
}

fn finite(p: (f32, f32)) -> bool {
    p.0.is_finite() && p.1.is_finite()
}

fn offset(ev: &PointerEvent) -> (f64, f64) {
    (f64::from(ev.offset_x()), f64::from(ev.offset_y()))
}

fn dist(a: (f64, f64), b: (f64, f64)) -> f64 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

impl Ctx {
    fn schedule(self: &Rc<Self>) {
        if self.raf.get().is_some() {
            return;
        }
        let mut cb = self.raf_cb.borrow_mut();
        let cb = cb.get_or_insert_with(|| {
            let weak = Rc::downgrade(self);
            Closure::new(move || {
                if let Some(c) = weak.upgrade() {
                    c.raf.set(None);
                    c.draw();
                }
            })
        });
        if let Ok(id) = window().request_animation_frame(cb.as_ref().unchecked_ref()) {
            self.raf.set(Some(id));
        }
    }

    fn set_cursor(&self, cursor: &str) {
        let _ = HtmlElement::style(&self.canvas).set_property("cursor", cursor);
    }

    fn resize(self: &Rc<Self>) {
        {
            let mut e = self.engine.borrow_mut();
            let w = f64::from(self.wrap.client_width());
            let h = f64::from(self.wrap.client_height());
            let dpr = window().device_pixel_ratio().max(1.0);
            e.w = w;
            e.h = h;
            e.dpr = dpr;
            self.canvas.set_width((w * dpr).round() as u32);
            self.canvas.set_height((h * dpr).round() as u32);
            if e.auto_fit {
                e.fit();
            }
        }
        // Resizing cleared the backing store: redraw now, not next frame.
        self.draw();
    }

    fn set_data(self: &Rc<Self>, g: &GraphResponse, key: &str) {
        let model = GraphModel::from_response(g);
        let n = model.nodes.len();
        let mut e = self.engine.borrow_mut();
        let same_key = e.key.as_deref() == Some(key);
        if same_key && model == e.model {
            return;
        }

        // Current positions and pins, by id.
        let prev: HashMap<String, (f32, f32)> = if e.positioned() {
            e.model
                .nodes
                .iter()
                .enumerate()
                .map(|(i, nd)| (nd.id.clone(), (e.xy[2 * i], e.xy[2 * i + 1])))
                .filter(|(_, p)| finite(*p))
                .collect()
        } else {
            HashMap::new()
        };
        let prev_fixed = e.fixed_ids();
        let saved = store::load(key).unwrap_or_default();
        let saved_pos: HashMap<String, (f32, f32)> = saved
            .pos
            .into_iter()
            .map(|(id, [x, y])| (id, (x, y)))
            .filter(|(_, p)| finite(*p))
            .collect();
        // Same view refreshed: what is on screen wins; another view: its
        // saved layout wins.
        let (first, second, fixed) = if same_key {
            (&prev, &saved_pos, prev_fixed)
        } else {
            (&saved_pos, &prev, saved.fixed)
        };
        let pinned: HashMap<String, (f32, f32)> = model
            .nodes
            .iter()
            .filter_map(|nd| {
                let p = first.get(&nd.id).or_else(|| second.get(&nd.id))?;
                finite(*p).then(|| (nd.id.clone(), *p))
            })
            .collect();
        let fixed: HashSet<String> = fixed
            .into_iter()
            .filter(|id| pinned.contains_key(id))
            .collect();

        let ids: Vec<&str> = model.nodes.iter().map(|nd| nd.id.as_str()).collect();
        e.pins = Pins::restore(&ids, &pinned, &fixed);
        let pin_count = e.pins.count();
        e.xy = if !pinned.is_empty() && pinned.len() == n {
            model
                .nodes
                .iter()
                .flat_map(|nd| {
                    let p = pinned[&nd.id];
                    [p.0, p.1]
                })
                .collect()
        } else {
            Vec::new()
        };
        let order = [
            Fill::External,
            Fill::Internal,
            Fill::Top(3),
            Fill::Top(2),
            Fill::Top(1),
            Fill::Top(0),
        ];
        e.fills = order
            .iter()
            .map(|&f| {
                let idx = (0..n).filter(|&i| model.nodes[i].fill == f).collect();
                (f, idx)
            })
            .collect();
        e.model = model;
        e.grid_dirty = true;
        e.hover = None;
        e.gesture = Gesture::None;
        e.pointers.clear();
        e.selected = e.selected_id.clone().and_then(|id| e.find_id(&id));
        if !same_key {
            e.auto_fit = true;
        }
        if e.auto_fit && !e.xy.is_empty() {
            e.fit();
        }
        e.key = Some(key.to_string());
        let nodes = e.model.layout_nodes();
        let edges = e.model.layout_edges();
        drop(e);
        self.pinned.set(pin_count);

        if n == 0 {
            if let Some(l) = self.layout.borrow().as_ref() {
                l.stop();
            }
            self.running.set(false);
            self.schedule();
            return;
        }
        // No worker yet, or the previous one failed: (re)create it, so a
        // refresh retries instead of waiting on a dead worker.
        let needs_worker = self
            .layout
            .borrow()
            .as_ref()
            .is_none_or(LayoutHandle::failed);
        if needs_worker {
            self.layout.borrow_mut().take();
            let weak: Weak<Ctx> = Rc::downgrade(self);
            match LayoutHandle::new(move |ev| {
                if let Some(c) = weak.upgrade() {
                    c.on_layout(ev);
                }
            }) {
                Ok(h) => *self.layout.borrow_mut() = Some(h),
                Err(err) => {
                    leptos::logging::error!("netmap: worker de disposition : {err}");
                    self.failed.set(true);
                    return;
                }
            }
        }
        // Set before `start`: a failure it reports must win.
        self.failed.set(false);
        self.running.set(true);
        if let Some(l) = self.layout.borrow().as_ref() {
            l.start(
                nodes,
                edges,
                seed_for(key),
                pinned,
                fixed.into_iter().collect(),
            );
        }
        self.schedule();
    }

    fn on_layout(self: &Rc<Self>, ev: LayoutEvent) {
        match ev {
            LayoutEvent::Positions { xy, .. } => {
                let mut e = self.engine.borrow_mut();
                if xy.len() != 2 * e.model.nodes.len() {
                    return;
                }
                let eng = &mut *e;
                eng.xy = xy;
                // The page is the source of truth for pinned nodes (a frame
                // may predate the latest drag).
                eng.pins.apply(&mut eng.xy);
                e.grid_dirty = true;
                if e.auto_fit {
                    e.fit();
                }
                drop(e);
                self.schedule();
            }
            LayoutEvent::Done => {
                self.running.set(false);
                self.save();
            }
            LayoutEvent::Failed(msg) => {
                leptos::logging::error!("netmap: disposition : {msg}");
                self.running.set(false);
                self.failed.set(true);
                // Drop the dead handle once this callback has returned (it
                // runs inside one of the handle's own closures); the next
                // `set_data` creates a fresh worker.
                let weak = Rc::downgrade(self);
                Timeout::new(0, move || {
                    if let Some(c) = weak.upgrade() {
                        let dead = c.layout.borrow().as_ref().is_some_and(LayoutHandle::failed);
                        if dead {
                            c.layout.borrow_mut().take();
                        }
                    }
                })
                .forget();
            }
        }
    }

    fn save(&self) {
        let e = self.engine.borrow();
        let Some(key) = e.key.as_deref() else { return };
        if !e.positioned() {
            return;
        }
        let pos = e
            .model
            .nodes
            .iter()
            .enumerate()
            .map(|(i, nd)| (nd.id.as_str(), e.xy[2 * i], e.xy[2 * i + 1]));
        let fixed = e.pins.indices().map(|i| e.model.nodes[i].id.as_str());
        store::save(key, &store::encode(pos, fixed));
    }

    fn recentre(self: &Rc<Self>) {
        let mut e = self.engine.borrow_mut();
        e.fit();
        // Keep following a layout that is still running.
        e.auto_fit = self.running.get_untracked();
        drop(e);
        self.schedule();
    }

    fn select_id(self: &Rc<Self>, id: Option<String>) {
        let mut e = self.engine.borrow_mut();
        e.selected = id.as_deref().and_then(|id| e.find_id(id));
        e.selected_id = id;
        drop(e);
        self.schedule();
    }

    /// Selects `t` (`None` = deselect) and tells the parent. Deselecting
    /// when nothing is selected stays silent.
    fn select(self: &Rc<Self>, t: Option<Target>) {
        let mut e = self.engine.borrow_mut();
        e.selected = t;
        let id = t.map(|t| e.target_id(t));
        let was = std::mem::replace(&mut e.selected_id, id.clone());
        drop(e);
        self.schedule();
        if id.is_some() || was.is_some() {
            self.on_select.run(id);
        }
    }

    /// Releases node `i` if it is pinned.
    fn unpin(self: &Rc<Self>, i: usize) {
        let mut e = self.engine.borrow_mut();
        if !e.pins.unpin(i) {
            return;
        }
        let count = e.pins.count();
        drop(e);
        if let Some(l) = self.layout.borrow().as_ref() {
            l.fix(i, None);
        }
        self.pinned.set(count);
        self.save();
        self.schedule();
    }

    /// "Libérer toutes les positions".
    fn release_all(self: &Rc<Self>) {
        let released = self.engine.borrow_mut().pins.clear();
        if released.is_empty() {
            return;
        }
        if let Some(l) = self.layout.borrow().as_ref() {
            for i in released {
                l.fix(i, None);
            }
        }
        self.pinned.set(0);
        self.save();
        self.schedule();
    }

    fn double_click(self: &Rc<Self>, ev: &MouseEvent) {
        let p = (f64::from(ev.offset_x()), f64::from(ev.offset_y()));
        let hit = self.engine.borrow_mut().hit(p);
        if let Some(Target::Node(i)) = hit {
            self.unpin(i);
        }
    }

    fn pointer_down(self: &Rc<Self>, ev: &PointerEvent) {
        if ev.pointer_type() == "mouse" && ev.button() != 0 {
            return;
        }
        // (A press focuses the canvas natively: tabindex=0, keys work.)
        let _ = self.canvas.set_pointer_capture(ev.pointer_id());
        let p = offset(ev);
        let mut e = self.engine.borrow_mut();
        let id = ev.pointer_id();
        e.pointers.retain(|q| q.0 != id);
        e.pointers.push((id, p.0, p.1));
        // Hide the tooltip while a gesture is in progress.
        let had_hover = e.hover.take().is_some();
        if had_hover {
            drop(e);
            self.on_hover.run(None);
            self.schedule();
            e = self.engine.borrow_mut();
        }
        if e.pointers.len() >= 2 {
            e.gesture = Gesture::Pinch;
            return;
        }
        e.gesture = match e.hit(p) {
            Some(Target::Node(i)) => {
                let (wx, wy) = e.view.to_world(p.0, p.1);
                Gesture::Node {
                    idx: i,
                    grab: (f64::from(e.xy[2 * i]) - wx, f64::from(e.xy[2 * i + 1]) - wy),
                    start: p,
                    dragging: false,
                }
            }
            _ => Gesture::Pan {
                last: p,
                start: p,
                moved: false,
            },
        };
        drop(e);
        self.set_cursor("grabbing");
    }

    fn pointer_move(self: &Rc<Self>, ev: &PointerEvent) {
        let p = offset(ev);
        let id = ev.pointer_id();
        let mut e = self.engine.borrow_mut();
        let before: Vec<(f64, f64)> = e.pointers.iter().map(|q| (q.1, q.2)).collect();
        if let Some(q) = e.pointers.iter_mut().find(|q| q.0 == id) {
            q.1 = p.0;
            q.2 = p.1;
        }
        let mut fix: Option<(usize, (f32, f32))> = None;
        let mut newly_pinned = None;
        let mut hover_out: Option<Option<HoverInfo>> = None;
        match e.gesture {
            Gesture::Pinch if e.pointers.len() >= 2 && before.len() >= 2 => {
                let (a0, b0) = (before[0], before[1]);
                let (a1, b1) = (
                    (e.pointers[0].1, e.pointers[0].2),
                    (e.pointers[1].1, e.pointers[1].2),
                );
                let m0 = ((a0.0 + b0.0) / 2.0, (a0.1 + b0.1) / 2.0);
                let m1 = ((a1.0 + b1.0) / 2.0, (a1.1 + b1.1) / 2.0);
                let d0 = dist(a0, b0);
                e.view.pan(m1.0 - m0.0, m1.1 - m0.1);
                if d0 > 1.0 {
                    e.view.zoom_about(m1.0, m1.1, dist(a1, b1) / d0);
                }
                e.auto_fit = false;
            }
            Gesture::Pinch => {}
            Gesture::Pan { last, start, moved } => {
                if moved || dist(p, start) >= DRAG_THRESHOLD_PX {
                    e.view.pan(p.0 - last.0, p.1 - last.1);
                    e.auto_fit = false;
                    e.gesture = Gesture::Pan {
                        last: p,
                        start,
                        moved: true,
                    };
                }
            }
            Gesture::Node {
                idx,
                grab,
                start,
                dragging,
            } => {
                if dragging || dist(p, start) >= DRAG_THRESHOLD_PX {
                    let (wx, wy) = e.view.to_world(p.0, p.1);
                    let at = ((wx + grab.0) as f32, (wy + grab.1) as f32);
                    // The user takes over the view from here.
                    e.auto_fit = false;
                    if e.positioned() && finite(at) {
                        let was_pinned = e.pins.get(idx).is_some();
                        e.xy[2 * idx] = at.0;
                        e.xy[2 * idx + 1] = at.1;
                        e.pins.pin(idx, at);
                        e.grid_dirty = true;
                        fix = Some((idx, at));
                        if !was_pinned {
                            newly_pinned = Some(e.pins.count());
                        }
                    }
                    e.gesture = Gesture::Node {
                        idx,
                        grab,
                        start,
                        dragging: true,
                    };
                }
            }
            Gesture::None => {
                let t = e.hit(p);
                if t != e.hover {
                    e.hover = t;
                    let cursor = if t.is_some() { "pointer" } else { "grab" };
                    drop(e);
                    self.set_cursor(cursor);
                    e = self.engine.borrow_mut();
                    if t.is_none() {
                        hover_out = Some(None);
                    }
                }
                if let Some(t) = t {
                    hover_out = Some(Some(e.hover_info(t, p)));
                } else if hover_out.is_none() {
                    // Nothing hovered and nothing changed: no redraw.
                    return;
                }
            }
        }
        drop(e);
        if let Some((idx, at)) = fix
            && let Some(l) = self.layout.borrow().as_ref()
        {
            l.fix(idx, Some(at));
        }
        if let Some(count) = newly_pinned {
            self.pinned.set(count);
        }
        self.schedule();
        if let Some(h) = hover_out {
            self.on_hover.run(h);
        }
    }

    fn pointer_up(self: &Rc<Self>, ev: &PointerEvent) {
        self.pointer_end(ev, false);
    }

    /// `pointercancel`: end the gesture without treating it as a click.
    fn pointer_cancel(self: &Rc<Self>, ev: &PointerEvent) {
        self.pointer_end(ev, true);
    }

    fn pointer_end(self: &Rc<Self>, ev: &PointerEvent, cancelled: bool) {
        let p = offset(ev);
        let id = ev.pointer_id();
        let _ = self.canvas.release_pointer_capture(id);
        let mut e = self.engine.borrow_mut();
        e.pointers.retain(|q| q.0 != id);
        let gesture = std::mem::replace(&mut e.gesture, Gesture::None);
        let mut click: Option<Option<Target>> = None;
        let mut dragged = false;
        match gesture {
            Gesture::Node {
                idx,
                dragging: false,
                ..
            } if !cancelled => click = Some(Some(Target::Node(idx))),
            Gesture::Node { dragging: true, .. } => dragged = true,
            Gesture::Pan { moved: false, .. } if !cancelled => click = Some(e.hit(p)),
            Gesture::Pinch => match e.pointers.as_slice() {
                // One finger left: carry on panning with it (never a click).
                [(_, x, y)] => {
                    let at = (*x, *y);
                    e.gesture = Gesture::Pan {
                        last: at,
                        start: at,
                        moved: true,
                    };
                }
                [] => {}
                _ => e.gesture = Gesture::Pinch,
            },
            _ => {}
        }
        let running = self.running.get_untracked();
        let still_down = e.gesture != Gesture::None;
        drop(e);
        if !still_down {
            self.set_cursor("grab");
        }
        if let Some(t) = click {
            self.select(t);
        }
        if dragged && !running {
            self.save();
        }
        self.schedule();
    }

    fn pointer_leave(self: &Rc<Self>) {
        let mut e = self.engine.borrow_mut();
        if e.gesture != Gesture::None || e.hover.is_none() {
            return;
        }
        e.hover = None;
        drop(e);
        self.schedule();
        self.on_hover.run(None);
    }

    fn wheel(self: &Rc<Self>, ev: &WheelEvent) {
        ev.prevent_default();
        let mut e = self.engine.borrow_mut();
        let f = wheel_factor(ev.delta_y(), ev.delta_mode());
        e.view
            .zoom_about(f64::from(ev.offset_x()), f64::from(ev.offset_y()), f);
        e.auto_fit = false;
        drop(e);
        self.schedule();
    }

    fn key(self: &Rc<Self>, ev: &KeyboardEvent) {
        let mut e = self.engine.borrow_mut();
        let (cx, cy) = (e.w / 2.0, e.h / 2.0);
        match ev.key().as_str() {
            "+" | "=" => e.view.zoom_about(cx, cy, 1.25),
            "-" | "_" => e.view.zoom_about(cx, cy, 0.8),
            "ArrowLeft" => e.view.pan(60.0, 0.0),
            "ArrowRight" => e.view.pan(-60.0, 0.0),
            "ArrowUp" => e.view.pan(0.0, 60.0),
            "ArrowDown" => e.view.pan(0.0, -60.0),
            "0" => {
                drop(e);
                ev.prevent_default();
                self.recentre();
                return;
            }
            "Escape" => {
                // Deselect and tell the parent; the view is untouched.
                drop(e);
                ev.prevent_default();
                self.select(None);
                return;
            }
            _ => return,
        }
        e.auto_fit = false;
        drop(e);
        ev.prevent_default();
        self.schedule();
    }

    fn draw(&self) {
        let mut guard = self.engine.borrow_mut();
        let e = &mut *guard;
        let dpr = window().device_pixel_ratio().max(1.0);
        if (dpr - e.dpr).abs() > 1e-3 {
            // Moved to a screen with another pixel ratio.
            e.dpr = dpr;
            self.canvas.set_width((e.w * dpr).round() as u32);
            self.canvas.set_height((e.h * dpr).round() as u32);
        }
        let g = &self.g;
        let _ = g.set_transform(e.dpr, 0.0, 0.0, e.dpr, 0.0, 0.0);
        g.clear_rect(0.0, 0.0, e.w, e.h);
        if !e.positioned() {
            return;
        }
        draw::scene(e, &self.g);
    }
}

/// Callbacks and signals linking the canvas glue to the component.
#[derive(Clone, Copy)]
struct Links {
    on_select: Callback<Option<String>>,
    on_hover: Callback<Option<HoverInfo>>,
    running: RwSignal<bool>,
    failed: RwSignal<bool>,
    pinned: RwSignal<usize>,
}

type Listener = (&'static str, Closure<dyn FnMut(Event)>);

/// Listener closures, observers and the shared context of one mounted view.
/// Dropping it detaches everything and terminates the worker.
struct Mounted {
    ctx: Rc<Ctx>,
    listeners: Vec<Listener>,
    resize: Option<(ResizeObserver, Closure<dyn FnMut()>)>,
    theme: Option<(MutationObserver, Closure<dyn FnMut()>)>,
}

impl Mounted {
    fn new(
        wrap: HtmlElement,
        canvas: HtmlCanvasElement,
        compact: bool,
        links: Links,
    ) -> Result<Mounted, JsValue> {
        let Links {
            on_select,
            on_hover,
            running,
            failed,
            pinned,
        } = links;
        let g: CanvasRenderingContext2d = canvas
            .get_context("2d")?
            .ok_or_else(|| JsValue::from_str("pas de contexte 2D"))?
            .dyn_into()?;
        let ctx = Rc::new(Ctx {
            engine: RefCell::new(Engine {
                model: GraphModel::default(),
                fills: Vec::new(),
                xy: Vec::new(),
                screen: Vec::new(),
                pins: Pins::default(),
                view: View::default(),
                auto_fit: true,
                grid: SpatialGrid::default(),
                grid_dirty: true,
                hover: None,
                selected: None,
                selected_id: None,
                gesture: Gesture::None,
                pointers: Vec::new(),
                palette: palette::read(),
                w: 0.0,
                h: 0.0,
                dpr: 1.0,
                key: None,
                compact,
            }),
            layout: RefCell::new(None),
            canvas,
            wrap,
            g,
            raf: Cell::new(None),
            raf_cb: RefCell::new(None),
            on_select,
            on_hover,
            running,
            failed,
            pinned,
        });
        let mut m = Mounted {
            ctx: ctx.clone(),
            listeners: Vec::new(),
            resize: None,
            theme: None,
        };

        let pointer = |f: fn(&Rc<Ctx>, &PointerEvent)| {
            let c = ctx.clone();
            Closure::<dyn FnMut(Event)>::new(move |ev: Event| f(&c, ev.unchecked_ref()))
        };
        m.listeners
            .push(("pointerdown", pointer(Ctx::pointer_down)));
        m.listeners
            .push(("pointermove", pointer(Ctx::pointer_move)));
        m.listeners.push(("pointerup", pointer(Ctx::pointer_up)));
        m.listeners
            .push(("pointercancel", pointer(Ctx::pointer_cancel)));
        let c = ctx.clone();
        m.listeners.push((
            "dblclick",
            Closure::new(move |ev: Event| c.double_click(ev.unchecked_ref())),
        ));
        let c = ctx.clone();
        m.listeners.push((
            "pointerleave",
            Closure::new(move |_: Event| c.pointer_leave()),
        ));
        let c = ctx.clone();
        m.listeners.push((
            "wheel",
            Closure::new(move |ev: Event| c.wheel(ev.unchecked_ref())),
        ));
        let c = ctx.clone();
        m.listeners.push((
            "keydown",
            Closure::new(move |ev: Event| c.key(ev.unchecked_ref())),
        ));
        // Non-passive so `wheel` can prevent the page from scrolling.
        let opts = AddEventListenerOptions::new();
        opts.set_passive(false);
        for (name, cb) in &m.listeners {
            ctx.canvas
                .add_event_listener_with_callback_and_add_event_listener_options(
                    name,
                    cb.as_ref().unchecked_ref(),
                    &opts,
                )?;
        }
        ctx.set_cursor("grab");

        let c = ctx.clone();
        let on_resize = Closure::<dyn FnMut()>::new(move || c.resize());
        let ro = ResizeObserver::new(on_resize.as_ref().unchecked_ref())?;
        ro.observe(&ctx.wrap);
        m.resize = Some((ro, on_resize));

        // Re-read the colour tokens when the theme switch flips data-theme.
        let c = ctx.clone();
        let on_theme = Closure::<dyn FnMut()>::new(move || {
            c.engine.borrow_mut().palette = palette::read();
            c.schedule();
        });
        let mo = MutationObserver::new(on_theme.as_ref().unchecked_ref())?;
        let init = MutationObserverInit::new();
        init.set_attributes(true);
        init.set_attribute_filter(&js_sys::Array::of1(&JsValue::from_str("data-theme")));
        if let Some(root) = document().document_element() {
            mo.observe_with_options(&root, &init)?;
        }
        m.theme = Some((mo, on_theme));

        ctx.resize();
        Ok(m)
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        for (name, cb) in &self.listeners {
            let _ = self
                .ctx
                .canvas
                .remove_event_listener_with_callback(name, cb.as_ref().unchecked_ref());
        }
        if let Some((ro, _)) = &self.resize {
            ro.disconnect();
        }
        if let Some((mo, _)) = &self.theme {
            mo.disconnect();
        }
        if let Some(id) = self.ctx.raf.take() {
            let _ = window().cancel_animation_frame(id);
        }
        self.ctx.raf_cb.borrow_mut().take();
        // Terminates the worker.
        self.ctx.layout.borrow_mut().take();
    }
}

/// Network graph on a canvas.
///
/// - `data`: nodes and edges (sizes, ranks, alerts come from it).
/// - `cache_key`: identifies the view (dataset + range + filters); positions
///   are saved under `localStorage["netmap:pos:<cache_key>"]` once the
///   layout settles and reused as start positions next time.
/// - `on_select`: `Some(node id)` or `Some(src→dst edge id)` on click;
///   `None` when the selection is cleared (background click, Escape).
/// - `on_hover`: what the pointer is over (`None` when nothing).
/// - `compact`: smaller variant (host page), fewer labels.
/// - `selected`: optional external selection (node or edge id) to highlight.
#[component]
pub fn GraphView(
    #[prop(into)] data: Signal<GraphResponse>,
    #[prop(into)] cache_key: Signal<String>,
    #[prop(into)] on_select: Callback<Option<String>>,
    #[prop(into)] on_hover: Callback<Option<HoverInfo>>,
    #[prop(optional)] compact: bool,
    #[prop(optional, into)] selected: Option<Signal<Option<String>>>,
) -> impl IntoView {
    let wrap = NodeRef::<Div>::new();
    let canvas = NodeRef::<Canvas>::new();
    let running = RwSignal::new(false);
    let failed = RwSignal::new(false);
    let pinned = RwSignal::new(0usize);
    let mounted: StoredValue<Option<SendWrapper<Mounted>>> = StoredValue::new(None);

    Effect::new(move |_| {
        let key = cache_key.get();
        let (Some(wrap_el), Some(canvas_el)) = (wrap.get(), canvas.get()) else {
            return;
        };
        if mounted.with_value(|m| m.is_none()) {
            let links = Links {
                on_select,
                on_hover,
                running,
                failed,
                pinned,
            };
            match Mounted::new(wrap_el.into(), canvas_el, compact, links) {
                Ok(m) => {
                    if let Some(sel) = selected {
                        m.ctx.select_id(sel.get_untracked());
                    }
                    mounted.set_value(Some(SendWrapper::new(m)));
                }
                Err(err) => {
                    leptos::logging::error!("netmap: canvas indisponible : {err:?}");
                    failed.set(true);
                    return;
                }
            }
        }
        mounted.with_value(|m| {
            if let Some(m) = m {
                data.with(|g| m.ctx.set_data(g, &key));
            }
        });
    });

    if let Some(sel) = selected {
        Effect::new(move |_| {
            let id = sel.get();
            mounted.with_value(|m| {
                if let Some(m) = m {
                    m.ctx.select_id(id);
                }
            });
        });
    }

    on_cleanup(move || {
        mounted.try_update_value(|m| m.take());
    });

    let recentre = Callback::new(move |_| {
        mounted.with_value(|m| {
            if let Some(m) = m {
                m.ctx.recentre();
            }
        });
    });

    let release_all = Callback::new(move |_| {
        mounted.with_value(|m| {
            if let Some(m) = m {
                m.ctx.release_all();
            }
        });
    });

    let class = if compact {
        "graph-view graph-view--compact"
    } else {
        "graph-view"
    };
    view! {
        <div class=class node_ref=wrap>
            <canvas
                class="graph-view__canvas"
                node_ref=canvas
                tabindex="0"
                role="img"
                aria-label="Graphe des échanges entre hôtes. Glisser pour déplacer la vue ou un nœud (il reste alors épinglé, double-clic pour le libérer), molette ou touches plus et moins pour zoomer, touche 0 pour recentrer, Échap pour désélectionner."
            ></canvas>
            <div class="graph-view__tools">
                <span class="graph-view__status" aria-live="polite">
                    {move || running.get().then_some("Calcul de la disposition…")}
                </span>
                <Show when=move || { pinned.get() > 0 }>
                    <Button variant=ButtonVariant::Ghost size=Size::Sm on_click=release_all>
                        "Libérer toutes les positions"
                    </Button>
                </Show>
                <Button variant=ButtonVariant::Outline size=Size::Sm on_click=recentre>
                    "Recentrer"
                </Button>
            </div>
            <Show when=move || failed.get()>
                <p class="graph-view__error" role="alert">
                    "Le calcul de la disposition a échoué. Recharger la page pour réessayer."
                </p>
            </Show>
        </div>
    }
}
