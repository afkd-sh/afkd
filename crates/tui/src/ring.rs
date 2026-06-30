//! A generic bounded ring buffer, oldest evicted first (ADR-0024/ADR-0027).
//!
//! **Pure**: no TTY, no clock — it only stores values and wraps. It backs both the
//! per-card sparkline magnitudes ([`FireRing`](crate::history::FireRing) =
//! `Ring<u32>`) and a service's recent log lines
//! ([`LogRing`](crate::logring::LogRing), over `Ring<String>`): one push appends a
//! value, and once capacity is reached the **oldest** falls off the front.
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
    /// consumer uses (the sparkline, the log window): a `VecDeque` can wrap, so it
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

    /// Raise the capacity to `new_capacity`, keeping every retained value. A
    /// `new_capacity` no larger than the current one is a **no-op** — the ring is
    /// monotonic in capacity (it only ever grows), so "keep the high-water capacity"
    /// falls out for free. Growing never evicts (`len ≤ old capacity ≤ new capacity`),
    /// so all stored values are retained in order, none zeroed; the extra room is
    /// `reserve`d up front so push stays `O(1)`. Backs
    /// [`FireRing::grow_to`](crate::history::FireRing::grow_to) (a wider Activity column
    /// deepens the sparkline ring); [`LogRing`](crate::logring::LogRing) is out of scope
    /// and simply never calls it.
    pub fn grow_to(&mut self, new_capacity: usize) {
        if new_capacity > self.capacity {
            self.values.reserve(new_capacity - self.capacity);
            self.capacity = new_capacity;
        }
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
    fn pushes_retain_order_until_capacity() {
        let mut ring: Ring<u32> = Ring::new(3);
        assert!(ring.is_empty());
        ring.push(1);
        ring.push(2);
        ring.push(3);
        assert_eq!(vals(&ring), vec![1, 2, 3]);
        assert_eq!(ring.len(), 3);
    }

    #[test]
    fn wraps_by_evicting_the_oldest() {
        let mut ring: Ring<u32> = Ring::new(3);
        for v in [1, 2, 3, 4, 5] {
            ring.push(v);
        }
        // Only the three newest survive, oldest → newest (O(1) drop-oldest).
        assert_eq!(vals(&ring), vec![3, 4, 5]);
        assert_eq!(ring.len(), 3);
    }

    #[test]
    fn zero_capacity_is_clamped_to_one() {
        let mut ring: Ring<u32> = Ring::new(0);
        assert_eq!(ring.capacity(), 1);
        ring.push(7);
        ring.push(8);
        assert_eq!(vals(&ring), vec![8]);
    }

    #[test]
    fn grow_to_raises_capacity_retaining_values() {
        // Grow a full ring: capacity rises, every value is retained in order, none zeroed.
        let mut ring: Ring<u32> = Ring::new(3);
        for v in [1, 2, 3] {
            ring.push(v);
        }
        ring.grow_to(6);
        assert_eq!(ring.capacity(), 6);
        assert_eq!(vals(&ring), vec![1, 2, 3]);
        // The deeper ring now holds up to six before it evicts again.
        for v in [4, 5, 6] {
            ring.push(v);
        }
        assert_eq!(vals(&ring), vec![1, 2, 3, 4, 5, 6]);
        ring.push(7);
        assert_eq!(vals(&ring), vec![2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn grow_to_smaller_is_a_noop() {
        // A target no larger than the current capacity leaves the ring untouched (the
        // monotonic-capacity / high-water contract).
        let mut ring: Ring<u32> = Ring::new(5);
        for v in [1, 2, 3] {
            ring.push(v);
        }
        ring.grow_to(2);
        assert_eq!(ring.capacity(), 5);
        assert_eq!(vals(&ring), vec![1, 2, 3]);
    }

    #[test]
    fn iter_reads_oldest_to_newest_after_a_wrap() {
        // After a wrap the deque is non-contiguous internally; `iter` still yields
        // oldest → newest without any `make_contiguous`.
        let mut ring: Ring<u32> = Ring::new(2);
        for v in [1, 2, 3] {
            ring.push(v);
        }
        let seen: Vec<u32> = ring.iter().copied().collect();
        assert_eq!(seen, vec![2, 3]);
    }
}
