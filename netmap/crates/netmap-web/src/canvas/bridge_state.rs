//! State machine of the page ↔ layout-worker bridge. Pure: the glue in
//! `worker_bridge` feeds it inputs (calls, worker messages, the `Ready`
//! timeout, worker errors) and performs the returned [`Action`]s.
//!
//! Guarantees: messages sent before `Ready` are queued (only the latest
//! `Start` and what follows it); frames of superseded layouts are dropped;
//! a failure is reported exactly once, terminates the worker, and any later
//! `start` reports it again instead of spinning forever.

use super::protocol::{FromWorker, ToWorker, next_epoch};
use std::collections::HashMap;

/// How long the worker may take to load before the layout is declared failed.
pub const READY_TIMEOUT_MS: u32 = 10_000;
/// Shown when the worker fails without a usable message.
pub const GENERIC_FAILURE: &str = "le worker de disposition n'a pas pu être chargé";
/// Shown when the worker never says `Ready`.
pub const TIMEOUT_FAILURE: &str = "le worker de disposition ne répond pas";

#[derive(Clone, Debug, PartialEq)]
pub enum LayoutEvent {
    /// Interleaved world positions, in node order.
    Positions { xy: Vec<f32>, energy: f32 },
    /// The layout settled; no more positions until the next `start`.
    Done,
    /// The worker failed (script missing, panic, bad message, timeout).
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Loading,
    Ready,
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// `postMessage` this JSON to the worker.
    Post(String),
    /// Report to the page.
    Emit(LayoutEvent),
    /// Kill the worker.
    Terminate,
}

#[derive(Clone, Debug)]
pub struct Bridge {
    phase: Phase,
    epoch: u32,
    running: bool,
    queue: Vec<String>,
}

impl Default for Bridge {
    fn default() -> Self {
        Bridge {
            phase: Phase::Loading,
            epoch: 0,
            running: false,
            queue: Vec::new(),
        }
    }
}

impl Bridge {
    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn running(&self) -> bool {
        self.running
    }

    pub fn failed(&self) -> bool {
        self.phase == Phase::Failed
    }

    /// Starts a new layout, superseding any running one.
    pub fn start(
        &mut self,
        nodes: Vec<(String, f32)>,
        edges: Vec<(usize, usize, f32)>,
        seed: u64,
        pinned: HashMap<String, (f32, f32)>,
        fixed: Vec<String>,
    ) -> Vec<Action> {
        if self.failed() {
            // The page must not spin: report the failure again.
            return vec![Action::Emit(LayoutEvent::Failed(GENERIC_FAILURE.into()))];
        }
        self.epoch = next_epoch(self.epoch);
        self.running = true;
        // A new Start supersedes everything still queued.
        self.queue.clear();
        self.send(ToWorker::Start {
            epoch: self.epoch,
            nodes,
            edges,
            seed,
            pinned,
            fixed,
            groups: Vec::new(),
        })
    }

    fn send(&mut self, msg: ToWorker) -> Vec<Action> {
        let json = msg.to_json();
        match self.phase {
            Phase::Ready => vec![Action::Post(json)],
            Phase::Loading => {
                self.queue.push(json);
                Vec::new()
            }
            Phase::Failed => Vec::new(),
        }
    }

    fn fail(&mut self, message: String) -> Vec<Action> {
        if self.failed() {
            return Vec::new();
        }
        self.phase = Phase::Failed;
        self.running = false;
        self.queue.clear();
        vec![
            Action::Terminate,
            Action::Emit(LayoutEvent::Failed(message)),
        ]
    }

    pub fn fix(&mut self, idx: usize, xy: Option<(f32, f32)>) -> Vec<Action> {
        if !self.running {
            return Vec::new();
        }
        self.send(ToWorker::Fix {
            epoch: self.epoch,
            idx,
            xy,
        })
    }

    pub fn stop(&mut self) -> Vec<Action> {
        if !self.running {
            return Vec::new();
        }
        self.running = false;
        // Late frames of this layout no longer match.
        self.epoch = next_epoch(self.epoch);
        self.queue.clear();
        self.send(ToWorker::Stop)
    }

    /// A message from the worker (`None` = undecodable, ignored).
    pub fn on_message(&mut self, msg: Option<FromWorker>) -> Vec<Action> {
        if self.failed() {
            return Vec::new();
        }
        match msg {
            Some(FromWorker::Ready) => {
                if self.phase != Phase::Loading {
                    return Vec::new();
                }
                self.phase = Phase::Ready;
                self.queue.drain(..).map(Action::Post).collect()
            }
            Some(FromWorker::Positions { epoch, energy, xy })
                if self.running && epoch == self.epoch =>
            {
                vec![Action::Emit(LayoutEvent::Positions { xy, energy })]
            }
            Some(FromWorker::Done { epoch }) if self.running && epoch == self.epoch => {
                self.running = false;
                vec![Action::Emit(LayoutEvent::Done)]
            }
            Some(FromWorker::Error { message }) => self.fail(message),
            _ => Vec::new(),
        }
    }

    /// The worker's `error` event (`None` when it carries no message, e.g.
    /// the script could not be fetched).
    pub fn on_error(&mut self, message: Option<String>) -> Vec<Action> {
        let message = message
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| GENERIC_FAILURE.into());
        self.fail(message)
    }

    /// [`READY_TIMEOUT_MS`] elapsed since the worker was created.
    pub fn on_ready_timeout(&mut self) -> Vec<Action> {
        if self.phase != Phase::Loading {
            return Vec::new();
        }
        self.fail(TIMEOUT_FAILURE.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(b: &mut Bridge) -> Vec<Action> {
        b.start(vec![("a".into(), 1.0)], vec![], 7, HashMap::new(), vec![])
    }

    fn posted(actions: &[Action]) -> Vec<ToWorker> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Post(s) => Some(ToWorker::from_json(s).unwrap()),
                _ => None,
            })
            .collect()
    }

    fn emitted(actions: &[Action]) -> Vec<LayoutEvent> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Emit(e) => Some(e.clone()),
                _ => None,
            })
            .collect()
    }

    fn epoch_of(m: &ToWorker) -> u32 {
        match m {
            ToWorker::Start { epoch, .. } | ToWorker::Fix { epoch, .. } => *epoch,
            ToWorker::Stop => u32::MAX,
        }
    }

    #[test]
    fn queues_until_ready_keeping_only_the_latest_start() {
        let mut b = Bridge::default();
        assert!(start(&mut b).is_empty(), "nothing posted while loading");
        assert!(b.fix(0, Some((1.0, 2.0))).is_empty());
        assert!(start(&mut b).is_empty());
        assert!(b.fix(0, Some((3.0, 4.0))).is_empty());
        assert!(b.running());
        let out = b.on_message(Some(FromWorker::Ready));
        let msgs = posted(&out);
        assert_eq!(msgs.len(), 2, "latest start + its fix: {msgs:?}");
        assert!(matches!(msgs[0], ToWorker::Start { .. }));
        assert!(matches!(
            msgs[1],
            ToWorker::Fix {
                xy: Some((3.0, 4.0)),
                ..
            }
        ));
        assert_eq!(epoch_of(&msgs[0]), epoch_of(&msgs[1]));
        assert_eq!(b.phase(), Phase::Ready);
        // Once ready, messages go straight out.
        assert_eq!(posted(&b.fix(0, None)).len(), 1);
    }

    #[test]
    fn frames_of_the_current_epoch_only() {
        let mut b = Bridge::default();
        b.on_message(Some(FromWorker::Ready));
        let first = epoch_of(&posted(&start(&mut b))[0]);
        let second = epoch_of(&posted(&start(&mut b))[0]);
        assert_ne!(first, second);
        let frame = |epoch| {
            Some(FromWorker::Positions {
                epoch,
                energy: 1.0,
                xy: vec![0.0, 0.0],
            })
        };
        assert!(b.on_message(frame(first)).is_empty(), "stale frame dropped");
        assert_eq!(
            emitted(&b.on_message(frame(second))),
            vec![LayoutEvent::Positions {
                xy: vec![0.0, 0.0],
                energy: 1.0
            }]
        );
        assert!(
            b.on_message(Some(FromWorker::Done { epoch: first }))
                .is_empty()
        );
        assert_eq!(
            emitted(&b.on_message(Some(FromWorker::Done { epoch: second }))),
            vec![LayoutEvent::Done]
        );
        assert!(!b.running());
        assert!(
            b.on_message(Some(FromWorker::Done { epoch: second }))
                .is_empty(),
            "once"
        );
        assert!(b.on_message(frame(second)).is_empty(), "nothing after done");
        assert!(b.on_message(None).is_empty());
    }

    #[test]
    fn stop_drops_late_frames() {
        let mut b = Bridge::default();
        b.on_message(Some(FromWorker::Ready));
        let e = epoch_of(&posted(&start(&mut b))[0]);
        assert!(matches!(posted(&b.stop())[..], [ToWorker::Stop]));
        assert!(!b.running());
        assert!(b.stop().is_empty(), "idle stop is a no-op");
        let late = FromWorker::Positions {
            epoch: e,
            energy: 0.0,
            xy: vec![],
        };
        assert!(b.on_message(Some(late)).is_empty());
    }

    #[test]
    fn ready_timeout_fails_once_and_terminates() {
        let mut b = Bridge::default();
        start(&mut b);
        let out = b.on_ready_timeout();
        assert!(out.contains(&Action::Terminate));
        assert_eq!(
            emitted(&out),
            vec![LayoutEvent::Failed(TIMEOUT_FAILURE.into())]
        );
        assert!(b.failed() && !b.running());
        assert!(b.on_ready_timeout().is_empty(), "reported once");
        assert!(b.on_message(Some(FromWorker::Ready)).is_empty(), "too late");
        assert!(b.failed());
    }

    #[test]
    fn timeout_after_ready_is_ignored() {
        let mut b = Bridge::default();
        b.on_message(Some(FromWorker::Ready));
        start(&mut b);
        assert!(b.on_ready_timeout().is_empty());
        assert!(b.running());
    }

    #[test]
    fn worker_error_without_message_uses_generic_text() {
        let mut b = Bridge::default();
        start(&mut b);
        let out = b.on_error(None);
        assert!(out.contains(&Action::Terminate));
        assert_eq!(
            emitted(&out),
            vec![LayoutEvent::Failed(GENERIC_FAILURE.into())]
        );
        assert!(b.on_error(Some("again".into())).is_empty());
        let mut b = Bridge::default();
        let out = b.on_error(Some("  ".into()));
        assert_eq!(
            emitted(&out),
            vec![LayoutEvent::Failed(GENERIC_FAILURE.into())]
        );
    }

    #[test]
    fn error_message_from_worker_fails() {
        let mut b = Bridge::default();
        b.on_message(Some(FromWorker::Ready));
        start(&mut b);
        let out = b.on_message(Some(FromWorker::Error {
            message: "wasm introuvable".into(),
        }));
        assert_eq!(
            emitted(&out),
            vec![LayoutEvent::Failed("wasm introuvable".into())]
        );
        assert!(out.contains(&Action::Terminate));
    }

    #[test]
    fn boot_script_reports_load_failures_in_protocol_form() {
        let js = include_str!("../../worker/layout_worker_boot.js");
        assert!(
            js.contains(r#"t: "error""#),
            "same tag as FromWorker::Error"
        );
        assert!(js.contains(r#"importScripts("./layout_worker.js")"#));
        assert!(js.contains(r#"module_or_path: "./layout_worker_bg.wasm""#));
        assert!(js.contains(".catch("), "a rejected init is caught");
        // What JSON.stringify produces for that object decodes as Error.
        let sent = r#"{"t":"error","message":"chargement impossible : 404"}"#;
        let mut b = Bridge::default();
        let out = b.on_message(FromWorker::from_text(sent));
        assert_eq!(
            emitted(&out),
            vec![LayoutEvent::Failed("chargement impossible : 404".into())]
        );
    }

    #[test]
    fn start_after_failure_reports_failure_instead_of_spinning() {
        let mut b = Bridge::default();
        b.on_error(None);
        let out = start(&mut b);
        assert!(posted(&out).is_empty());
        assert_eq!(
            emitted(&out),
            vec![LayoutEvent::Failed(GENERIC_FAILURE.into())]
        );
        assert!(!b.running(), "never left running after a failure");
        assert!(b.fix(0, None).is_empty() && b.stop().is_empty());
    }
}
