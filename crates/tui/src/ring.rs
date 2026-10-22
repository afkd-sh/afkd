//! A generic bounded ring buffer, oldest evicted first (ADR-0024/ADR-0027).
//!
//! **Pure**: no TTY, no clock — it only stores values and wraps. It backs a
//! service's recent log lines ([`LogRing`](crate::logring::LogRing), over
//! `Ring<String>`): one push appends a value, and once capacity is reached the
//! **oldest** falls off the front.
//!
//! Backed by a [`VecDeque`] so eviction is `O(1)` (`pop_front`) rather than the
//! `O(n)` shift a `Vec::remove(0)` would cost on every push past capacity.

use std::collections::VecDeque;

/// A bounded ring of `T`, oldest evicted first. Front = oldest, back = newest.
#[derive(Debug, Clone)]
pub struct Ring<T> {
    capacity: usize,
    /// Values in arrival order (front = oldest, back = newest). A `VecDeque` so the
    /// at-capacity eviction is an `O(1)` `pop_front`.
    values: VecDeque<T>,
}

impl<T> Ring<T> {
    /// A ring holding at most `capacity` values. A zero capacity is clamped to 1 so a
    /// push always retains the most recent value.
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            values: VecDeque::with_capacity(capacity),
        }
    }

    /// Append `value`, evicting the oldest (`O(1)` `pop_front`) when already at
    /// capacity (drop-oldest).
    pub fn push(&mut self, value: T) {
        if self.values.len() == self.capacity {
            self.values.pop_front();
        }
        self.values.push_back(value);
    }

    /// An iterator over the retained values, oldest → newest. The `&self` reader every
    /// consumer uses (the log window): a `VecDeque` can wrap, so it
    /// exposes an iterator rather than a contiguous `&[T]` (which would force a `&mut`
    /// `make_contiguous`). Callers that genuinely need a slice collect it.
    pub fn iter(&self) -> std::collections::vec_deque::Iter<'_, T> {
        self.values.iter()
    }

    /// How many values are currently retained.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether the ring holds no values yet.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// The ring's current capacity.
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collect a ring's retained values, oldest → newest — the test reader.
    fn vals<T: Clone>(ring: &Ring<T>) -> Vec<T> {
        ring.iter().cloned().collect()
    }

    #[test]
    fn pushes_keep_order_and_evict_the_oldest_past_capacity() {
        let mut ring: Ring<u32> = Ring::new(3);
        assert!(ring.is_empty());
        // (pushed so far → retained oldest → newest); past three the oldest falls off, and
        // a wrapped deque still reads oldest → newest.
        for (v, want) in [
            (1, vec![1]),
            (2, vec![1, 2]),
            (3, vec![1, 2, 3]),
            (4, vec![2, 3, 4]),
            (5, vec![3, 4, 5]),
        ] {
            ring.push(v);
            assert_eq!(vals(&ring), want, "after pushing {v}");
            assert_eq!(ring.len(), want.len(), "after pushing {v}");
        }
    }

    #[test]
    fn zero_capacity_is_clamped_to_one() {
        let mut ring: Ring<u32> = Ring::new(0);
        assert_eq!(ring.capacity(), 1);
        ring.push(7);
        ring.push(8);
        assert_eq!(vals(&ring), vec![8]);
    }
}
