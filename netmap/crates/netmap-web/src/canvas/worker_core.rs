//! The layout worker's logic, independent of the worker runtime so it is
//! tested natively: it applies [`ToWorker`] messages and runs the force
//! layout in time-boxed chunks, producing [`FromWorker`] messages.

use super::protocol::{FromWorker, StopRule, ToWorker, extent};
use netmap_layout::force::Layout;

#[derive(Debug, Default)]
pub struct WorkerCore {
    epoch: u32,
    layout: Option<Layout>,
    steps: u32,
    rule: StopRule,
}

impl WorkerCore {
    pub fn new(rule: StopRule) -> WorkerCore {
        WorkerCore {
            rule,
            ..WorkerCore::default()
        }
    }

    /// True while a layout is in progress.
    pub fn running(&self) -> bool {
        self.layout.is_some()
    }

    /// Iterations done by the current (or last) layout.
    pub fn steps(&self) -> u32 {
        self.steps
    }

    pub fn handle(&mut self, msg: ToWorker) {
        match msg {
            ToWorker::Start {
                epoch,
                nodes,
                edges,
                seed,
                pinned,
                fixed,
                groups,
            } => {
                let mut layout = Layout::new(&nodes, &edges, seed, &pinned);
                if !fixed.is_empty() {
                    let index: std::collections::HashMap<&str, usize> = nodes
                        .iter()
                        .enumerate()
                        .map(|(i, (id, _))| (id.as_str(), i))
                        .collect();
                    for id in &fixed {
                        if let (Some(&i), Some(&p)) = (index.get(id.as_str()), pinned.get(id)) {
                            layout.set_fixed(i, Some(p));
                        }
                    }
                }
                if !groups.is_empty() {
                    layout.group_bias(&groups);
                }
                self.epoch = epoch;
                self.steps = 0;
                self.layout = Some(layout);
            }
            ToWorker::Fix { epoch, idx, xy } => {
                if let Some(layout) = self.layout.as_mut().filter(|_| epoch == self.epoch) {
                    layout.set_fixed(idx, xy);
                }
            }
            ToWorker::Stop => self.layout = None,
        }
    }

    /// Runs at least one iteration, then more while `more()` is true and the
    /// stop rule does not fire. Returns a `Positions` frame, followed by
    /// `Done` when the layout has finished. Empty when idle.
    pub fn run_chunk(&mut self, mut more: impl FnMut() -> bool) -> Vec<FromWorker> {
        let Some(layout) = self.layout.as_mut() else {
            return Vec::new();
        };
        let n = layout.positions().len();
        let mut energy = 0.0;
        let mut done = n == 0;
        let mut xy: Vec<f32> = Vec::with_capacity(2 * n);
        while !done {
            energy = layout.step(1);
            self.steps += 1;
            xy.clear();
            xy.extend(layout.positions().iter().flat_map(|&(x, y)| [x, y]));
            if self.rule.should_stop(self.steps, energy, n, extent(&xy)) {
                done = true;
            } else if !more() {
                break;
            }
        }
        let mut out = vec![FromWorker::Positions {
            epoch: self.epoch,
            energy,
            xy,
        }];
        if done {
            out.push(FromWorker::Done { epoch: self.epoch });
            self.layout = None;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::model::{GraphModel, demo_graph};
    use std::collections::HashMap;

    fn start(
        epoch: u32,
        n: usize,
        m: usize,
        pinned: HashMap<String, (f32, f32)>,
        fixed: Vec<String>,
    ) -> ToWorker {
        let g = GraphModel::from_response(&demo_graph(n, m, 5));
        ToWorker::Start {
            epoch,
            nodes: g.layout_nodes(),
            edges: g.layout_edges(),
            seed: 9,
            pinned,
            fixed,
            groups: vec![],
        }
    }

    /// Runs chunks of `per_chunk` iterations until `Done`; returns all frames.
    fn run_to_end(core: &mut WorkerCore, per_chunk: u32) -> Vec<FromWorker> {
        let mut out = Vec::new();
        for _ in 0..10_000 {
            let mut k = 1;
            let msgs = core.run_chunk(|| {
                k += 1;
                k <= per_chunk
            });
            let done = msgs.iter().any(|m| matches!(m, FromWorker::Done { .. }));
            out.extend(msgs);
            if done {
                return out;
            }
        }
        panic!("layout never finished");
    }

    fn last_xy(frames: &[FromWorker]) -> Vec<f32> {
        frames
            .iter()
            .rev()
            .find_map(|m| match m {
                FromWorker::Positions { xy, .. } => Some(xy.clone()),
                _ => None,
            })
            .unwrap()
    }

    #[test]
    fn idle_core_emits_nothing() {
        let mut core = WorkerCore::new(StopRule::default());
        assert!(!core.running());
        assert!(core.run_chunk(|| true).is_empty());
    }

    #[test]
    fn chunk_emits_positions_with_epoch_and_respects_budget() {
        let mut core = WorkerCore::new(StopRule::default());
        core.handle(start(4, 200, 400, HashMap::new(), vec![]));
        assert!(core.running());
        let mut calls = 0;
        let msgs = core.run_chunk(|| {
            calls += 1;
            calls < 3
        });
        assert_eq!(core.steps(), 3, "1 + 2 more");
        match &msgs[..] {
            [FromWorker::Positions { epoch, energy, xy }] => {
                assert_eq!(*epoch, 4);
                assert!(*energy > 0.0);
                assert_eq!(xy.len(), 400);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn settles_before_the_cap_and_says_done() {
        let rule = StopRule::default();
        let mut core = WorkerCore::new(rule);
        core.handle(start(1, 500, 1000, HashMap::new(), vec![]));
        let frames = run_to_end(&mut core, 8);
        eprintln!("500 nodes settled in {} steps", core.steps());
        assert!(
            core.steps() < rule.max_steps,
            "stopped by energy, took {}",
            core.steps()
        );
        assert_eq!(frames.last(), Some(&FromWorker::Done { epoch: 1 }));
        assert!(!core.running());
        assert!(core.run_chunk(|| true).is_empty());
    }

    #[test]
    fn restored_layout_settles_much_faster() {
        let mut first = WorkerCore::new(StopRule::default());
        first.handle(start(1, 500, 1000, HashMap::new(), vec![]));
        let xy = last_xy(&run_to_end(&mut first, 8));
        let g = GraphModel::from_response(&demo_graph(500, 1000, 5));
        let pinned: HashMap<String, (f32, f32)> = g
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.clone(), (xy[2 * i], xy[2 * i + 1])))
            .collect();
        let mut again = WorkerCore::new(StopRule::default());
        again.handle(start(2, 500, 1000, pinned, vec![]));
        run_to_end(&mut again, 8);
        eprintln!("steps: fresh {}, restored {}", first.steps(), again.steps());
        assert!(
            again.steps() * 3 < first.steps(),
            "restored {} vs fresh {}",
            again.steps(),
            first.steps()
        );
    }

    #[test]
    fn fix_holds_node_and_stale_epoch_is_ignored() {
        let mut core = WorkerCore::new(StopRule::default());
        core.handle(start(6, 100, 200, HashMap::new(), vec![]));
        core.run_chunk(|| false);
        core.handle(ToWorker::Fix {
            epoch: 6,
            idx: 3,
            xy: Some((50.0, 60.0)),
        });
        core.handle(ToWorker::Fix {
            epoch: 5,
            idx: 4,
            xy: Some((70.0, 80.0)),
        });
        let xy = last_xy(&core.run_chunk(|| false));
        assert_eq!((xy[6], xy[7]), (50.0, 60.0));
        assert_ne!((xy[8], xy[9]), (70.0, 80.0));
        let xy = last_xy(&run_to_end(&mut core, 16));
        assert_eq!((xy[6], xy[7]), (50.0, 60.0), "still held at the end");
    }

    #[test]
    fn start_fixed_ids_are_held_at_their_pinned_position() {
        let g = GraphModel::from_response(&demo_graph(100, 200, 5));
        let id = g.nodes[10].id.clone();
        let pinned = HashMap::from([(id.clone(), (-5.0, 5.0))]);
        let mut core = WorkerCore::new(StopRule::default());
        core.handle(start(1, 100, 200, pinned, vec![id, "unknown".into()]));
        let xy = last_xy(&run_to_end(&mut core, 16));
        assert_eq!((xy[20], xy[21]), (-5.0, 5.0));
    }

    #[test]
    fn stop_and_restart() {
        let mut core = WorkerCore::new(StopRule::default());
        core.handle(start(1, 50, 80, HashMap::new(), vec![]));
        core.handle(ToWorker::Stop);
        assert!(!core.running());
        assert!(core.run_chunk(|| true).is_empty());
        core.handle(start(2, 50, 80, HashMap::new(), vec![]));
        let frames = run_to_end(&mut core, 50);
        assert!(frames.iter().all(|m| match m {
            FromWorker::Positions { epoch, .. } | FromWorker::Done { epoch } => *epoch == 2,
            FromWorker::Ready | FromWorker::Error { .. } => false,
        }));
    }

    #[test]
    #[ignore = "slow in debug; run with --ignored --nocapture"]
    fn settles_2000_nodes() {
        let rule = StopRule::default();
        let mut core = WorkerCore::new(rule);
        core.handle(start(1, 2000, 4000, HashMap::new(), vec![]));
        let t = std::time::Instant::now();
        run_to_end(&mut core, 4);
        eprintln!(
            "2000 nodes settled in {} steps, {:?}",
            core.steps(),
            t.elapsed()
        );
        assert!(core.steps() < rule.max_steps);
    }

    #[test]
    fn empty_graph_finishes_immediately() {
        let mut core = WorkerCore::new(StopRule::default());
        core.handle(ToWorker::Start {
            epoch: 3,
            nodes: vec![],
            edges: vec![],
            seed: 0,
            pinned: HashMap::new(),
            fixed: vec![],
            groups: vec![],
        });
        let msgs = core.run_chunk(|| true);
        assert_eq!(
            msgs,
            vec![
                FromWorker::Positions {
                    epoch: 3,
                    energy: 0.0,
                    xy: vec![]
                },
                FromWorker::Done { epoch: 3 }
            ]
        );
    }
}
