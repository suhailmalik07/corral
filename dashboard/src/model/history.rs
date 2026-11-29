//! Fixed-capacity ring buffer for the `tok/s` sparkline history.

use std::collections::VecDeque;

#[derive(Debug, Clone)]
pub struct History {
    samples: VecDeque<f64>,
    capacity: usize,
}

impl History {
    /// Panics if `capacity == 0` (a zero-length history is meaningless).
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "history capacity must be > 0");
        History {
            samples: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    /// Append a sample, evicting the oldest once capacity is reached.
    pub fn push(&mut self, value: f64) {
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(value);
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Most recent sample.
    pub fn last(&self) -> Option<f64> {
        self.samples.back().copied()
    }

    /// Samples oldest → newest.
    pub fn as_vec(&self) -> Vec<f64> {
        self.samples.iter().copied().collect()
    }

    /// The `n` most recent samples, oldest → newest.
    pub fn last_n(&self, n: usize) -> Vec<f64> {
        let skip = self.samples.len().saturating_sub(n);
        self.samples.iter().skip(skip).copied().collect()
    }

    /// `(min, max)` over all samples, or `None` when empty.
    pub fn min_max(&self) -> Option<(f64, f64)> {
        let mut it = self.samples.iter().copied();
        let first = it.next()?;
        let mut lo = first;
        let mut hi = first;
        for v in it {
            if v < lo {
                lo = v;
            }
            if v > hi {
                hi = v;
            }
        }
        Some((lo, hi))
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pushes_in_order() {
        let mut h = History::new(3);
        h.push(1.0);
        h.push(2.0);
        h.push(3.0);
        assert_eq!(h.as_vec(), vec![1.0, 2.0, 3.0]);
        assert_eq!(h.last(), Some(3.0));
    }

    #[test]
    fn evicts_oldest() {
        let mut h = History::new(3);
        for v in [1.0, 2.0, 3.0, 4.0, 5.0] {
            h.push(v);
        }
        assert_eq!(h.len(), 3);
        assert_eq!(h.as_vec(), vec![3.0, 4.0, 5.0]);
    }

    #[test]
    fn last_n_clamps() {
        let mut h = History::new(10);
        for v in [1.0, 2.0, 3.0] {
            h.push(v);
        }
        assert_eq!(h.last_n(2), vec![2.0, 3.0]);
        assert_eq!(h.last_n(100), vec![1.0, 2.0, 3.0]);
        assert_eq!(h.last_n(0), Vec::<f64>::new());
    }

    #[test]
    fn min_max() {
        let mut h = History::new(10);
        assert_eq!(h.min_max(), None);
        for v in [5.0, 1.0, 9.0, 3.0] {
            h.push(v);
        }
        assert_eq!(h.min_max(), Some((1.0, 9.0)));
    }

    #[test]
    #[should_panic]
    fn zero_capacity_panics() {
        let _ = History::new(0);
    }
}
