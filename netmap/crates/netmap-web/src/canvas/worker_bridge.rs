//! Main-thread side of the layout worker: owns the `Worker` and runs the
//! pure [`Bridge`] state machine (queue until `Ready`, epochs, failure),
//! performing its actions (`postMessage`, terminate, events to the page).

pub use super::bridge_state::LayoutEvent;
use super::bridge_state::{Action, Bridge, READY_TIMEOUT_MS};
use super::protocol::FromWorker;
use gloo_timers::callback::Timeout;
use js_sys::Float32Array;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use wasm_bindgen::prelude::*;
use web_sys::{ErrorEvent, Event, MessageEvent, Worker};

/// Boot script copied by Trunk next to the (unhashed) worker files.
pub fn worker_url() -> String {
    format!("{}/layout_worker_boot.js", crate::shell::BASE_PATH)
}

struct Shared {
    worker: Worker,
    bridge: RefCell<Bridge>,
    on_event: Box<dyn Fn(LayoutEvent)>,
}

impl Shared {
    /// Performs `actions`; the bridge is not borrowed while the page's
    /// callback runs.
    fn apply(&self, actions: Vec<Action>) {
        for a in actions {
            match a {
                Action::Post(json) => {
                    let _ = self.worker.post_message(&JsValue::from_str(&json));
                }
                Action::Terminate => self.worker.terminate(),
                Action::Emit(ev) => (self.on_event)(ev),
            }
        }
    }

    fn step(&self, f: impl FnOnce(&mut Bridge) -> Vec<Action>) {
        let actions = f(&mut self.bridge.borrow_mut());
        self.apply(actions);
    }
}

/// Handle on the layout worker. Dropping it terminates the worker.
pub struct LayoutHandle {
    shared: Rc<Shared>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_error: Closure<dyn FnMut(Event)>,
    _ready_timeout: Timeout,
}

impl LayoutHandle {
    /// Spawns the worker. `on_event` is called from worker messages, the
    /// worker's `error` event or the `Ready` timeout; `start` on a failed
    /// handle reports `Failed` again synchronously.
    pub fn new(on_event: impl Fn(LayoutEvent) + 'static) -> Result<LayoutHandle, String> {
        let worker = Worker::new(&worker_url()).map_err(|e| format!("{e:?}"))?;
        let shared = Rc::new(Shared {
            worker,
            bridge: RefCell::new(Bridge::default()),
            on_event: Box::new(on_event),
        });

        let s = shared.clone();
        let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
            let data = ev.data();
            let msg = if let Some(arr) = data.dyn_ref::<Float32Array>() {
                FromWorker::from_floats(&arr.to_vec())
            } else if let Some(text) = data.as_string() {
                FromWorker::from_text(&text)
            } else {
                None
            };
            s.step(|b| b.on_message(msg));
        });
        shared
            .worker
            .set_onmessage(Some(on_message.as_ref().unchecked_ref()));

        // A missing script fires a plain `Event` (no message); a runtime
        // error fires an `ErrorEvent`.
        let s = shared.clone();
        let on_error = Closure::<dyn FnMut(Event)>::new(move |ev: Event| {
            let message = ev.dyn_ref::<ErrorEvent>().map(ErrorEvent::message);
            s.step(|b| b.on_error(message));
        });
        shared
            .worker
            .set_onerror(Some(on_error.as_ref().unchecked_ref()));

        let s = shared.clone();
        let ready_timeout = Timeout::new(READY_TIMEOUT_MS, move || {
            s.step(Bridge::on_ready_timeout);
        });

        Ok(LayoutHandle {
            shared,
            _on_message: on_message,
            _on_error: on_error,
            _ready_timeout: ready_timeout,
        })
    }

    /// Starts a new layout, superseding any running one.
    pub fn start(
        &self,
        nodes: Vec<(String, f32)>,
        edges: Vec<(usize, usize, f32)>,
        seed: u64,
        pinned: HashMap<String, (f32, f32)>,
        fixed: Vec<String>,
    ) {
        self.shared
            .step(|b| b.start(nodes, edges, seed, pinned, fixed));
    }

    /// Holds (`Some`) or releases (`None`) a node in the running layout.
    pub fn fix(&self, idx: usize, xy: Option<(f32, f32)>) {
        self.shared.step(|b| b.fix(idx, xy));
    }

    /// Stops the running layout; late frames are ignored.
    pub fn stop(&self) {
        self.shared.step(Bridge::stop);
    }

    pub fn running(&self) -> bool {
        self.shared.bridge.borrow().running()
    }

    /// The worker failed: this handle is dead, create a new one.
    pub fn failed(&self) -> bool {
        self.shared.bridge.borrow().failed()
    }
}

impl Drop for LayoutHandle {
    fn drop(&mut self) {
        // Detach before the closures are freed, then kill the worker. The
        // `Ready` timeout is cancelled when its `Timeout` is dropped.
        self.shared.worker.set_onmessage(None);
        self.shared.worker.set_onerror(None);
        self.shared.worker.terminate();
    }
}
