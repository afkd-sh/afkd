//! A bounded ring of a service's recent log lines (ADR-0027) — a thin `String`
//! wrapper over the generic [`Ring`](crate::ring::Ring).
//!
//! **Pure**: no TTY, no clock — it only stores decoded line strings and wraps,
//! oldest evicted first once capacity is reached (an `O(1)` `pop_front`). The
//! per-service capture ([`ChannelLogSink`](crate::logsink::ChannelLogSink)) feeds one
//! line per prefixed child-output / fault line; the log view reads the window for its
//! scrollback. The ring is finite by design (ADR-0027): scrollback shows the most
//! recent lines, and old ones fall off the top.

use afkd_engine::logclock::StampTime;

use crate::ring::Ring;

/// How many log lines a service's ring retains by default. Generous enough for a
/// scrollback view, bounded so a chatty service cannot grow memory without limit.
pub const LOG_RING_CAPACITY: usize = 2000;

/// One stored ring line (ADR-0042): the structured capture time plus the date-free,
/// service-less line text. The renderer needs each line's civil *date* (to place day
/// markers) and civil *time* (to format the `HH:MM:SS.mmm` stamp), so a bare `String`
/// cannot carry it — the ring stores the [`StampTime`] alongside the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    /// The civil time the line was captured, for the stamp + day-marker date.
    pub stamp: StampTime,
    /// The line text — the `[source]`/narration tag plus message, already sanitized.
    pub text: String,
    /// The run-tree node that emitted the line (ADR-0068), or `None` for a line outside
    /// any node. The run-tree view filters the ring by this to gather a leaf's own body
    /// lines; drop-oldest eviction naturally drops an aged-out node's lines, so a filtered
    /// walk can never surface stale lines from another node.
    pub node: Option<u64>,
}

/// A bounded ring of a service's recent log lines, oldest evicted first. A thin
/// newtype over [`Ring<LogEntry>`](crate::ring::Ring).
#[derive(Debug, Clone)]
pub struct LogRing(Ring<LogEntry>);

impl LogRing {
    /// A ring holding at most `capacity` lines. A zero capacity is clamped to 1 so a
    /// push always retains the most recent line.
    pub fn new(capacity: usize) -> Self {
        Self(Ring::new(capacity))
    }

    /// Append `entry`, evicting the oldest when already at capacity (drop-oldest).
    pub fn push(&mut self, entry: LogEntry) {
        self.0.push(entry);
    }

    /// An iterator over the retained entries, oldest → newest — the log view's reader
    /// (it expands each into physical rows). A `VecDeque`-backed ring exposes an
    /// iterator rather than a `&[LogEntry]` (which would force a `&mut make_contiguous`).
    pub fn iter(&self) -> std::collections::vec_deque::Iter<'_, LogEntry> {
        self.0.iter()
    }

    /// The entries emitted by `node` — the ring filtered by `entry.node == Some(node)`
    /// (ADR-0068 leaf body / ADR-0071 scoped log pane). The **single** predicate both the
    /// run-tree body rows ([`with_bodies`](crate::treeview::with_bodies)) and the scoped
    /// log pane ([`expand`](crate::logview)) fold, so a node's own output can never diverge
    /// between the two surfaces (asserted by the `parity` test).
    pub fn node_entries(&self, node: u64) -> impl Iterator<Item = &LogEntry> + '_ {
        self.iter().filter(move |e| e.node == Some(node))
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

    /// A fixed stamp — the ring's ordering/eviction is date-agnostic, so one instant
    /// serves every test entry.
    fn stamp() -> StampTime {
        StampTime {
            year: 2026,
            month: 6,
            day: 26,
            hour: 17,
            minute: 42,
            second: 9,
            millis: 123,
        }
    }

    /// A `LogEntry` carrying `text` at the fixed stamp — the test writer.
    fn entry(text: &str) -> LogEntry {
        LogEntry {
            stamp: stamp(),
            text: text.into(),
            node: None,
        }
    }

    /// Collect the retained entries' text, oldest → newest — the test reader.
    fn texts(ring: &LogRing) -> Vec<String> {
        ring.iter().map(|e| e.text.clone()).collect()
    }

    #[test]
    fn pushes_retain_order_until_capacity() {
        let mut ring = LogRing::new(3);
        assert!(ring.is_empty());
        ring.push(entry("a"));
        ring.push(entry("b"));
        ring.push(entry("c"));
        assert_eq!(texts(&ring), vec!["a", "b", "c"]);
        assert_eq!(ring.len(), 3);
    }

    #[test]
    fn wraps_by_evicting_the_oldest() {
        let mut ring = LogRing::new(3);
        for v in ["a", "b", "c", "d", "e"] {
            ring.push(entry(v));
        }
        // Only the three newest survive, oldest → newest (drop-oldest).
        assert_eq!(texts(&ring), vec!["c", "d", "e"]);
        assert_eq!(ring.len(), 3);
    }

    #[test]
    fn zero_capacity_is_clamped_to_one() {
        let mut ring = LogRing::new(0);
        assert_eq!(ring.capacity(), 1);
        ring.push(entry("x"));
        ring.push(entry("y"));
        assert_eq!(texts(&ring), vec!["y"]);
    }
}
