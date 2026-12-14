//! Force-layout Web Worker (Trunk `data-type="worker"`, wasm-bindgen
//! `no-modules` target, started through `layout_worker_loader.js`).
//!
//! All logic lives in `canvas::worker_core` (tested natively); this file
//! only wires it to `postMessage`. Work runs in ~16 ms chunks; between
//! chunks the worker yields through a `MessageChannel` (no 4 ms timer clamp)
//! so `Fix` / `Stop` messages are handled promptly.

#[cfg(target_arch = "wasm32")]
fn main() {
    worker::run();
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("layout_worker only runs as a WebAssembly Web Worker");
}

#[cfg(target_arch = "wasm32")]
mod worker {
    use js_sys::{Array, Float32Array};
    use netmap_web::canvas::protocol::{FromWorker, StopRule, ToWorker, Wire};
    use netmap_web::canvas::worker_core::WorkerCore;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use wasm_bindgen::prelude::*;
    use web_sys::{DedicatedWorkerGlobalScope, MessageChannel, MessageEvent};

    /// Layout work per posted frame, in milliseconds.
    const CHUNK_MS: f64 = 16.0;

    struct State {
        scope: DedicatedWorkerGlobalScope,
        core: RefCell<WorkerCore>,
        /// A tick is queued on `channel`.
        scheduled: Cell<bool>,
        channel: MessageChannel,
    }

    impl State {
        fn post(&self, msg: &FromWorker) {
            match msg.to_wire() {
                Wire::Floats(f) => {
                    let arr = Float32Array::new_with_length(f.len() as u32);
                    arr.copy_from(&f);
                    // Transfer the buffer: no copy, no JSON.
                    let _ = self
                        .scope
                        .post_message_with_transfer(&arr, &Array::of1(&arr.buffer()));
                }
                Wire::Text(s) => {
                    let _ = self.scope.post_message(&JsValue::from_str(&s));
                }
            }
        }

        fn on_message(&self, ev: MessageEvent) {
            let parsed = match ev.data().as_string() {
                Some(s) => ToWorker::from_json(&s),
                None => Err("message non textuel".to_string()),
            };
            match parsed {
                Ok(msg) => {
                    self.core.borrow_mut().handle(msg);
                    self.schedule();
                }
                Err(message) => self.post(&FromWorker::Error { message }),
            }
        }

        fn schedule(&self) {
            if self.core.borrow().running() && !self.scheduled.replace(true) {
                let _ = self.channel.port2().post_message(&JsValue::NULL);
            }
        }

        fn tick(&self) {
            self.scheduled.set(false);
            let deadline = js_sys::Date::now() + CHUNK_MS;
            let msgs = self
                .core
                .borrow_mut()
                .run_chunk(|| js_sys::Date::now() < deadline);
            for m in &msgs {
                self.post(m);
            }
            self.schedule();
        }
    }

    pub fn run() {
        console_error_panic_hook::set_once();
        let scope: DedicatedWorkerGlobalScope = js_sys::global().unchecked_into();
        // Supported by every browser that runs WebAssembly workers; a panic
        // here surfaces as the worker's `error` event on the page.
        let channel = MessageChannel::new().expect("MessageChannel");
        let state = Rc::new(State {
            scope,
            core: RefCell::new(WorkerCore::new(StopRule::default())),
            scheduled: Cell::new(false),
            channel,
        });

        // The worker lives as long as its global scope: the closures are
        // intentionally leaked.
        let s = state.clone();
        let tick = Closure::<dyn FnMut(MessageEvent)>::new(move |_| s.tick());
        state
            .channel
            .port1()
            .set_onmessage(Some(tick.as_ref().unchecked_ref()));
        tick.forget();

        let s = state.clone();
        let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |ev| s.on_message(ev));
        state
            .scope
            .set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        on_message.forget();

        state.post(&FromWorker::Ready);
    }
}
