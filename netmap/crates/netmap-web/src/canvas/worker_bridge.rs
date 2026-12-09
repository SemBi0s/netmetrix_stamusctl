//! Main-thread side of the layout worker: owns the `Worker`, numbers each
//! layout with an epoch, queues messages until the worker says `Ready`, and
//! turns worker messages into [`LayoutEvent`]s for the current epoch only.

use super::protocol::{FromWorker, ToWorker, next_epoch};
use js_sys::Float32Array;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use wasm_bindgen::prelude::*;
use web_sys::{ErrorEvent, MessageEvent, Worker};

/// Worker script emitted by Trunk (`data-loader-shim`, unhashed name).
pub fn worker_url() -> String {
    format!("{}/layout_worker_loader.js", crate::shell::BASE_PATH)
}

#[derive(Clone, Debug, PartialEq)]
pub enum LayoutEvent {
    /// Interleaved world positions, in node order.
    Positions { xy: Vec<f32>, energy: f32 },
    /// The layout settled; no more positions until the next `start`.
    Done,
    /// The worker failed (script missing, panic, bad message).
    Failed(String),
}

struct Shared {
    worker: Worker,
    epoch: Cell<u32>,
    running: Cell<bool>,
    ready: Cell<bool>,
    /// JSON messages posted before `Ready`.
    queue: RefCell<Vec<String>>,
}

impl Shared {
    fn send(&self, msg: &ToWorker) {
        let json = msg.to_json();
        if self.ready.get() {
            let _ = self.worker.post_message(&JsValue::from_str(&json));
        } else {
            self.queue.borrow_mut().push(json);
        }
    }
}

/// Handle on the layout worker. Dropping it terminates the worker.
pub struct LayoutHandle {
    shared: Rc<Shared>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_error: Closure<dyn FnMut(ErrorEvent)>,
}

impl LayoutHandle {
    /// Spawns the worker. `on_event` is called asynchronously (from worker
    /// messages), never from inside `start` / `fix` / `stop`.
    pub fn new(on_event: impl Fn(LayoutEvent) + 'static) -> Result<LayoutHandle, String> {
        let worker = Worker::new(&worker_url()).map_err(|e| format!("{e:?}"))?;
        let shared = Rc::new(Shared {
            worker,
            epoch: Cell::new(0),
            running: Cell::new(false),
            ready: Cell::new(false),
            queue: RefCell::new(Vec::new()),
        });
        let on_event = Rc::new(on_event);

        let s = shared.clone();
        let ev_cb = on_event.clone();
        let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
            let data = ev.data();
            let msg = if let Some(arr) = data.dyn_ref::<Float32Array>() {
                FromWorker::from_floats(&arr.to_vec())
            } else if let Some(text) = data.as_string() {
                FromWorker::from_text(&text)
            } else {
                None
            };
            match msg {
                Some(FromWorker::Ready) => {
                    s.ready.set(true);
                    for json in s.queue.borrow_mut().drain(..) {
                        let _ = s.worker.post_message(&JsValue::from_str(&json));
                    }
                }
                Some(FromWorker::Positions { epoch, energy, xy }) => {
                    if s.running.get() && epoch == s.epoch.get() {
                        ev_cb(LayoutEvent::Positions { xy, energy });
                    }
                }
                Some(FromWorker::Done { epoch }) => {
                    if s.running.get() && epoch == s.epoch.get() {
                        s.running.set(false);
                        ev_cb(LayoutEvent::Done);
                    }
                }
                Some(FromWorker::Error { message }) => {
                    s.running.set(false);
                    ev_cb(LayoutEvent::Failed(message));
                }
                None => {}
            }
        });
        shared
            .worker
            .set_onmessage(Some(on_message.as_ref().unchecked_ref()));

        let s = shared.clone();
        let on_error = Closure::<dyn FnMut(ErrorEvent)>::new(move |ev: ErrorEvent| {
            s.running.set(false);
            on_event(LayoutEvent::Failed(ev.message()));
        });
        shared
            .worker
            .set_onerror(Some(on_error.as_ref().unchecked_ref()));

        Ok(LayoutHandle {
            shared,
            _on_message: on_message,
            _on_error: on_error,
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
        let epoch = next_epoch(self.shared.epoch.get());
        self.shared.epoch.set(epoch);
        self.shared.running.set(true);
        // Drop queued messages of older layouts (only `Start` matters).
        if !self.shared.ready.get() {
            self.shared.queue.borrow_mut().clear();
        }
        self.shared.send(&ToWorker::Start {
            epoch,
            nodes,
            edges,
            seed,
            pinned,
            fixed,
            groups: Vec::new(),
        });
    }

    /// Holds (`Some`) or releases (`None`) a node in the running layout.
    pub fn fix(&self, idx: usize, xy: Option<(f32, f32)>) {
        if self.shared.running.get() {
            self.shared.send(&ToWorker::Fix {
                epoch: self.shared.epoch.get(),
                idx,
                xy,
            });
        }
    }

    /// Stops the running layout; late frames are ignored.
    pub fn stop(&self) {
        if self.shared.running.replace(false) {
            self.shared.epoch.set(next_epoch(self.shared.epoch.get()));
            self.shared.send(&ToWorker::Stop);
        }
    }

    pub fn running(&self) -> bool {
        self.shared.running.get()
    }
}

impl Drop for LayoutHandle {
    fn drop(&mut self) {
        // Detach before the closures are freed, then kill the worker.
        self.shared.worker.set_onmessage(None);
        self.shared.worker.set_onerror(None);
        self.shared.worker.terminate();
    }
}
