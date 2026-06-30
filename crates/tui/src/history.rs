//! A fixed-capacity ring of recent **activity samples** (ADR-0024) — a thin
//! `u32` wrapper over the generic [`Ring`](crate::ring::Ring).
//!
//! **Pure**: no TTY, no clock — it only stores `u32`s and wraps. The dashboard now
//! pushes one magnitude per steady-cadence *sample* (the per-interval busy delta in
//! milliseconds since the previous sample, `0` when idle — see
//! [`DashboardModel::sample_activity`](crate::model::DashboardModel::sample_activity)),
//! not one per completed fire; the sparkline renders the rolling window so every
//! service's ring advances uniformly and the columns are comparable. Oldest values are
//! evicted once the capacity is reached (an `O(1)` `pop_front` on the backing
//! [`VecDeque`](std::collections::VecDeque)).

use crate::ring::Ring;

/// A bounded ring of recent activity samples, oldest evicted first — the sparkline's
/// input window. A thin newtype over [`Ring<u32>`](crate::ring::Ring) so the card
/// model names a domain type rather than a bare `Ring`.
#[derive(Debug, Clone)]
pub struct FireRing(Ring<u32>);

impl FireRing {
    /// A ring holding at most `capacity` values. A zero capacity is clamped to 1
    /// so a push always retains the most recent value.
    pub fn new(capacity: usize) -> Self {
        Self(Ring::new(capacity))
    }

    /// Append `value`, evicting the oldest when already at capacity.
    pub fn push(&mut self, value: u32) {
        self.0.push(value);
    }

    /// An iterator over the retained values, oldest → newest — the sparkline's reader
    /// (it scans the window once). A `VecDeque`-backed ring exposes an iterator rather
    /// than a `&[u32]` (which would force a `&mut make_contiguous`).
    pub fn iter(&self) -> std::collections::vec_deque::Iter<'_, u32> {
        self.0.iter()
    }

    /// How many values are currently retained.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the ring holds no values yet.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The ring's current capacity.
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    /// Raise the capacity to `new_capacity`, keeping every retained sample (a no-op when
    /// `new_capacity` is no larger). Delegates to [`Ring::grow_to`](crate::ring::Ring::grow_to);
    /// the shell deepens this ring as the Activity column widens.
    pub fn grow_to(&mut self, new_capacity: usize) {
        self.0.grow_to(new_capacity);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collect the retained values, oldest → newest — the test reader.
    fn vals(ring: &FireRing) -> Vec<u32> {
        ring.iter().copied().collect()
    }

    #[test]
    fn pushes_retain_order_until_capacity() {
        let mut ring = FireRing::new(3);
        assert!(ring.is_empty());
        ring.push(1);
        ring.push(2);
        ring.push(3);
        assert_eq!(vals(&ring), vec![1, 2, 3]);
        assert_eq!(ring.len(), 3);
    }

    #[test]
    fn wraps_by_evicting_the_oldest() {
        let mut ring = FireRing::new(3);
        for v in [1, 2, 3, 4, 5] {
            ring.push(v);
        }
        // Only the three newest survive, oldest → newest.
        assert_eq!(vals(&ring), vec![3, 4, 5]);
        assert_eq!(ring.len(), 3);
    }

    #[test]
    fn fire_ring_grow_to_preserves_samples() {
        // The newtype delegates the value-preserving grow: capacity rises, samples kept.
        let mut ring = FireRing::new(3);
        for v in [10, 20, 30] {
            ring.push(v);
        }
        ring.grow_to(8);
        assert_eq!(ring.capacity(), 8);
        assert_eq!(vals(&ring), vec![10, 20, 30]);
    }

    #[test]
    fn zero_capacity_is_clamped_to_one() {
        let mut ring = FireRing::new(0);
        assert_eq!(ring.capacity(), 1);
        ring.push(7);
        ring.push(8);
        assert_eq!(vals(&ring), vec![8]);
    }
}
