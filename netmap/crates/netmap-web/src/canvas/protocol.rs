//! Page ↔ layout-worker protocol. Pure: no web-sys.
//!
//! - Page → worker: [`ToWorker`] as a JSON string (`Start` once per graph,
//!   then small `Fix` / `Stop` messages).
//! - Worker → page: positions every ~16 ms of work as a transferable
//!   `Float32Array` `[epoch, energy, x0, y0, x1, y1, …]` (no JSON per frame);
//!   `Ready`, `Done` and `Error` as JSON strings.
//!
//! `epoch` identifies one `Start`, so frames from a superseded layout are
//! dropped. It stays below 2²⁴ to be exact in an `f32`.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Epochs wrap at 2²⁴ (exactly representable as `f32`).
pub const EPOCH_MASK: u32 = 0x00FF_FFFF;

pub fn next_epoch(epoch: u32) -> u32 {
    epoch.wrapping_add(1) & EPOCH_MASK
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ToWorker {
    Start {
        epoch: u32,
        nodes: Vec<(String, f32)>,
        edges: Vec<(usize, usize, f32)>,
        seed: u64,
        /// Initial positions (saved or from the previous data).
        pinned: HashMap<String, (f32, f32)>,
        /// Ids held in place at their `pinned` position.
        #[serde(default)]
        fixed: Vec<String>,
        /// Optional group per node (`Layout::group_bias`).
        #[serde(default)]
        groups: Vec<usize>,
    },
    /// Holds (`Some`) or releases (`None`) node `idx` of layout `epoch`.
    Fix {
        epoch: u32,
        idx: usize,
        xy: Option<(f32, f32)>,
    },
    Stop,
}

impl ToWorker {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn from_json(s: &str) -> Result<ToWorker, String> {
        serde_json::from_str(s).map_err(|e| e.to_string())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum FromWorker {
    /// The worker's wasm is initialised and its message handler installed;
    /// messages posted earlier may have been lost, so the page waits for it.
    Ready,
    /// Interleaved positions and the last iteration's total movement.
    Positions {
        epoch: u32,
        energy: f32,
        xy: Vec<f32>,
    },
    /// Layout `epoch` settled (or hit the step cap); no more frames follow.
    Done {
        epoch: u32,
    },
    Error {
        message: String,
    },
}

/// A message as it crosses `postMessage`.
#[derive(Clone, Debug, PartialEq)]
pub enum Wire {
    Floats(Vec<f32>),
    Text(String),
}

impl FromWorker {
    pub fn to_wire(&self) -> Wire {
        match self {
            FromWorker::Positions { epoch, energy, xy } => {
                let mut f = Vec::with_capacity(xy.len() + 2);
                f.push((*epoch & EPOCH_MASK) as f32);
                f.push(*energy);
                f.extend_from_slice(xy);
                Wire::Floats(f)
            }
            other => Wire::Text(serde_json::to_string(other).unwrap_or_default()),
        }
    }

    /// Decodes a positions frame; `None` if too short or odd-sized.
    pub fn from_floats(f: &[f32]) -> Option<FromWorker> {
        let [epoch, energy, xy @ ..] = f else {
            return None;
        };
        let valid_epoch = epoch.is_finite()
            && *epoch >= 0.0
            && *epoch <= EPOCH_MASK as f32
            && epoch.fract() == 0.0;
        if !valid_epoch || xy.len() % 2 != 0 {
            return None;
        }
        Some(FromWorker::Positions {
            epoch: *epoch as u32,
            energy: *energy,
            xy: xy.to_vec(),
        })
    }

    pub fn from_text(s: &str) -> Option<FromWorker> {
        serde_json::from_str(s).ok()
    }
}

/// When the worker stops iterating.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StopRule {
    /// Hard cap on iterations.
    pub max_steps: u32,
    /// Never stop before this many iterations.
    pub min_steps: u32,
    /// Stop when the mean movement per node in one iteration falls below
    /// `rel × extent` (extent = larger side of the layout's bounds). At fit
    /// zoom the extent spans ~1 000 px, so 2·10⁻⁴ is ~0.2 px per frame.
    pub rel: f32,
}

impl Default for StopRule {
    fn default() -> Self {
        StopRule {
            max_steps: 1500,
            min_steps: 10,
            rel: 2e-4,
        }
    }
}

impl StopRule {
    /// `energy` is one iteration's total movement over `n` nodes.
    pub fn should_stop(&self, steps: u32, energy: f32, n: usize, extent: f32) -> bool {
        if steps >= self.max_steps {
            return true;
        }
        if steps < self.min_steps {
            return false;
        }
        if n == 0 || !energy.is_finite() {
            return true;
        }
        energy / n as f32 <= self.rel * extent
    }
}

/// Larger side of the bounds of interleaved `xy` (0 when empty).
pub fn extent(xy: &[f32]) -> f32 {
    super::view::Bounds::of(xy)
        .map(|b| b.width().max(b.height()) as f32)
        .unwrap_or(0.0)
}

/// Layout seed derived from the cache key (FNV-1a), so a given view always
/// starts from the same random placement.
pub fn seed_for(key: &str) -> u64 {
    key.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_worker_json_roundtrip() {
        let msgs = vec![
            ToWorker::Start {
                epoch: 7,
                nodes: vec![("10.0.0.1".into(), 12.0), ("fe80::1".into(), 0.0)],
                edges: vec![(0, 1, 3.5)],
                seed: u64::MAX,
                pinned: HashMap::from([("10.0.0.1".to_string(), (1.5, -2.0))]),
                fixed: vec!["10.0.0.1".into()],
                groups: vec![],
            },
            ToWorker::Fix {
                epoch: 7,
                idx: 1,
                xy: Some((3.0, 4.0)),
            },
            ToWorker::Fix {
                epoch: 7,
                idx: 1,
                xy: None,
            },
            ToWorker::Stop,
        ];
        for m in msgs {
            assert_eq!(ToWorker::from_json(&m.to_json()), Ok(m));
        }
        // Older pages may omit the optional fields.
        let s = r#"{"t":"start","epoch":1,"nodes":[],"edges":[],"seed":3,"pinned":{}}"#;
        assert!(matches!(ToWorker::from_json(s), Ok(ToWorker::Start { .. })));
        assert!(ToWorker::from_json("{}").is_err());
    }

    #[test]
    fn positions_travel_as_floats() {
        let m = FromWorker::Positions {
            epoch: EPOCH_MASK,
            energy: 12.5,
            xy: vec![1.0, 2.0, -3.0, 4.5],
        };
        let Wire::Floats(f) = m.to_wire() else {
            panic!("positions must be binary")
        };
        assert_eq!(f.len(), 6);
        assert_eq!(FromWorker::from_floats(&f), Some(m));
        assert_eq!(FromWorker::from_floats(&[1.0]), None);
        assert_eq!(FromWorker::from_floats(&[1.0, 2.0, 3.0]), None, "odd xy");
        assert_eq!(FromWorker::from_floats(&[-1.0, 0.0]), None, "bad epoch");
    }

    #[test]
    fn control_messages_travel_as_text() {
        for m in [
            FromWorker::Ready,
            FromWorker::Done { epoch: 3 },
            FromWorker::Error {
                message: "boom".into(),
            },
        ] {
            let Wire::Text(s) = m.to_wire() else {
                panic!("control messages are JSON")
            };
            assert_eq!(FromWorker::from_text(&s), Some(m));
        }
        assert_eq!(FromWorker::from_text("garbage"), None);
    }

    #[test]
    fn epoch_wraps_within_f32_precision() {
        assert_eq!(next_epoch(EPOCH_MASK), 0);
        assert_eq!(next_epoch(5), 6);
        assert_eq!(EPOCH_MASK as f32 as u32, EPOCH_MASK);
    }

    #[test]
    fn stop_rule() {
        let r = StopRule::default();
        // Mean movement 0.1 per node on a 1 000-unit layout: 1e-4 < 2e-4.
        assert!(r.should_stop(100, 100.0, 1000, 1000.0));
        assert!(!r.should_stop(100, 1000.0, 1000, 1000.0));
        assert!(
            !r.should_stop(r.min_steps - 1, 0.0, 1000, 1000.0),
            "min steps"
        );
        assert!(r.should_stop(r.max_steps, 1e9, 1000, 1000.0), "cap");
        assert!(r.should_stop(r.min_steps, 0.0, 0, 0.0), "empty graph");
        assert!(
            r.should_stop(r.min_steps, f32::NAN, 10, 10.0),
            "NaN energy stops"
        );
    }

    #[test]
    fn extent_of_points() {
        assert_eq!(extent(&[]), 0.0);
        assert_eq!(extent(&[0.0, 0.0, 10.0, -30.0, 5.0, 2.0]), 32.0);
        assert_eq!(extent(&[f32::NAN, 1.0, 4.0, 1.0, 6.0, 2.0]), 2.0);
    }

    #[test]
    fn seed_is_stable_and_key_dependent() {
        assert_eq!(seed_for(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(seed_for("live|1h"), seed_for("live|1h"));
        assert_ne!(seed_for("live|1h"), seed_for("live|24h"));
    }
}
