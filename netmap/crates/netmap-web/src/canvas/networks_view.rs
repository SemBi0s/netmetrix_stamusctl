//! `NetworksView`: the Networks dashboard drawn with Canvas 2D.
//!
//! Thin browser glue over the pure [`Scene`]: canvas sizing (device-pixel-
//! ratio aware), pointer, wheel and keyboard input, drawing on demand (rAF
//! only when something changed). What is drawn and what a click hits is
//! decided by `networks_scene` and `networks_geom` (natively tested). The
//! keyboard path is the side panel, which lists the same groups and hosts as
//! links.

use super::networks_scene::{NetPick, Scene};
use super::palette::{self, Palette};
use super::view::{View, size_scale, wheel_factor};
use leptos::html::{Canvas, Div};
use leptos::prelude::*;
use nmx_ds::{Button, ButtonVariant, Size};
use send_wrapper::SendWrapper;
use std::cell::{Cell, RefCell};
use std::f64::consts::TAU;
use std::rc::Rc;
use wasm_bindgen::prelude::*;
use web_sys::{
    AddEventListenerOptions, CanvasRenderingContext2d, Event, HtmlCanvasElement, HtmlElement,
    KeyboardEvent, MutationObserver, MutationObserverInit, PointerEvent, ResizeObserver,
    WheelEvent,
};

/// Hit tolerance around links and hosts, in CSS pixels.
const HIT_TOL_PX: f64 = 3.0;
/// Movement (CSS px) before a press becomes a pan instead of a click.
const DRAG_THRESHOLD_PX: f64 = 3.0;
/// Hosts labelled even when not ranked, alerted or hovered (small groups).
const LABEL_ALL_UP_TO: usize = 25;
const ALERT_WORD: &str = "Alerte";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Gesture {
    None,
    Pan {
        last: (f64, f64),
        start: (f64, f64),
        moved: bool,
    },
    Pinch,
}

struct Engine {
    scene: Scene,
    key: Option<String>,
    view: View,
    /// Keep the scene framed until the user pans or zooms.
    auto_fit: bool,
    hover: Option<NetPick>,
    selected: Option<String>,
    gesture: Gesture,
    pointers: Vec<(i32, f64, f64)>,
    palette: Palette,
    w: f64,
    h: f64,
    dpr: f64,
}

impl Engine {
    fn fit(&mut self) {
        if let Some(b) = self.scene.bounds() {
            self.view = View::fit(b, self.w, self.h);
        }
    }

    fn hit(&self, p: (f64, f64)) -> Option<NetPick> {
        let s = self.view.scale;
        let (wx, wy) = self.view.to_world(p.0, p.1);
        let k = size_scale(self.view.zoom()) / s;
        self.scene.hit((wx, wy), k, HIT_TOL_PX / s)
    }
}

struct Ctx {
    engine: RefCell<Engine>,
    canvas: HtmlCanvasElement,
    wrap: HtmlElement,
    g: CanvasRenderingContext2d,
    raf: Cell<Option<i32>>,
    raf_cb: RefCell<Option<Closure<dyn FnMut()>>>,
    on_pick: Callback<Option<NetPick>>,
    on_escape: Callback<()>,
    on_hover: Callback<Option<NetPick>>,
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
        // Resizing cleared the backing store: redraw now.
        self.draw();
    }

    /// New scene. A new `key` (overview <-> a group) reframes it; a refresh
    /// of the same view keeps the user's pan and zoom.
    fn set_scene(self: &Rc<Self>, scene: Scene, key: &str) {
        let mut e = self.engine.borrow_mut();
        let same = e.key.as_deref() == Some(key);
        if same && scene == e.scene {
            return;
        }
        e.scene = scene;
        e.hover = None;
        e.gesture = Gesture::None;
        e.pointers.clear();
        if !same {
            e.auto_fit = true;
            e.key = Some(key.to_string());
        }
        if e.auto_fit {
            e.fit();
        }
        drop(e);
        self.on_hover.run(None);
        self.schedule();
    }

    fn set_selected(self: &Rc<Self>, id: Option<String>) {
        let mut e = self.engine.borrow_mut();
        if e.selected == id {
            return;
        }
        e.selected = id;
        drop(e);
        self.schedule();
    }

    fn recentre(self: &Rc<Self>) {
        let mut e = self.engine.borrow_mut();
        e.fit();
        e.auto_fit = true;
        drop(e);
        self.schedule();
    }

    fn pointer_down(self: &Rc<Self>, ev: &PointerEvent) {
        if ev.pointer_type() == "mouse" && ev.button() != 0 {
            return;
        }
        let _ = self.canvas.set_pointer_capture(ev.pointer_id());
        let p = offset(ev);
        let mut e = self.engine.borrow_mut();
        let id = ev.pointer_id();
        e.pointers.retain(|q| q.0 != id);
        e.pointers.push((id, p.0, p.1));
        e.gesture = if e.pointers.len() >= 2 {
            Gesture::Pinch
        } else {
            Gesture::Pan {
                last: p,
                start: p,
                moved: false,
            }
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
            Gesture::Pinch => return,
            Gesture::Pan { last, start, moved } => {
                if !(moved || dist(p, start) >= DRAG_THRESHOLD_PX) {
                    return;
                }
                e.view.pan(p.0 - last.0, p.1 - last.1);
                e.auto_fit = false;
                e.gesture = Gesture::Pan {
                    last: p,
                    start,
                    moved: true,
                };
            }
            Gesture::None => {
                let t = e.hit(p);
                if t == e.hover {
                    return;
                }
                e.hover = t.clone();
                drop(e);
                self.set_cursor(if t.is_some() { "pointer" } else { "grab" });
                self.on_hover.run(t);
                self.schedule();
                return;
            }
        }
        drop(e);
        self.schedule();
    }

    fn pointer_end(self: &Rc<Self>, ev: &PointerEvent, cancelled: bool) {
        let p = offset(ev);
        let id = ev.pointer_id();
        let _ = self.canvas.release_pointer_capture(id);
        let mut e = self.engine.borrow_mut();
        e.pointers.retain(|q| q.0 != id);
        let gesture = std::mem::replace(&mut e.gesture, Gesture::None);
        let mut click: Option<Option<NetPick>> = None;
        match gesture {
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
        let still_down = e.gesture != Gesture::None;
        drop(e);
        if !still_down {
            self.set_cursor("grab");
        }
        if let Some(pick) = click {
            self.on_pick.run(pick);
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
                drop(e);
                ev.prevent_default();
                self.on_escape.run(());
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
        let mut e = self.engine.borrow_mut();
        let dpr = window().device_pixel_ratio().max(1.0);
        if (dpr - e.dpr).abs() > 1e-3 {
            e.dpr = dpr;
            self.canvas.set_width((e.w * dpr).round() as u32);
            self.canvas.set_height((e.h * dpr).round() as u32);
        }
        let g = &self.g;
        let _ = g.set_transform(e.dpr, 0.0, 0.0, e.dpr, 0.0, 0.0);
        g.clear_rect(0.0, 0.0, e.w, e.h);
        paint(&e, g);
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
fn paint(e: &Engine, g: &CanvasRenderingContext2d) {
    let pal = &e.palette;
    let view = e.view;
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
        if x > e.w || y > e.h || x + w < 0.0 || y + h < 0.0 {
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
        if p.0 < -40.0 || p.1 < -10.0 || p.0 > e.w + 40.0 || p.1 > e.h + 10.0 {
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
        if p.0 + r < 0.0 || p.1 + r < 0.0 || p.0 - r > e.w || p.1 - r > e.h {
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

type Listener = (&'static str, Closure<dyn FnMut(Event)>);

/// Listener closures, observers and shared context of one mounted view.
/// Dropping it detaches everything.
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
        on_pick: Callback<Option<NetPick>>,
        on_escape: Callback<()>,
        on_hover: Callback<Option<NetPick>>,
    ) -> Result<Mounted, JsValue> {
        let g: CanvasRenderingContext2d = canvas
            .get_context("2d")?
            .ok_or_else(|| JsValue::from_str("pas de contexte 2D"))?
            .dyn_into()?;
        let ctx = Rc::new(Ctx {
            engine: RefCell::new(Engine {
                scene: Scene::default(),
                key: None,
                view: View::default(),
                auto_fit: true,
                hover: None,
                selected: None,
                gesture: Gesture::None,
                pointers: Vec::new(),
                palette: palette::read(),
                w: 0.0,
                h: 0.0,
                dpr: 1.0,
            }),
            canvas,
            wrap,
            g,
            raf: Cell::new(None),
            raf_cb: RefCell::new(None),
            on_pick,
            on_escape,
            on_hover,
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
        m.listeners.push((
            "pointerup",
            pointer(|c: &Rc<Ctx>, ev: &PointerEvent| c.pointer_end(ev, false)),
        ));
        m.listeners.push((
            "pointercancel",
            pointer(|c: &Rc<Ctx>, ev: &PointerEvent| c.pointer_end(ev, true)),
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
                m.ctx.recentre();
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
