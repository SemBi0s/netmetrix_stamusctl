//! Canvas engine shared by `GraphView` and `NetworksView`.
//!
//! Everything both views need around their own scene lives here, once:
//!
//! - [`Stage`] (pure, natively tested): viewport (fit, pan, zoom about the
//!   cursor, auto-fit), the pointer/gesture state machine (pan, pinch with
//!   hand-back to a one-finger pan, item drag, click vs drag threshold,
//!   `pointercancel`), wheel and keyboard mapping, canvas size and DPR.
//! - [`Surface`] + [`mount`] (web glue): canvas sizing (device-pixel-ratio
//!   aware) with a `ResizeObserver`, rAF scheduling only when dirty, the
//!   palette read from the CSS tokens and re-read by a `MutationObserver` on
//!   `data-theme`, and the listeners. Dropping [`Mounted`] removes every
//!   listener, disconnects both observers and cancels a pending frame; every
//!   closure holds only a `Weak` to the view.
//!
//! A view implements [`Host`]: its scene, drawing and hit-testing, plus what
//! a click, hover, drag or Escape means for it.

use super::palette::{self, Palette};
use super::view::{Bounds, View, size_scale, wheel_factor};
use leptos::prelude::{document, window};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use wasm_bindgen::prelude::*;
use web_sys::{
    AddEventListenerOptions, CanvasRenderingContext2d, Event, HtmlCanvasElement, HtmlElement,
    KeyboardEvent, MouseEvent, MutationObserver, MutationObserverInit, PointerEvent,
    ResizeObserver, WheelEvent,
};

/// Hit tolerance around items, in CSS pixels.
pub const HIT_TOL_PX: f64 = 3.0;
/// Movement (CSS px) before a press becomes a drag (pan or item) instead of
/// a click.
pub const DRAG_THRESHOLD_PX: f64 = 3.0;
/// Keyboard zoom step and pan distance (CSS px).
const KEY_ZOOM: f64 = 1.25;
const KEY_PAN: f64 = 60.0;

type Pt = (f64, f64);

fn dist(a: Pt, b: Pt) -> f64 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

/// World point under screen point `p`, and the CSS px → world factors for
/// sizes given at zoom 1× (`k`) and for the hit tolerance (`tol`).
pub fn probe(view: &View, p: Pt) -> (Pt, f64, f64) {
    let s = view.scale;
    (
        view.to_world(p.0, p.1),
        size_scale(view.zoom()) / s,
        HIT_TOL_PX / s,
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    None,
    Pan {
        last: Pt,
        start: Pt,
        moved: bool,
    },
    /// An item pressed (graph node); a drag once past the threshold.
    Grab {
        idx: usize,
        /// Item centre minus pointer, in world units.
        grab: Pt,
        start: Pt,
        dragging: bool,
    },
    Pinch,
}

/// What a `pointermove` did.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Move {
    /// Nothing to redraw (below the threshold, or a lone pinch finger).
    Idle,
    /// The view moved (pan or pinch).
    View,
    /// Item `idx` dragged to this world point.
    Drag(usize, Pt),
    /// No gesture: the host updates its hover.
    Hover,
}

/// What a `pointerup` / `pointercancel` ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Release {
    Nothing,
    /// A press on the background (or on nothing grabbable) without moving.
    Click,
    /// A press on item `idx` without moving.
    ClickItem(usize),
    /// An item drag finished (also when cancelled).
    Dropped,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum KeyAction {
    Ignored,
    /// The view moved.
    View,
    /// "0": fit again (like "Recentrer").
    Recentre,
    Escape,
}

/// Viewport, gesture and canvas size of one view. Pure.
pub struct Stage {
    pub view: View,
    /// Keep the scene framed until the user pans or zooms.
    pub auto_fit: bool,
    pub gesture: Gesture,
    pointers: Vec<(i32, f64, f64)>,
    pub palette: Palette,
    /// CSS size of the canvas, and the device pixel ratio of its backing
    /// store.
    pub w: f64,
    pub h: f64,
    pub dpr: f64,
}

impl Stage {
    pub fn new(palette: Palette) -> Stage {
        Stage {
            view: View::default(),
            auto_fit: true,
            gesture: Gesture::None,
            pointers: Vec::new(),
            palette,
            w: 0.0,
            h: 0.0,
            dpr: 1.0,
        }
    }

    /// Frames `b` (no-op without bounds).
    pub fn fit(&mut self, b: Option<Bounds>) {
        if let Some(b) = b {
            self.view = View::fit(b, self.w, self.h);
        }
    }

    /// "Recentrer": fit, then keep following the scene if `follow`.
    pub fn recentre(&mut self, b: Option<Bounds>, follow: bool) {
        self.fit(b);
        self.auto_fit = follow;
    }

    /// Forgets the gesture and the pointers (new data).
    pub fn reset_gesture(&mut self) {
        self.gesture = Gesture::None;
        self.pointers.clear();
    }

    /// Pointer `id` pressed at `p`. With two or more pointers down this
    /// starts a pinch and returns `false`; with one it returns `true` and
    /// the caller then calls [`Stage::press`].
    pub fn down(&mut self, id: i32, p: Pt) -> bool {
        self.pointers.retain(|q| q.0 != id);
        self.pointers.push((id, p.0, p.1));
        if self.pointers.len() >= 2 {
            self.gesture = Gesture::Pinch;
            return false;
        }
        true
    }

    /// Single press at `p`: grabs `item` (`(index, centre − pointer)` in
    /// world units) or pans.
    pub fn press(&mut self, p: Pt, item: Option<(usize, Pt)>) {
        self.gesture = match item {
            Some((idx, grab)) => Gesture::Grab {
                idx,
                grab,
                start: p,
                dragging: false,
            },
            None => Gesture::Pan {
                last: p,
                start: p,
                moved: false,
            },
        };
    }

    pub fn moved(&mut self, id: i32, p: Pt) -> Move {
        let before: Vec<Pt> = self.pointers.iter().map(|q| (q.1, q.2)).collect();
        if let Some(q) = self.pointers.iter_mut().find(|q| q.0 == id) {
            q.1 = p.0;
            q.2 = p.1;
        }
        match self.gesture {
            Gesture::Pinch if self.pointers.len() >= 2 && before.len() >= 2 => {
                let (a0, b0) = (before[0], before[1]);
                let (a1, b1) = (
                    (self.pointers[0].1, self.pointers[0].2),
                    (self.pointers[1].1, self.pointers[1].2),
                );
                let m0 = ((a0.0 + b0.0) / 2.0, (a0.1 + b0.1) / 2.0);
                let m1 = ((a1.0 + b1.0) / 2.0, (a1.1 + b1.1) / 2.0);
                let d0 = dist(a0, b0);
                self.view.pan(m1.0 - m0.0, m1.1 - m0.1);
                if d0 > 1.0 {
                    self.view.zoom_about(m1.0, m1.1, dist(a1, b1) / d0);
                }
                self.auto_fit = false;
                Move::View
            }
            Gesture::Pinch => Move::Idle,
            Gesture::Pan { last, start, moved } => {
                if !(moved || dist(p, start) >= DRAG_THRESHOLD_PX) {
                    return Move::Idle;
                }
                self.view.pan(p.0 - last.0, p.1 - last.1);
                self.auto_fit = false;
                self.gesture = Gesture::Pan {
                    last: p,
                    start,
                    moved: true,
                };
                Move::View
            }
            Gesture::Grab {
                idx,
                grab,
                start,
                dragging,
            } => {
                if !(dragging || dist(p, start) >= DRAG_THRESHOLD_PX) {
                    return Move::Idle;
                }
                let (wx, wy) = self.view.to_world(p.0, p.1);
                // The user takes over the view from here.
                self.auto_fit = false;
                self.gesture = Gesture::Grab {
                    idx,
                    grab,
                    start,
                    dragging: true,
                };
                Move::Drag(idx, (wx + grab.0, wy + grab.1))
            }
            Gesture::None => Move::Hover,
        }
    }

    /// Pointer `id` released (`cancelled` for `pointercancel`, never a
    /// click).
    pub fn up(&mut self, id: i32, cancelled: bool) -> Release {
        self.pointers.retain(|q| q.0 != id);
        match std::mem::replace(&mut self.gesture, Gesture::None) {
            Gesture::Grab {
                idx,
                dragging: false,
                ..
            } if !cancelled => Release::ClickItem(idx),
            Gesture::Grab { dragging: true, .. } => Release::Dropped,
            Gesture::Pan { moved: false, .. } if !cancelled => Release::Click,
            Gesture::Pinch => {
                match self.pointers.as_slice() {
                    // One finger left: carry on panning with it (never a
                    // click).
                    [(_, x, y)] => {
                        let at = (*x, *y);
                        self.gesture = Gesture::Pan {
                            last: at,
                            start: at,
                            moved: true,
                        };
                    }
                    [] => {}
                    _ => self.gesture = Gesture::Pinch,
                }
                Release::Nothing
            }
            _ => Release::Nothing,
        }
    }

    /// Wheel zoom about the cursor.
    pub fn wheel(&mut self, p: Pt, factor: f64) {
        self.view.zoom_about(p.0, p.1, factor);
        self.auto_fit = false;
    }

    /// Keyboard: + - zoom about the centre, arrows pan, 0 recentres,
    /// Escape is the host's.
    pub fn key(&mut self, key: &str) -> KeyAction {
        let (cx, cy) = (self.w / 2.0, self.h / 2.0);
        match key {
            "+" | "=" => self.view.zoom_about(cx, cy, KEY_ZOOM),
            "-" | "_" => self.view.zoom_about(cx, cy, 0.8),
            "ArrowLeft" => self.view.pan(KEY_PAN, 0.0),
            "ArrowRight" => self.view.pan(-KEY_PAN, 0.0),
            "ArrowUp" => self.view.pan(0.0, KEY_PAN),
            "ArrowDown" => self.view.pan(0.0, -KEY_PAN),
            "0" => return KeyAction::Recentre,
            "Escape" => return KeyAction::Escape,
            _ => return KeyAction::Ignored,
        }
        self.auto_fit = false;
        KeyAction::View
    }

    /// Records a new device pixel ratio; `true` if it changed (the backing
    /// store must be resized).
    pub fn sync_dpr(&mut self, dpr: f64) -> bool {
        if (dpr - self.dpr).abs() > 1e-3 {
            self.dpr = dpr;
            return true;
        }
        false
    }

    /// Backing-store size in device pixels.
    pub fn backing(&self) -> (u32, u32) {
        (
            (self.w * self.dpr).round() as u32,
            (self.h * self.dpr).round() as u32,
        )
    }
}

/// The view's reactions to gestures. Pure (no web types), so the routing
/// below is tested natively with a mock. Called with no engine borrow held,
/// so a view may run user callbacks.
pub trait Handler {
    /// A pointer went down at `p` (`single`: the only one). Returns the
    /// item to grab, if any; `None` pans.
    fn press(&self, _view: View, _p: Pt, _single: bool) -> Option<(usize, Pt)> {
        None
    }
    /// Pointer moved with no gesture in progress.
    fn hover(&self, view: View, p: Pt);
    /// Pointer left the canvas with no gesture in progress.
    fn leave(&self);
    /// Item `idx` dragged to world point `at`.
    fn drag(&self, _idx: usize, _at: Pt) {}
    /// Click at `p`; `item` when the press grabbed one.
    fn click(&self, view: View, p: Pt, item: Option<usize>);
    /// A layout is still moving items (a drop is then saved by the layout
    /// when it settles, not by the drop).
    fn busy(&self) -> bool {
        false
    }
    /// Saves item positions after a drop.
    fn persist(&self) {}
    fn double_click(&self, _view: View, _p: Pt) {}
    fn escape(&self);
    /// `auto_fit` after "Recentrer" (or key 0).
    fn follow_after_recentre(&self) -> bool {
        true
    }
}

/// What a view plugs into the engine: its [`Handler`] plus its canvas,
/// bounds and drawing.
pub trait Host: Handler {
    fn surface(&self) -> &Surface;
    /// World bounds to frame.
    fn bounds(&self) -> Option<Bounds>;
    /// One frame, after the canvas is cleared and scaled for the DPR. All
    /// coordinates are CSS pixels. Called with the stage borrowed.
    fn paint(&self, st: &Stage, g: &CanvasRenderingContext2d);
    /// Extra cleanup when unmounted.
    fn teardown(&self) {}
}

/// Routes a pointer move through `st` to `h`. Returns `true` when the
/// frame must be redrawn by the caller (the hover hook schedules its own).
pub fn route_move(st: &RefCell<Stage>, h: &dyn Handler, id: i32, p: Pt) -> bool {
    let mv = st.borrow_mut().moved(id, p);
    match mv {
        Move::Idle => false,
        Move::View => true,
        Move::Drag(idx, at) => {
            h.drag(idx, at);
            true
        }
        Move::Hover => {
            let view = st.borrow().view;
            h.hover(view, p);
            false
        }
    }
}

/// Routes a pointer release (`cancelled` for `pointercancel`) through `st`
/// to `h`. Returns whether a gesture is still in progress (cursor stays
/// "grabbing"). The caller redraws afterwards.
pub fn route_release(
    st: &RefCell<Stage>,
    h: &dyn Handler,
    id: i32,
    p: Pt,
    cancelled: bool,
) -> bool {
    let (rel, still_down, view) = {
        let mut st = st.borrow_mut();
        let rel = st.up(id, cancelled);
        (rel, st.gesture != Gesture::None, st.view)
    };
    match rel {
        Release::Click => h.click(view, p, None),
        Release::ClickItem(i) => h.click(view, p, Some(i)),
        Release::Dropped => {
            if !h.busy() {
                h.persist();
            }
        }
        Release::Nothing => {}
    }
    still_down
}

/// The canvas, its 2D context, the [`Stage`] and rAF state of one view.
pub struct Surface {
    canvas: HtmlCanvasElement,
    wrap: HtmlElement,
    g: CanvasRenderingContext2d,
    pub st: RefCell<Stage>,
    raf: Cell<Option<i32>>,
    raf_cb: RefCell<Option<Closure<dyn FnMut()>>>,
}

impl Surface {
    pub fn new(wrap: HtmlElement, canvas: HtmlCanvasElement) -> Result<Surface, JsValue> {
        let g: CanvasRenderingContext2d = canvas
            .get_context("2d")?
            .ok_or_else(|| JsValue::from_str("pas de contexte 2D"))?
            .dyn_into()?;
        Ok(Surface {
            canvas,
            wrap,
            g,
            st: RefCell::new(Stage::new(palette::read())),
            raf: Cell::new(None),
            raf_cb: RefCell::new(None),
        })
    }

    /// Requests one frame unless one is pending.
    pub fn schedule(&self) {
        if self.raf.get().is_some() {
            return;
        }
        if let Some(cb) = self.raf_cb.borrow().as_ref()
            && let Ok(id) = window().request_animation_frame(cb.as_ref().unchecked_ref())
        {
            self.raf.set(Some(id));
        }
    }

    pub fn set_cursor(&self, cursor: &str) {
        let _ = HtmlElement::style(&self.canvas).set_property("cursor", cursor);
    }

    pub fn view(&self) -> View {
        self.st.borrow().view
    }

    fn set_backing(&self, st: &Stage) {
        let (w, h) = st.backing();
        self.canvas.set_width(w);
        self.canvas.set_height(h);
    }
}

fn dpr() -> f64 {
    window().device_pixel_ratio().max(1.0)
}

fn draw(h: &dyn Host) {
    let s = h.surface();
    let mut st = s.st.borrow_mut();
    if st.sync_dpr(dpr()) {
        // Moved to a screen with another pixel ratio.
        s.set_backing(&st);
    }
    let g = &s.g;
    let _ = g.set_transform(st.dpr, 0.0, 0.0, st.dpr, 0.0, 0.0);
    g.clear_rect(0.0, 0.0, st.w, st.h);
    h.paint(&st, g);
}

fn resize(h: &dyn Host) {
    let s = h.surface();
    {
        let mut st = s.st.borrow_mut();
        st.w = f64::from(s.wrap.client_width());
        st.h = f64::from(s.wrap.client_height());
        st.dpr = dpr();
        s.set_backing(&st);
        if st.auto_fit {
            st.fit(h.bounds());
        }
    }
    // Resizing cleared the backing store: redraw now, not next frame.
    draw(h);
}

/// "Recentrer" button and key 0.
pub fn recentre(h: &dyn Host) {
    let b = h.bounds();
    let follow = h.follow_after_recentre();
    h.surface().st.borrow_mut().recentre(b, follow);
    h.surface().schedule();
}

/// Canvas events the engine listens to. Each handler is chosen by its
/// variant, never by position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ev {
    Down,
    Move,
    Up,
    Cancel,
    Leave,
    Wheel,
    Key,
    DblClick,
}

impl Ev {
    /// Listened to by every view (`DblClick` only on request).
    const COMMON: [Ev; 7] = [
        Ev::Down,
        Ev::Move,
        Ev::Up,
        Ev::Cancel,
        Ev::Leave,
        Ev::Wheel,
        Ev::Key,
    ];

    fn name(self) -> &'static str {
        match self {
            Ev::Down => "pointerdown",
            Ev::Move => "pointermove",
            Ev::Up => "pointerup",
            Ev::Cancel => "pointercancel",
            Ev::Leave => "pointerleave",
            Ev::Wheel => "wheel",
            Ev::Key => "keydown",
            Ev::DblClick => "dblclick",
        }
    }
}

fn on_event(h: &dyn Host, kind: Ev, ev: &Event) {
    let s = h.surface();
    // Pointer position in CSS px (mouse, pointer and wheel events only).
    let pos = || {
        let me: &MouseEvent = ev.unchecked_ref();
        (f64::from(me.offset_x()), f64::from(me.offset_y()))
    };
    match kind {
        Ev::Down => {
            let pe: &PointerEvent = ev.unchecked_ref();
            if pe.pointer_type() == "mouse" && pe.button() != 0 {
                return;
            }
            // (A press focuses the canvas natively: tabindex=0, keys work.)
            let _ = s.canvas.set_pointer_capture(pe.pointer_id());
            let p = pos();
            let single = s.st.borrow_mut().down(pe.pointer_id(), p);
            let item = h.press(s.view(), p, single);
            if single {
                s.st.borrow_mut().press(p, item);
            }
            s.set_cursor("grabbing");
        }
        Ev::Move => {
            let id = ev.unchecked_ref::<PointerEvent>().pointer_id();
            if route_move(&s.st, h, id, pos()) {
                s.schedule();
            }
        }
        Ev::Up | Ev::Cancel => {
            let id = ev.unchecked_ref::<PointerEvent>().pointer_id();
            let _ = s.canvas.release_pointer_capture(id);
            if !route_release(&s.st, h, id, pos(), kind == Ev::Cancel) {
                s.set_cursor("grab");
            }
            s.schedule();
        }
        Ev::Leave => {
            if s.st.borrow().gesture == Gesture::None {
                h.leave();
            }
        }
        Ev::Wheel => {
            ev.prevent_default();
            let we: &WheelEvent = ev.unchecked_ref();
            let f = wheel_factor(we.delta_y(), we.delta_mode());
            s.st.borrow_mut().wheel(pos(), f);
            s.schedule();
        }
        Ev::Key => {
            let key = ev.unchecked_ref::<KeyboardEvent>().key();
            let action = s.st.borrow_mut().key(&key);
            if action == KeyAction::Ignored {
                return;
            }
            ev.prevent_default();
            match action {
                KeyAction::Recentre => recentre(h),
                KeyAction::Escape => h.escape(),
                _ => s.schedule(),
            }
        }
        Ev::DblClick => h.double_click(s.view(), pos()),
    }
}

type Listener = (&'static str, Closure<dyn FnMut(Event)>);

/// Listeners and observers of one mounted view. Dropping it detaches
/// everything, cancels a pending frame and calls [`Host::teardown`].
pub struct Mounted {
    host: Rc<dyn Host>,
    listeners: Vec<Listener>,
    resize: Option<(ResizeObserver, Closure<dyn FnMut()>)>,
    theme: Option<(MutationObserver, Closure<dyn FnMut()>)>,
}

/// Wires `host`'s canvas: listeners (`dblclick` only if `dblclick`),
/// resize and theme observers, rAF; sizes and draws it once.
pub fn mount(host: Rc<dyn Host>, dblclick: bool) -> Result<Mounted, JsValue> {
    let weak: Weak<dyn Host> = Rc::downgrade(&host);
    let s = host.surface();
    let w = weak.clone();
    *s.raf_cb.borrow_mut() = Some(Closure::new(move || {
        if let Some(h) = w.upgrade() {
            h.surface().raf.set(None);
            draw(&*h);
        }
    }));
    let mut m = Mounted {
        host: host.clone(),
        listeners: Vec::new(),
        resize: None,
        theme: None,
    };

    // Non-passive so `wheel` can prevent the page from scrolling.
    let opts = AddEventListenerOptions::new();
    opts.set_passive(false);
    let dbl = dblclick.then_some(Ev::DblClick);
    for kind in Ev::COMMON.into_iter().chain(dbl) {
        let name = kind.name();
        let w = weak.clone();
        let cb = Closure::<dyn FnMut(Event)>::new(move |ev: Event| {
            if let Some(h) = w.upgrade() {
                on_event(&*h, kind, &ev);
            }
        });
        m.listeners.push((name, cb));
        let cb = &m.listeners[m.listeners.len() - 1].1;
        s.canvas
            .add_event_listener_with_callback_and_add_event_listener_options(
                name,
                cb.as_ref().unchecked_ref(),
                &opts,
            )?;
    }
    s.set_cursor("grab");

    let w = weak.clone();
    let on_resize = Closure::<dyn FnMut()>::new(move || {
        if let Some(h) = w.upgrade() {
            resize(&*h);
        }
    });
    let ro = ResizeObserver::new(on_resize.as_ref().unchecked_ref())?;
    ro.observe(&s.wrap);
    m.resize = Some((ro, on_resize));

    // Re-read the colour tokens when the theme switch flips data-theme.
    let on_theme = Closure::<dyn FnMut()>::new(move || {
        if let Some(h) = weak.upgrade() {
            let s = h.surface();
            s.st.borrow_mut().palette = palette::read();
            s.schedule();
        }
    });
    let mo = MutationObserver::new(on_theme.as_ref().unchecked_ref())?;
    let init = MutationObserverInit::new();
    init.set_attributes(true);
    init.set_attribute_filter(&js_sys::Array::of1(&JsValue::from_str("data-theme")));
    if let Some(root) = document().document_element() {
        mo.observe_with_options(&root, &init)?;
    }
    m.theme = Some((mo, on_theme));

    resize(&*host);
    Ok(m)
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let s = self.host.surface();
        for (name, cb) in &self.listeners {
            let _ = s
                .canvas
                .remove_event_listener_with_callback(name, cb.as_ref().unchecked_ref());
        }
        if let Some((ro, _)) = &self.resize {
            ro.disconnect();
        }
        if let Some((mo, _)) = &self.theme {
            mo.disconnect();
        }
        if let Some(id) = s.raf.take() {
            let _ = window().cancel_animation_frame(id);
        }
        s.raf_cb.borrow_mut().take();
        self.host.teardown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9 * (1.0 + a.abs().max(b.abs()))
    }

    /// 800×600 canvas framing a 0..1000 square world.
    fn stage() -> Stage {
        let mut st = Stage::new(Palette::from_lookup(|_| None));
        st.w = 800.0;
        st.h = 600.0;
        st.fit(Some(Bounds {
            x0: 0.0,
            y0: 0.0,
            x1: 1000.0,
            y1: 1000.0,
        }));
        st
    }

    /// Press at `p` as NetworksView does (never grabs).
    fn press_pan(st: &mut Stage, id: i32, p: Pt) {
        if st.down(id, p) {
            st.press(p, None);
        }
    }

    #[test]
    fn fit_without_bounds_keeps_view() {
        let mut st = stage();
        let v = st.view;
        st.fit(None);
        assert_eq!(st.view, v);
        assert!(st.auto_fit);
    }

    #[test]
    fn click_below_threshold_both_configs() {
        // NetworksView: background press.
        let mut st = stage();
        let v = st.view;
        press_pan(&mut st, 1, (100.0, 100.0));
        assert_eq!(st.moved(1, (101.0, 101.0)), Move::Idle);
        assert_eq!(st.up(1, false), Release::Click);
        assert_eq!(st.view, v, "a click does not pan");
        assert!(st.auto_fit);
        // GraphView: press on node 7.
        let mut st = stage();
        assert!(st.down(1, (100.0, 100.0)));
        st.press((100.0, 100.0), Some((7, (2.0, -3.0))));
        assert_eq!(st.moved(1, (102.0, 100.0)), Move::Idle);
        assert_eq!(st.up(1, false), Release::ClickItem(7));
        assert_eq!(st.gesture, Gesture::None);
    }

    #[test]
    fn pan_past_threshold_moves_view_and_is_not_a_click() {
        let mut st = stage();
        let v = st.view;
        press_pan(&mut st, 1, (100.0, 100.0));
        assert_eq!(st.moved(1, (103.0, 100.0)), Move::View);
        assert!(close(st.view.tx, v.tx + 3.0) && close(st.view.ty, v.ty));
        assert!(!st.auto_fit, "the user took over the view");
        // Once moving, any movement pans (no threshold any more).
        assert_eq!(st.moved(1, (104.0, 101.0)), Move::View);
        assert!(close(st.view.tx, v.tx + 4.0) && close(st.view.ty, v.ty + 1.0));
        assert_eq!(st.up(1, false), Release::Nothing);
    }

    #[test]
    fn item_drag_reports_world_point_and_drop() {
        let mut st = stage();
        assert!(st.down(1, (100.0, 100.0)));
        st.press((100.0, 100.0), Some((3, (5.0, -5.0))));
        let v = st.view;
        let Move::Drag(idx, at) = st.moved(1, (110.0, 120.0)) else {
            panic!("drag expected");
        };
        let (wx, wy) = v.to_world(110.0, 120.0);
        assert_eq!(idx, 3);
        assert!(close(at.0, wx + 5.0) && close(at.1, wy - 5.0));
        assert_eq!(st.view, v, "dragging an item does not pan");
        assert!(!st.auto_fit);
        assert_eq!(st.up(1, false), Release::Dropped);
    }

    #[test]
    fn cancel_is_never_a_click() {
        let mut st = stage();
        press_pan(&mut st, 1, (10.0, 10.0));
        assert_eq!(st.up(1, true), Release::Nothing);
        let mut st = stage();
        st.down(1, (10.0, 10.0));
        st.press((10.0, 10.0), Some((0, (0.0, 0.0))));
        assert_eq!(st.up(1, true), Release::Nothing);
        // A cancelled drag still ends the drag (positions get saved).
        let mut st = stage();
        st.down(1, (10.0, 10.0));
        st.press((10.0, 10.0), Some((0, (0.0, 0.0))));
        st.moved(1, (40.0, 10.0));
        assert_eq!(st.up(1, true), Release::Dropped);
    }

    #[test]
    fn pinch_zooms_about_midpoint_then_hands_back_to_pan() {
        for grab in [None, Some((2, (0.0, 0.0)))] {
            let mut st = stage();
            if st.down(1, (100.0, 300.0)) {
                st.press((100.0, 300.0), grab);
            }
            assert!(!st.down(2, (300.0, 300.0)), "second finger pinches");
            assert_eq!(st.gesture, Gesture::Pinch);
            let anchor = st.view.to_world(200.0, 300.0);
            // Spread the fingers symmetrically: 200 → 400 px apart.
            assert_eq!(st.moved(2, (400.0, 300.0)), Move::View);
            assert_eq!(st.moved(1, (0.0, 300.0)), Move::View);
            assert!(close(st.view.zoom(), 2.0), "{}", st.view.zoom());
            let after = st.view.to_world(200.0, 300.0);
            assert!(close(anchor.0, after.0) && close(anchor.1, after.1));
            assert!(!st.auto_fit);
            // Lift one finger: the other keeps panning, never a click.
            assert_eq!(st.up(2, false), Release::Nothing);
            assert_eq!(
                st.gesture,
                Gesture::Pan {
                    last: (0.0, 300.0),
                    start: (0.0, 300.0),
                    moved: true
                }
            );
            let tx = st.view.tx;
            assert_eq!(st.moved(1, (1.0, 300.0)), Move::View, "no threshold");
            assert!(close(st.view.tx, tx + 1.0));
            assert_eq!(st.up(1, false), Release::Nothing);
            assert_eq!(st.gesture, Gesture::None);
        }
    }

    #[test]
    fn three_finger_lift_stays_pinch_and_lone_finger_is_idle() {
        let mut st = stage();
        press_pan(&mut st, 1, (0.0, 0.0));
        st.down(2, (10.0, 0.0));
        st.down(3, (20.0, 0.0));
        assert_eq!(st.up(3, false), Release::Nothing);
        assert_eq!(st.gesture, Gesture::Pinch);
        // A pinch move from an unknown pointer with fewer than two known
        // fingers does nothing.
        let mut st = stage();
        st.gesture = Gesture::Pinch;
        assert_eq!(st.moved(9, (5.0, 5.0)), Move::Idle);
    }

    #[test]
    fn hover_only_without_gesture_and_reset() {
        let mut st = stage();
        assert_eq!(st.moved(1, (5.0, 5.0)), Move::Hover);
        press_pan(&mut st, 1, (5.0, 5.0));
        assert_eq!(st.moved(1, (5.5, 5.0)), Move::Idle);
        st.reset_gesture();
        assert_eq!(st.gesture, Gesture::None);
        assert_eq!(st.moved(1, (6.0, 5.0)), Move::Hover);
        // A fresh press after a reset is a single press again.
        assert!(st.down(4, (1.0, 1.0)));
    }

    #[test]
    fn wheel_zooms_about_cursor() {
        let mut st = stage();
        let before = st.view.to_world(123.0, 456.0);
        st.wheel((123.0, 456.0), wheel_factor(-100.0, 0));
        assert!(st.view.zoom() > 1.0);
        let after = st.view.to_world(123.0, 456.0);
        assert!(close(before.0, after.0) && close(before.1, after.1));
        assert!(!st.auto_fit);
    }

    #[test]
    fn keys_map_to_view_moves_recentre_and_escape() {
        let mut st = stage();
        let v = st.view;
        assert_eq!(st.key("Escape"), KeyAction::Escape);
        assert_eq!(st.key("0"), KeyAction::Recentre);
        assert_eq!(st.key("a"), KeyAction::Ignored);
        assert_eq!(st.view, v);
        assert!(st.auto_fit, "non-view keys keep auto-fit");
        assert_eq!(st.key("ArrowLeft"), KeyAction::View);
        assert!(close(st.view.tx, v.tx + KEY_PAN));
        assert!(!st.auto_fit);
        assert_eq!(st.key("ArrowDown"), KeyAction::View);
        assert!(close(st.view.ty, v.ty - KEY_PAN));
        let centre = st.view.to_world(400.0, 300.0);
        assert_eq!(st.key("+"), KeyAction::View);
        assert!(close(st.view.zoom(), KEY_ZOOM));
        let c2 = st.view.to_world(400.0, 300.0);
        assert!(close(centre.0, c2.0) && close(centre.1, c2.1));
        assert_eq!(st.key("_"), KeyAction::View);
        assert!(close(st.view.zoom(), KEY_ZOOM * 0.8));
    }

    #[test]
    fn recentre_follow_per_view() {
        let b = Some(Bounds {
            x0: 0.0,
            y0: 0.0,
            x1: 1000.0,
            y1: 1000.0,
        });
        // NetworksView always follows; GraphView only while laying out.
        for follow in [true, false] {
            let mut st = stage();
            let fitted = st.view;
            st.key("ArrowUp");
            st.recentre(b, follow);
            assert_eq!(st.view, fitted);
            assert_eq!(st.auto_fit, follow);
        }
    }

    #[test]
    fn probe_scales_with_zoom() {
        let mut st = stage();
        let (w, k, tol) = probe(&st.view, (400.0, 300.0));
        assert!(close(w.0, 500.0) && close(w.1, 500.0));
        assert!(close(k, 1.0 / st.view.scale));
        assert!(close(tol, HIT_TOL_PX / st.view.scale));
        st.view.zoom_about(400.0, 300.0, 4.0);
        let (_, k4, tol4) = probe(&st.view, (400.0, 300.0));
        // Sizes grow slower than the zoom; the tolerance stays 3 CSS px.
        assert!(close(k4, size_scale(4.0) / st.view.scale));
        assert!(close(tol4 * st.view.scale, HIT_TOL_PX));
    }

    #[test]
    fn dpr_sync_and_backing_size() {
        let mut st = stage();
        assert!(!st.sync_dpr(1.0));
        assert!(st.sync_dpr(2.0));
        assert_eq!(st.backing(), (1600, 1200));
        assert!(!st.sync_dpr(2.0005));
        st.w = 100.4;
        st.dpr = 1.5;
        assert_eq!(st.backing().0, 151);
    }

    /// Records every hook call; `busy` stands for GraphView's running
    /// layout (NetworksView is never busy).
    #[derive(Default)]
    struct Mock {
        busy: bool,
        log: RefCell<Vec<String>>,
    }

    impl Handler for Mock {
        fn hover(&self, _view: View, p: Pt) {
            self.log.borrow_mut().push(format!("hover {p:?}"));
        }
        fn leave(&self) {
            self.log.borrow_mut().push("leave".into());
        }
        fn drag(&self, idx: usize, _at: Pt) {
            self.log.borrow_mut().push(format!("drag {idx}"));
        }
        fn click(&self, _view: View, _p: Pt, item: Option<usize>) {
            self.log.borrow_mut().push(format!("click {item:?}"));
        }
        fn busy(&self) -> bool {
            self.busy
        }
        fn persist(&self) {
            self.log.borrow_mut().push("persist".into());
        }
        fn escape(&self) {
            self.log.borrow_mut().push("escape".into());
        }
    }

    impl Mock {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.log.borrow_mut())
        }
    }

    fn grab_at(st: &RefCell<Stage>, idx: usize, p: Pt) {
        let mut st = st.borrow_mut();
        assert!(st.down(1, p));
        st.press(p, Some((idx, (0.0, 0.0))));
    }

    #[test]
    fn route_release_click_item_and_background() {
        let h = Mock::default();
        let st = RefCell::new(stage());
        grab_at(&st, 4, (50.0, 50.0));
        assert!(!route_release(&st, &h, 1, (51.0, 50.0), false));
        assert_eq!(h.take(), ["click Some(4)"]);
        press_pan(&mut st.borrow_mut(), 1, (50.0, 50.0));
        assert!(!route_release(&st, &h, 1, (50.0, 50.0), false));
        assert_eq!(h.take(), ["click None"]);
        // Cancelled: no click at all.
        grab_at(&st, 4, (50.0, 50.0));
        route_release(&st, &h, 1, (50.0, 50.0), true);
        assert!(h.take().is_empty());
    }

    #[test]
    fn route_release_saves_drop_only_when_not_busy() {
        for (busy, cancelled, expect) in [
            (false, false, vec!["drag 2", "persist"]),
            (false, true, vec!["drag 2", "persist"]),
            (true, false, vec!["drag 2"]),
        ] {
            let h = Mock {
                busy,
                ..Mock::default()
            };
            let st = RefCell::new(stage());
            grab_at(&st, 2, (50.0, 50.0));
            assert!(route_move(&st, &h, 1, (80.0, 50.0)), "a drag redraws");
            route_release(&st, &h, 1, (80.0, 50.0), cancelled);
            assert_eq!(h.take(), expect, "busy={busy} cancelled={cancelled}");
        }
    }

    #[test]
    fn route_move_hovers_only_without_gesture() {
        let h = Mock::default();
        let st = RefCell::new(stage());
        assert!(
            !route_move(&st, &h, 1, (5.0, 6.0)),
            "hover schedules itself"
        );
        assert_eq!(h.take(), ["hover (5.0, 6.0)"]);
        // Pan: below the threshold nothing, past it a redraw; never hover.
        press_pan(&mut st.borrow_mut(), 1, (5.0, 6.0));
        assert!(!route_move(&st, &h, 1, (6.0, 6.0)));
        assert!(route_move(&st, &h, 1, (20.0, 6.0)));
        // Pinch: a second finger.
        st.borrow_mut().down(2, (100.0, 100.0));
        assert!(route_move(&st, &h, 2, (120.0, 100.0)));
        assert!(h.take().is_empty(), "no hover during a gesture");
        // Two fingers up: the gesture ends, hover again.
        assert!(
            route_release(&st, &h, 2, (120.0, 100.0), false),
            "hand-back pan"
        );
        assert!(!route_release(&st, &h, 1, (20.0, 6.0), false));
        assert!(h.take().is_empty(), "a pinch never clicks");
        route_move(&st, &h, 1, (7.0, 7.0));
        assert_eq!(h.take(), ["hover (7.0, 7.0)"]);
    }

    #[test]
    fn event_names_are_distinct_and_dblclick_opt_in() {
        let mut names: Vec<&str> = Ev::COMMON.iter().map(|e| e.name()).collect();
        assert!(!Ev::COMMON.contains(&Ev::DblClick));
        names.push(Ev::DblClick.name());
        let n = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), n);
    }
}
