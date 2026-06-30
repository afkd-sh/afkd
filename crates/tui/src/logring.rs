//! A bounded ring of a service's recent log lines (ADR-0027) — the **sibling of
//! [`FireRing`](crate::history::FireRing)**, a thin `String` wrapper over the generic
//! [`Ring`](crate::ring::Ring).
//!
//! **Pure**: no TTY, no clock — it only stores decoded line strings and wraps,
//! oldest evicted first once capacity is reached (an `O(1)` `pop_front`). The
//! per-service capture ([`ChannelLogSink`](crate::logsink::ChannelLogSink)) feeds one
//! line per prefixed child-output / fault line; the log view reads the window for its
//! scrollback. The ring is finite by design (ADR-0027): scrollback shows the most
//! recent lines, and old ones fall off the top.

use crate::ring::Ring;

/// How many log lines a service's ring retains by default. Generous enough for a
/// scrollback view, bounded so a chatty service cannot grow memory without limit.
pub const LOG_RING_CAPACITY: usize = 2000;

/// A bounded ring of a service's recent log lines, oldest evicted first. A thin
/// newtype over [`Ring<String>`](crate::ring::Ring) keeping the `Into<String>` push
/// ergonomics the capture path relies on.
#[derive(Debug, Clone)]
pub struct LogRing(Ring<String>);

impl LogRing {
    /// A ring holding at most `capacity` lines. A zero capacity is clamped to 1 so a
    /// push always retains the most recent line.
    pub fn new(capacity: usize) -> Self {
        Self(Ring::new(capacity))
    }

    /// Append `line`, evicting the oldest when already at capacity (drop-oldest). Takes
    /// `impl Into<String>` so the capture path can push a `&str` or `String` alike.
    pub fn push(&mut self, line: impl Into<String>) {
        self.0.push(line.into());
    }

    /// An iterator over the retained lines, oldest → newest — the log view's reader (it
    /// skips/takes a window over it). A `VecDeque`-backed ring exposes an iterator
    /// rather than a `&[String]` (which would force a `&mut make_contiguous`).
    pub fn iter(&self) -> std::collections::vec_deque::Iter<'_, String> {
        self.0.iter()
    }

    /// How many lines are currently retained.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the ring holds no lines yet.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The ring's fixed capacity.
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }
}

impl Default for LogRing {
    /// The default ring at [`LOG_RING_CAPACITY`].
    fn default() -> Self {
        Self::new(LOG_RING_CAPACITY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collect the retained lines, oldest → newest — the test reader.
    fn lines(ring: &LogRing) -> Vec<String> {
        ring.iter().cloned().collect()
    }

    #[test]
    fn pushes_retain_order_until_capacity() {
        let mut ring = LogRing::new(3);
        assert!(ring.is_empty());
        ring.push("a");
        ring.push("b");
        ring.push("c");
        assert_eq!(lines(&ring), vec!["a", "b", "c"]);
        assert_eq!(ring.len(), 3);
    }

    #[test]
    fn wraps_by_evicting_the_oldest() {
        let mut ring = LogRing::new(3);
        for v in ["a", "b", "c", "d", "e"] {
            ring.push(v);
        }
        // Only the three newest survive, oldest → newest (drop-oldest).
        assert_eq!(lines(&ring), vec!["c", "d", "e"]);
        assert_eq!(ring.len(), 3);
    }

    #[test]
    fn zero_capacity_is_clamped_to_one() {
        let mut ring = LogRing::new(0);
        assert_eq!(ring.capacity(), 1);
        ring.push("x");
        ring.push("y");
        assert_eq!(lines(&ring), vec!["y"]);
    }
}
