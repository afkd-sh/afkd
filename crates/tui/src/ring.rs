//! A generic bounded ring buffer, oldest evicted first, backing a service's recent log
//! lines. A [`VecDeque`], so eviction is an `O(1)` `pop_front`.

use std::collections::{vec_deque, VecDeque};

/// A bounded ring of `T`, oldest evicted first. Front = oldest, back = newest.
#[derive(Debug, Clone)]
pub struct Ring<T> {
    capacity: usize,
    /// Values in arrival order, front oldest.
    values: VecDeque<T>,
}

impl<T> Ring<T> {
    /// A ring holding at most `capacity` values. A zero capacity is clamped to 1 so a
    /// push always retains the most recent value.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            values: VecDeque::with_capacity(capacity),
        }
    }

    /// Appends `value`, evicting the oldest when already at capacity.
    pub fn push(&mut self, value: T) {
        if self.values.len() == self.capacity {
            self.values.pop_front();
        }
        self.values.push_back(value);
    }

    /// The retained values, oldest first. An iterator rather than a slice: a `VecDeque` can
    /// wrap, and a slice would need a `&mut` `make_contiguous`.
    #[must_use]
    pub fn iter(&self) -> vec_deque::Iter<'_, T> {
        self.values.iter()
    }

    /// How many values are currently retained.
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether the ring holds no values yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// The ring's current capacity.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

impl<'a, T> IntoIterator for &'a Ring<T> {
    type Item = &'a T;
    type IntoIter = vec_deque::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Pushes each value in turn, so values past capacity evict the oldest exactly as
/// [`Ring::push`] does.
impl<T> Extend<T> for Ring<T> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
        for value in iter {
            self.push(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collects a ring's retained values, oldest → newest — the test reader.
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

    #[test]
    fn a_for_loop_over_a_ring_reads_what_iter_reads() {
        // A wrapped deque, so the loop crosses the seam between its two halves.
        let mut ring: Ring<String> = Ring::new(3);
        ring.extend(["α", "日本語", "", "a\nb"].map(String::from));
        let mut looped = Vec::new();
        for value in &ring {
            looped.push(value.clone());
        }
        assert_eq!(looped, vals(&ring));
        assert_eq!(looped, ["日本語", "", "a\nb"]);
    }

    #[test]
    fn extend_past_capacity_keeps_what_repeated_pushes_keep() {
        for (capacity, count) in [(1, 0), (1, 5), (3, 2), (3, 3), (3, 7), (4, 9)] {
            let mut pushed: Ring<u32> = Ring::new(capacity);
            for v in 0..count {
                pushed.push(v);
            }
            let mut extended: Ring<u32> = Ring::new(capacity);
            extended.extend(0..count);
            assert_eq!(vals(&extended), vals(&pushed), "{count} into {capacity}");
            assert_eq!(extended.len(), count.min(capacity as u32) as usize);
        }
    }
}
