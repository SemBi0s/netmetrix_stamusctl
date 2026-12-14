//! `GraphView`: the network graph drawn with Canvas 2D.
//!
//! The force layout runs in a Web Worker (`worker_bridge`); the canvas
//! plumbing (sizing, DPR, pointer/wheel/keyboard gestures, rAF, theme,
//! teardown) is the shared [`engine`](super::engine). This file is the
//! graph's own part: data and saved positions, hit-testing, selection,
//! node drag-to-pin, and drawing (`draw`). Every decision (transform,
//! hit-testing, label culling, colours, persistence format) is made by the
//! pure, natively tested modules next to it.

mod draw;

use super::engine::{self, Handler, Host, Stage, Surface, probe};
use super::hit::{SpatialGrid, hit_edge, hit_node};
use super::model::{Fill, GraphModel};
use super::pins::Pins;
use super::protocol::seed_for;
use super::store;
use super::view::{Bounds, View};
use super::worker_bridge::{LayoutEvent, LayoutHandle};
use leptos::html::{Canvas, Div};
use leptos::prelude::*;
use netmap_types::GraphResponse;
use nmx_ds::{Button, ButtonVariant, Size};
use send_wrapper::SendWrapper;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use wasm_bindgen::prelude::*;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement, HtmlElement};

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

/// The graph scene: model, positions, pins, hover and selection.
struct Graph {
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
    grid: SpatialGrid,
    grid_dirty: bool,
    hover: Option<Target>,
    selected: Option<Target>,
    /// Selected id, kept across data refreshes.
    selected_id: Option<String>,
    key: Option<String>,
    compact: bool,
}

impl Graph {
    fn positioned(&self) -> bool {
        !self.model.nodes.is_empty() && self.xy.len() == 2 * self.model.nodes.len()
    }

    fn hit(&mut self, view: &View, p: (f64, f64)) -> Option<Target> {
        if !self.positioned() {
            return None;
        }
        if self.grid_dirty {
            self.grid = SpatialGrid::build(&self.xy);
            self.grid_dirty = false;
        }
        // `k`: CSS px at zoom 1× → world units.
        let ((wx, wy), k, tol) = probe(view, p);
        let (wx, wy, k, tol) = (wx as f32, wy as f32, k as f32, tol as f32);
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

/// Shared state behind every listener. Closures hold only a `Weak` to it,
/// so dropping the mounted view frees everything.
struct Ctx {
    surf: Surface,
    graph: RefCell<Graph>,
    layout: RefCell<Option<LayoutHandle>>,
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

impl Host for Ctx {
    fn surface(&self) -> &Surface {
        &self.surf
    }

    fn bounds(&self) -> Option<Bounds> {
        Bounds::of(&self.graph.borrow().xy)
    }

    fn paint(&self, st: &Stage, g: &CanvasRenderingContext2d) {
        let mut e = self.graph.borrow_mut();
        if e.positioned() {
            draw::scene(&mut e, st, g);
        }
    }

    fn teardown(&self) {
        // Terminates the worker.
        self.layout.borrow_mut().take();
    }
}

impl Handler for Ctx {
    fn press(&self, view: View, p: (f64, f64), single: bool) -> Option<(usize, (f64, f64))> {
        // Hide the tooltip while a gesture is in progress.
        let had_hover = self.graph.borrow_mut().hover.take().is_some();
        if had_hover {
            self.on_hover.run(None);
            self.surf.schedule();
        }
        if !single {
            return None;
        }
        let mut e = self.graph.borrow_mut();
        match e.hit(&view, p) {
            Some(Target::Node(i)) => {
                let (wx, wy) = view.to_world(p.0, p.1);
                Some((
                    i,
                    (f64::from(e.xy[2 * i]) - wx, f64::from(e.xy[2 * i + 1]) - wy),
                ))
            }
            _ => None,
        }
    }

    fn hover(&self, view: View, p: (f64, f64)) {
        let mut e = self.graph.borrow_mut();
        let t = e.hit(&view, p);
        let mut hover_out: Option<Option<HoverInfo>> = None;
        if t != e.hover {
            e.hover = t;
            self.surf
                .set_cursor(if t.is_some() { "pointer" } else { "grab" });
            if t.is_none() {
                hover_out = Some(None);
            }
        }
        if let Some(t) = t {
            // The tooltip follows the pointer.
            hover_out = Some(Some(e.hover_info(t, p)));
        }
        drop(e);
        // Nothing hovered and nothing changed: no redraw.
        if let Some(h) = hover_out {
            self.surf.schedule();
            self.on_hover.run(h);
        }
    }

    fn leave(&self) {
        let mut e = self.graph.borrow_mut();
        if e.hover.is_none() {
            return;
        }
        e.hover = None;
        drop(e);
        self.surf.schedule();
        self.on_hover.run(None);
    }

    fn drag(&self, idx: usize, at: (f64, f64)) {
        let at = (at.0 as f32, at.1 as f32);
        let mut e = self.graph.borrow_mut();
        if !(e.positioned() && finite(at)) {
            return;
        }
        let was_pinned = e.pins.get(idx).is_some();
        e.xy[2 * idx] = at.0;
        e.xy[2 * idx + 1] = at.1;
        e.pins.pin(idx, at);
        e.grid_dirty = true;
        let count = e.pins.count();
        drop(e);
        if let Some(l) = self.layout.borrow().as_ref() {
            l.fix(idx, Some(at));
        }
        if !was_pinned {
            self.pinned.set(count);
        }
    }

    fn click(&self, view: View, p: (f64, f64), item: Option<usize>) {
        let t = match item {
            Some(i) => Some(Target::Node(i)),
            None => self.graph.borrow_mut().hit(&view, p),
        };
        self.select(t);
    }

    fn busy(&self) -> bool {
        // The layout saves positions itself when it settles.
        self.running.get_untracked()
    }

    fn persist(&self) {
        self.save();
    }

    fn double_click(&self, view: View, p: (f64, f64)) {
        let hit = self.graph.borrow_mut().hit(&view, p);
        if let Some(Target::Node(i)) = hit {
            self.unpin(i);
        }
    }

    fn escape(&self) {
        // Deselect and tell the parent; the view is untouched.
        self.select(None);
    }

    fn follow_after_recentre(&self) -> bool {
        // Keep following a layout that is still running.
        self.running.get_untracked()
    }
}

impl Ctx {
    fn set_data(self: &Rc<Self>, g: &GraphResponse, key: &str) {
        let model = GraphModel::from_response(g);
        let n = model.nodes.len();
        let mut e = self.graph.borrow_mut();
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
        e.selected = e.selected_id.clone().and_then(|id| e.find_id(&id));
        {
            let mut st = self.surf.st.borrow_mut();
            st.reset_gesture();
            if !same_key {
                st.auto_fit = true;
            }
            if st.auto_fit && !e.xy.is_empty() {
                st.fit(Bounds::of(&e.xy));
            }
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
            self.surf.schedule();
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
        self.surf.schedule();
    }

    fn on_layout(self: &Rc<Self>, ev: LayoutEvent) {
        match ev {
            LayoutEvent::Positions { xy, .. } => {
                let mut e = self.graph.borrow_mut();
                if xy.len() != 2 * e.model.nodes.len() {
                    return;
                }
                let eng = &mut *e;
                eng.xy = xy;
                // The page is the source of truth for pinned nodes (a frame
                // may predate the latest drag).
                eng.pins.apply(&mut eng.xy);
                eng.grid_dirty = true;
                let mut st = self.surf.st.borrow_mut();
                if st.auto_fit {
                    st.fit(Bounds::of(&eng.xy));
                }
                drop(st);
                drop(e);
                self.surf.schedule();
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
                // `set_data` creates a fresh worker. A task, not a leaked
                // timer closure.
                let weak = Rc::downgrade(self);
                wasm_bindgen_futures::spawn_local(async move {
                    if let Some(c) = weak.upgrade() {
                        let dead = c.layout.borrow().as_ref().is_some_and(LayoutHandle::failed);
                        if dead {
                            c.layout.borrow_mut().take();
                        }
                    }
                });
            }
        }
    }

    fn save(&self) {
        let e = self.graph.borrow();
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

    fn select_id(&self, id: Option<String>) {
        let mut e = self.graph.borrow_mut();
        e.selected = id.as_deref().and_then(|id| e.find_id(id));
        e.selected_id = id;
        drop(e);
        self.surf.schedule();
    }

    /// Selects `t` (`None` = deselect) and tells the parent. Deselecting
    /// when nothing is selected stays silent.
    fn select(&self, t: Option<Target>) {
        let mut e = self.graph.borrow_mut();
        e.selected = t;
        let id = t.map(|t| e.target_id(t));
        let was = std::mem::replace(&mut e.selected_id, id.clone());
        drop(e);
        self.surf.schedule();
        if id.is_some() || was.is_some() {
            self.on_select.run(id);
        }
    }

    /// Releases node `i` if it is pinned.
    fn unpin(&self, i: usize) {
        let mut e = self.graph.borrow_mut();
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
        self.surf.schedule();
    }

    /// "Libérer toutes les positions".
    fn release_all(&self) {
        let released = self.graph.borrow_mut().pins.clear();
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
        self.surf.schedule();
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

/// The view's context and its engine mount. Dropping it detaches every
/// listener and observer and terminates the worker.
struct Mounted {
    ctx: Rc<Ctx>,
    _engine: engine::Mounted,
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
        let ctx = Rc::new(Ctx {
            surf: Surface::new(wrap, canvas)?,
            graph: RefCell::new(Graph {
                model: GraphModel::default(),
                fills: Vec::new(),
                xy: Vec::new(),
                screen: Vec::new(),
                pins: Pins::default(),
                grid: SpatialGrid::default(),
                grid_dirty: true,
                hover: None,
                selected: None,
                selected_id: None,
                key: None,
                compact,
            }),
            layout: RefCell::new(None),
            on_select,
            on_hover,
            running,
            failed,
            pinned,
        });
        let m = engine::mount(ctx.clone(), true)?;
        Ok(Mounted { ctx, _engine: m })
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
                engine::recentre(&*m.ctx);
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
            {move || {
                data.with(super::model::edges_note)
                    .map(|(shown, total)| {
                        view! {
                            <p class="graph-view__note">
                                <span class="mono">{shown}</span>
                                " liens affichés sur "
                                <span class="mono">{total}</span>
                                " (les plus volumineux)"
                            </p>
                        }
                    })
            }}
            <Show when=move || failed.get()>
                <p class="graph-view__error" role="alert">
                    "Le calcul de la disposition a échoué. Nouvel essai à la prochaine mise à jour des données."
                </p>
            </Show>
        </div>
    }
}
