//! `NetworksView`: the Networks dashboard drawn with Canvas 2D.
//!
//! Thin browser glue over the pure [`Scene`]; the canvas plumbing (sizing,
//! DPR, pointer/wheel/keyboard gestures, rAF only when something changed,
//! theme, teardown) is the shared [`engine`](super::engine). What is drawn
//! and what a click hits is decided by `networks_scene` and `networks_geom`
//! (natively tested). The keyboard path is the side panel, which lists the
//! same groups and hosts as links.

use super::engine::{self, Handler, Host, Stage, Surface, probe};
use super::networks_scene::{NetPick, Scene};
use super::palette::Palette;
use super::view::{Bounds, View, size_scale};
use leptos::html::{Canvas, Div};
use leptos::prelude::*;
use nmx_ds::{Button, ButtonVariant, Size};
use send_wrapper::SendWrapper;
use std::cell::RefCell;
use std::f64::consts::TAU;
use std::rc::Rc;
use wasm_bindgen::prelude::*;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement, HtmlElement};

/// Hosts labelled even when not ranked, alerted or hovered (small groups).
const LABEL_ALL_UP_TO: usize = 25;
const ALERT_WORD: &str = "Alerte";

/// The open scene, its key, hover and selection.
struct Net {
    scene: Scene,
    key: Option<String>,
    hover: Option<NetPick>,
    selected: Option<String>,
}

struct Ctx {
    surf: Surface,
    net: RefCell<Net>,
    on_pick: Callback<Option<NetPick>>,
    on_escape: Callback<()>,
    on_hover: Callback<Option<NetPick>>,
}

impl Ctx {
    fn hit(&self, view: &View, p: (f64, f64)) -> Option<NetPick> {
        let (w, k, tol) = probe(view, p);
        self.net.borrow().scene.hit(w, k, tol)
    }

    /// New scene. A new `key` (overview <-> a group) reframes it; a refresh
    /// of the same view keeps the user's pan and zoom.
    fn set_scene(&self, scene: Scene, key: &str) {
        let mut e = self.net.borrow_mut();
        let same = e.key.as_deref() == Some(key);
        if same && scene == e.scene {
            return;
        }
        e.scene = scene;
        e.hover = None;
        let mut st = self.surf.st.borrow_mut();
        st.reset_gesture();
        if !same {
            st.auto_fit = true;
            e.key = Some(key.to_string());
        }
        if st.auto_fit {
            st.fit(e.scene.bounds());
        }
        drop(st);
        drop(e);
        self.on_hover.run(None);
        self.surf.schedule();
    }

    fn set_selected(&self, id: Option<String>) {
        let mut e = self.net.borrow_mut();
        if e.selected == id {
            return;
        }
        e.selected = id;
        drop(e);
        self.surf.schedule();
    }
}

impl Host for Ctx {
    fn surface(&self) -> &Surface {
        &self.surf
    }

    fn bounds(&self) -> Option<Bounds> {
        self.net.borrow().scene.bounds()
    }

    fn paint(&self, st: &Stage, g: &CanvasRenderingContext2d) {
        paint(&self.net.borrow(), st, g);
    }
}

impl Handler for Ctx {
    fn hover(&self, view: View, p: (f64, f64)) {
        let t = self.hit(&view, p);
        let mut e = self.net.borrow_mut();
        if t == e.hover {
            return;
        }
        e.hover = t.clone();
        drop(e);
        self.surf
            .set_cursor(if t.is_some() { "pointer" } else { "grab" });
        self.on_hover.run(t);
        self.surf.schedule();
    }

    fn leave(&self) {
        let mut e = self.net.borrow_mut();
        if e.hover.is_none() {
            return;
        }
        e.hover = None;
        drop(e);
        self.surf.schedule();
        self.on_hover.run(None);
    }

    fn click(&self, view: View, p: (f64, f64), _item: Option<usize>) {
        self.on_pick.run(self.hit(&view, p));
    }

    fn escape(&self) {
        self.on_escape.run(());
    }
}

/// `text` shortened with an ellipsis to fit `max_w` CSS pixels.
fn fit_text(g: &CanvasRenderingContext2d, text: &str, max_w: f64) -> String {
    let width = |s: &str| g.measure_text(s).map(|m| m.width()).unwrap_or(0.0);
    if width(text) <= max_w {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let s: String = chars.iter().collect::<String>() + "…";
        if width(&s) <= max_w {
            return s;
        }
    }
    String::new()
}

/// Text with a halo so it stays readable over links.
fn halo_text(
    g: &CanvasRenderingContext2d,
    pal: &Palette,
    text: &str,
    x: f64,
    y: f64,
    colour: &str,
) {
    g.set_line_width(3.0);
    g.set_line_join("round");
    g.set_stroke_style_str(&pal.halo);
    let _ = g.stroke_text(text, x, y);
    g.set_fill_style_str(colour);
    let _ = g.fill_text(text, x, y);
}

/// One frame. All coordinates below the transform are CSS pixels.
fn paint(e: &Net, st: &Stage, g: &CanvasRenderingContext2d) {
    let pal = &st.palette;
    let view = st.view;
    let ss = size_scale(view.zoom());
    let s = |p: (f64, f64)| view.to_screen(p.0, p.1);
    let scene = &e.scene;
    let is_hover = |id: &str| e.hover.as_ref().is_some_and(|h| h.id() == id);
    let is_sel = |id: &str| e.selected.as_deref() == Some(id);

    // Inter-group links under the boxes (a crossed box hides the curve).
    g.set_line_cap("round");
    for l in &scene.links {
        let (a, c, b) = (s(l.p0), s(l.c), s(l.p1));
        let colour = if is_sel(&l.id) {
            &pal.accent
        } else if is_hover(&l.id) {
            &pal.strong
        } else {
            &pal.edge
        };
        let w = (l.width * ss).max(0.5);
        g.set_global_alpha(0.75);
        g.set_stroke_style_str(colour);
        g.set_line_width(w);
        g.begin_path();
        g.move_to(a.0, a.1);
        g.quadratic_curve_to(c.0, c.1, b.0, b.1);
        g.stroke();
        // Arrow head: the curve is directed.
        let ang = (b.1 - c.1).atan2(b.0 - c.0);
        let len = 6.0 + w;
        g.set_fill_style_str(colour);
        g.begin_path();
        g.move_to(b.0, b.1);
        g.line_to(b.0 - len * (ang - 0.4).cos(), b.1 - len * (ang - 0.4).sin());
        g.line_to(b.0 - len * (ang + 0.4).cos(), b.1 - len * (ang + 0.4).sin());
        g.close_path();
        g.fill();
        g.set_global_alpha(1.0);
    }

    // Boxes: opaque card, dashed border-default outline, label, volume.
    let dash = js_sys::Array::of2(&JsValue::from(6.0), &JsValue::from(4.0));
    for b in &scene.boxes {
        let (p0, p1) = (
            s((b.rect.x, b.rect.y)),
            s((b.rect.x + b.rect.w, b.rect.y + b.rect.h)),
        );
        let (x, y, w, h) = (p0.0, p0.1, p1.0 - p0.0, p1.1 - p0.1);
        if x > st.w || y > st.h || x + w < 0.0 || y + h < 0.0 {
            continue;
        }
        g.set_fill_style_str(&pal.halo);
        g.fill_rect(x, y, w, h);
        let active = is_sel(&b.id) || is_hover(&b.id);
        if active {
            let _ = g.set_line_dash(&js_sys::Array::new());
            g.set_stroke_style_str(if is_sel(&b.id) {
                &pal.accent
            } else {
                &pal.strong
            });
            g.set_line_width(2.0);
        } else {
            let _ = g.set_line_dash(&dash);
            g.set_stroke_style_str(&pal.border);
            g.set_line_width(1.5);
        }
        g.stroke_rect(x, y, w, h);
        let _ = g.set_line_dash(&js_sys::Array::new());
        if w > 60.0 {
            g.set_text_align("left");
            g.set_text_baseline("alphabetic");
            g.set_font(&format!("600 13px {}", pal.font_body));
            g.set_fill_style_str(&pal.strong);
            let text = fit_text(g, &b.label, w - 20.0);
            let _ = g.fill_text(&text, x + 10.0, y + 20.0);
            if !scene.drill && h > 70.0 {
                g.set_font(&format!("12px {}", pal.font_mono));
                g.set_fill_style_str(&pal.internal);
                let _ = g.fill_text(&b.volume, x + 10.0, y + 40.0);
            }
        }
    }

    // Link labels (mono), on top of boxes where they are free.
    g.set_text_align("center");
    g.set_text_baseline("middle");
    g.set_font(&format!("11px {}", pal.font_mono));
    for l in &scene.links {
        let p = s(l.label_pos);
        if p.0 < -40.0 || p.1 < -10.0 || p.0 > st.w + 40.0 || p.1 > st.h + 10.0 {
            continue;
        }
        halo_text(g, pal, &l.volume, p.0, p.1, &pal.label);
    }

    // Hosts of the open group.
    let host_pos: Vec<(f64, f64)> = scene.hosts.iter().map(|h| s(h.pos)).collect();
    g.set_global_alpha(0.55);
    for l in &scene.host_links {
        let colour = if is_sel(&l.id) {
            &pal.accent
        } else if is_hover(&l.id) {
            &pal.strong
        } else {
            &pal.edge
        };
        g.set_stroke_style_str(colour);
        g.set_line_width((f64::from(l.width) * ss).max(0.4));
        let (a, b) = (host_pos[l.a], host_pos[l.b]);
        g.begin_path();
        g.move_to(a.0, a.1);
        g.line_to(b.0, b.1);
        g.stroke();
    }
    g.set_global_alpha(1.0);
    let label_all = scene.hosts.len() <= LABEL_ALL_UP_TO;
    for (h, p) in scene.hosts.iter().zip(&host_pos) {
        let r = f64::from(h.radius) * ss;
        if p.0 + r < 0.0 || p.1 + r < 0.0 || p.0 - r > st.w || p.1 - r > st.h {
            continue;
        }
        g.begin_path();
        let _ = g.arc(p.0, p.1, r, 0.0, TAU);
        g.set_fill_style_str(pal.fill(h.fill));
        g.fill();
        g.set_line_width(1.0);
        g.set_stroke_style_str(&pal.halo);
        g.stroke();
        if h.alerted {
            // Dashed crit ring (shape cue) plus the word "Alerte" below.
            let _ = g.set_line_dash(&js_sys::Array::of2(
                &JsValue::from(4.0),
                &JsValue::from(3.0),
            ));
            g.set_stroke_style_str(&pal.crit);
            g.set_line_width(2.0);
            g.begin_path();
            let _ = g.arc(p.0, p.1, r + 3.0, 0.0, TAU);
            g.stroke();
            let _ = g.set_line_dash(&js_sys::Array::new());
        }
        for (on, colour, width, gap) in [
            (is_hover(&h.id), &pal.strong, 1.5, 2.0),
            (is_sel(&h.id), &pal.accent, 3.0, 4.5),
        ] {
            if on {
                g.set_stroke_style_str(colour);
                g.set_line_width(width);
                g.begin_path();
                let _ = g.arc(p.0, p.1, r + gap, 0.0, TAU);
                g.stroke();
            }
        }
    }
    g.set_text_align("center");
    g.set_text_baseline("top");
    g.set_font(&format!("11px {}", pal.font_body));
    for (h, p) in scene.hosts.iter().zip(&host_pos) {
        let focus = is_hover(&h.id) || is_sel(&h.id);
        if !(label_all || h.rank.is_some() || h.alerted || focus) {
            continue;
        }
        let r = f64::from(h.radius) * ss;
        let mut text = h.label.clone();
        if let Some(rank) = h.rank {
            text = format!("#{rank} {text}");
        }
        if h.alerted {
            text = format!("{text} · {ALERT_WORD}");
        }
        let colour = if h.alerted { &pal.crit } else { &pal.label };
        halo_text(g, pal, &text, p.0, p.1 + r + 5.0, colour);
    }
}

/// The view's context and its engine mount; dropping it detaches every
/// listener and observer.
struct Mounted {
    ctx: Rc<Ctx>,
    _engine: engine::Mounted,
}

impl Mounted {
    fn new(
        wrap: HtmlElement,
        canvas: HtmlCanvasElement,
        on_pick: Callback<Option<NetPick>>,
        on_escape: Callback<()>,
        on_hover: Callback<Option<NetPick>>,
    ) -> Result<Mounted, JsValue> {
        let ctx = Rc::new(Ctx {
            surf: Surface::new(wrap, canvas)?,
            net: RefCell::new(Net {
                scene: Scene::default(),
                key: None,
                hover: None,
                selected: None,
            }),
            on_pick,
            on_escape,
            on_hover,
        });
        let m = engine::mount(ctx.clone(), false)?;
        Ok(Mounted { ctx, _engine: m })
    }
}

/// Networks canvas.
///
/// - `scene`: what to draw (overview or one open group).
/// - `scene_key`: identifies the view (`overview` or the group id); a new
///   key reframes, the same key keeps the user's pan and zoom.
/// - `label`: accessible description of the canvas.
/// - `on_pick`: click result; `None` for the background.
/// - `on_escape`: Escape pressed on the canvas.
/// - `on_hover`: what the pointer is over.
/// - `selected`: id (group, link or host) to highlight.
#[component]
pub fn NetworksView(
    #[prop(into)] scene: Signal<Scene>,
    #[prop(into)] scene_key: Signal<String>,
    #[prop(into)] label: Signal<String>,
    #[prop(into)] on_pick: Callback<Option<NetPick>>,
    #[prop(into)] on_escape: Callback<()>,
    #[prop(into)] on_hover: Callback<Option<NetPick>>,
    #[prop(optional, into)] selected: Option<Signal<Option<String>>>,
) -> impl IntoView {
    let wrap = NodeRef::<Div>::new();
    let canvas = NodeRef::<Canvas>::new();
    let failed = RwSignal::new(false);
    let mounted: StoredValue<Option<SendWrapper<Mounted>>> = StoredValue::new(None);

    Effect::new(move |_| {
        let key = scene_key.get();
        let (Some(wrap_el), Some(canvas_el)) = (wrap.get(), canvas.get()) else {
            return;
        };
        if mounted.with_value(|m| m.is_none()) {
            match Mounted::new(wrap_el.into(), canvas_el, on_pick, on_escape, on_hover) {
                Ok(m) => {
                    if let Some(sel) = selected {
                        m.ctx.set_selected(sel.get_untracked());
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
        let sc = scene.get();
        mounted.with_value(|m| {
            if let Some(m) = m {
                m.ctx.set_scene(sc, &key);
            }
        });
    });

    if let Some(sel) = selected {
        Effect::new(move |_| {
            let id = sel.get();
            mounted.with_value(|m| {
                if let Some(m) = m {
                    m.ctx.set_selected(id);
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

    view! {
        <div class="graph-view networks-view" node_ref=wrap>
            <canvas
                class="graph-view__canvas"
                node_ref=canvas
                tabindex="0"
                role="img"
                aria-label=move || label.get()
            ></canvas>
            <div class="graph-view__tools">
                <Button variant=ButtonVariant::Outline size=Size::Sm on_click=recentre>
                    "Recentrer"
                </Button>
            </div>
            <Show when=move || failed.get()>
                <p class="graph-view__error" role="alert">
                    "Le canvas n'est pas disponible dans ce navigateur."
                </p>
            </Show>
        </div>
    }
}
