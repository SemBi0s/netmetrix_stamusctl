//! Nodes the user pinned by dragging, page side. The page is the source of
//! truth: incoming layout frames are overridden for pinned nodes, and the
//! pins are saved with the positions. Pure: no web-sys.

use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pins {
    at: Vec<Option<(f32, f32)>>,
}

impl Pins {
    /// Pins for `ids` (node order): those listed in `fixed` that have a
    /// finite position in `pinned`.
    pub fn restore(
        ids: &[&str],
        pinned: &HashMap<String, (f32, f32)>,
        fixed: &HashSet<String>,
    ) -> Pins {
        Pins {
            at: ids
                .iter()
                .map(|id| {
                    fixed
                        .contains(*id)
                        .then(|| pinned.get(*id).copied())
                        .flatten()
                        .filter(|p| p.0.is_finite() && p.1.is_finite())
                })
                .collect(),
        }
    }

    pub fn len(&self) -> usize {
        self.at.len()
    }

    pub fn is_empty(&self) -> bool {
        self.at.is_empty()
    }

    /// Number of pinned nodes.
    pub fn count(&self) -> usize {
        self.at.iter().filter(|p| p.is_some()).count()
    }

    pub fn get(&self, i: usize) -> Option<(f32, f32)> {
        self.at.get(i).copied().flatten()
    }

    /// Pins node `i` at `xy`; false if out of range or not finite.
    pub fn pin(&mut self, i: usize, xy: (f32, f32)) -> bool {
        match self.at.get_mut(i) {
            Some(slot) if xy.0.is_finite() && xy.1.is_finite() => {
                *slot = Some(xy);
                true
            }
            _ => false,
        }
    }

    /// Releases node `i`; true if it was pinned.
    pub fn unpin(&mut self, i: usize) -> bool {
        self.at.get_mut(i).and_then(Option::take).is_some()
    }

    /// Releases every node; returns the indices that were pinned.
    pub fn clear(&mut self) -> Vec<usize> {
        let released: Vec<usize> = self.indices().collect();
        self.at.iter_mut().for_each(|p| *p = None);
        released
    }

    /// Indices of pinned nodes, in order.
    pub fn indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.at.iter().enumerate().filter_map(|(i, p)| p.map(|_| i))
    }

    /// Overrides interleaved positions with the pinned ones.
    pub fn apply(&self, xy: &mut [f32]) {
        if xy.len() != 2 * self.at.len() {
            return;
        }
        for (i, p) in self.at.iter().enumerate() {
            if let Some((x, y)) = p {
                xy[2 * i] = *x;
                xy[2 * i + 1] = *y;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_keeps_known_finite_pins() {
        let ids = ["a", "b", "c"];
        let pinned = HashMap::from([
            ("a".to_string(), (1.0, 2.0)),
            ("b".to_string(), (f32::NAN, 0.0)),
            ("zz".to_string(), (5.0, 5.0)),
        ]);
        let fixed: HashSet<String> = ["a", "b", "c", "zz"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let p = Pins::restore(&ids, &pinned, &fixed);
        assert_eq!(p.len(), 3);
        assert_eq!(p.get(0), Some((1.0, 2.0)));
        assert_eq!(p.get(1), None, "non-finite");
        assert_eq!(p.get(2), None, "no position");
        assert_eq!(p.count(), 1);
    }

    #[test]
    fn pin_unpin_clear() {
        let mut p = Pins::restore(&["a", "b", "c"], &HashMap::new(), &HashSet::new());
        assert_eq!(p.count(), 0);
        assert!(p.pin(1, (3.0, 4.0)));
        assert!(!p.pin(9, (0.0, 0.0)), "out of range");
        assert!(!p.pin(0, (f32::INFINITY, 0.0)), "not finite");
        assert!(p.pin(2, (5.0, 6.0)));
        assert_eq!(p.indices().collect::<Vec<_>>(), vec![1, 2]);
        assert!(p.unpin(1));
        assert!(!p.unpin(1), "already free");
        assert!(!p.unpin(9));
        assert_eq!(p.count(), 1);
        p.pin(0, (0.0, 0.0));
        assert_eq!(p.clear(), vec![0, 2]);
        assert_eq!(p.count(), 0);
        assert!(p.clear().is_empty());
    }

    #[test]
    fn apply_overrides_frames() {
        let mut p = Pins::restore(&["a", "b"], &HashMap::new(), &HashSet::new());
        p.pin(1, (7.0, 8.0));
        let mut xy = vec![1.0, 1.0, 2.0, 2.0];
        p.apply(&mut xy);
        assert_eq!(xy, vec![1.0, 1.0, 7.0, 8.0]);
        let mut short = vec![0.0, 0.0];
        p.apply(&mut short);
        assert_eq!(short, vec![0.0, 0.0], "mismatched frame left alone");
    }
}
