//! A bounded ring of a service's recent log lines (ADR-0027) — a thin `String`
//! wrapper over the generic [`Ring`](crate::ring::Ring).
//!
//! **Pure**: no TTY, no clock — it only stores decoded line strings and wraps,
//! oldest evicted first once capacity is reached (an `O(1)` `pop_front`). The
//! per-service capture ([`ChannelLogSink`](crate::logsink::ChannelLogSink)) feeds one
//! line per prefixed child-output / fault line; the log view reads the window for its
//! scrollback. The ring is finite by design (ADR-0027): scrollback shows the most
//! recent lines, and old ones fall off the top.

use std::collections::VecDeque;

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
    pub(crate) fn node_entries(&self, node: u64) -> impl Iterator<Item = &LogEntry> + '_ {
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

/// How many of a backfilled tail's trailing lines a [`LogSeam`] remembers. The true overlap is
/// only the lines written in the `[register, disk-read]` window — milliseconds — so this is
/// orders of magnitude of headroom, while bounding both the guard's memory and the worst-case
/// over-drop the content key admits (see [`LogSeam`]).
pub(crate) const SEAM_GUARD_LINES: usize = 256;

/// The log ring's **idempotent key** — the structural analogue of `TraceTree::open`'s same-id
/// `Opened` no-op, for the ring that has no ids.
///
/// The on-attach backfill reads a **busy** service's in-progress `run.log` from disk while the
/// daemon is still streaming that same run's lines live, so the two sources overlap on the
/// `[register, disk-read]` window: the tail's trailing lines arrive a second time on the wire.
/// Armed with the tail it just pushed, the seam drops exactly that overlap and then disarms, so
/// the backfilled scrollback continues seamlessly into the live tail with nothing doubled.
///
/// **Why the overlap is a suffix/prefix match.** The daemon broadcasts in write order and the
/// file is written in the same order, so the live stream is `t[k..m]` (a contiguous suffix of the
/// tail `t[0..m]`, for a `k` fixed by when the client registered) followed by genuinely new
/// lines. Consuming forward and popping through the *first* occurrence of each admitted-or-not
/// text drops exactly `m − k` lines, then the first genuinely new line mismatches and disarms.
///
/// **Why the key is text, not identity — the honest weakness.** The two stamps for one source
/// line come from two independent clock reads at different points in the sink stack (the file's
/// from `StampingSink`, the live line's from `ChannelLogSink` at capture), so they are never
/// equal and cannot participate in the key. Content alone means a service that emits the *same
/// text* repeatedly across the seam (a poll loop printing one fixed line) can over-drop: at most
/// the number of leading live lines that also sit in the remembered tail. It never duplicates,
/// and it never touches the backfilled scrollback itself. An offset- or sequence-keyed wire
/// would eliminate this at the cost of threading a per-line offset through
/// `RunFileTee`/`StampingSink` and a new `proto` field — recorded here so a future slice can
/// upgrade the key without rediscovering the analysis.
#[derive(Debug, Clone, Default)]
pub enum LogSeam {
    /// The steady state: every line is admitted. A not-busy service's `run.log` is final and
    /// can never re-stream, so its backfill arms nothing and stays here.
    #[default]
    Disarmed,
    /// A backfilled tail awaiting its live overlap, oldest → newest. Emptied (and disarmed) as
    /// the overlap is consumed, or on the first line that is not in it.
    Armed {
        /// The remembered tail texts, newest-last, capped to [`SEAM_GUARD_LINES`].
        expect: VecDeque<String>,
    },
}

impl LogSeam {
    /// Arm the guard with `texts` — the lines a backfill just pushed, oldest → newest. Only the
    /// newest [`SEAM_GUARD_LINES`] are remembered; an empty `texts` leaves the seam disarmed
    /// (nothing was backfilled, so nothing can be a duplicate).
    pub fn arm(&mut self, texts: Vec<String>) {
        let skip = texts.len().saturating_sub(SEAM_GUARD_LINES);
        let expect: VecDeque<String> = texts.into_iter().skip(skip).collect();
        *self = if expect.is_empty() {
            Self::Disarmed
        } else {
            Self::Armed { expect }
        };
    }

    /// Whether `text` should be folded into the ring. A `false` means the line was already
    /// backfilled from disk and this is its live replay across the seam. The first line that is
    /// **not** in the remembered tail disarms the guard for good, so at most the overlap window
    /// is ever filtered.
    pub fn admit(&mut self, text: &str) -> bool {
        let Self::Armed { expect } = self else {
            return true;
        };
        match expect.iter().position(|t| t == text) {
            // Already backfilled: drop it, and with it every earlier remembered line (the
            // overlap is contiguous, so anything before the match can no longer arrive).
            Some(at) => {
                expect.drain(0..=at);
                if expect.is_empty() {
                    *self = Self::Disarmed;
                }
                false
            }
            // A genuinely new line — the overlap is over.
            None => {
                *self = Self::Disarmed;
                true
            }
        }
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

    /// A realistic in-progress `run.log` tail: a narration line, an escape-stripped build line,
    /// a unicode/wide path, an empty line, and a long line — the classes a real mid-fire log
    /// carries across the seam.
    fn tail() -> Vec<String> {
        vec![
            "[builder] cargo build --release".into(),
            "   Compiling afkd-engine v0.1.0".into(),
            "🚀 部署 /home/marisa/Projects/afkd/target/release/afkd".into(),
            String::new(),
            format!("warning: unused variable `{}`", "x".repeat(200)),
        ]
    }

    /// Fold `lines` through `seam`, returning the texts it admitted — the ring's-eye view.
    fn admitted(seam: &mut LogSeam, lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .filter(|t| seam.admit(t))
            .cloned()
            .collect::<Vec<_>>()
    }

    #[test]
    fn a_disarmed_seam_admits_everything() {
        // The steady state (and a not-busy backfill's state): nothing is ever filtered, so a
        // service that legitimately repeats a line keeps every copy.
        let mut seam = LogSeam::default();
        let repeated = vec!["polling…".to_string(); 4];
        assert_eq!(admitted(&mut seam, &repeated), repeated);
    }

    #[test]
    fn an_armed_seam_drops_the_overlapping_suffix_and_then_disarms() {
        // The live stream replays a contiguous **suffix** of the backfilled tail (the
        // `[register, disk-read]` window) and then continues with new lines. The suffix is
        // dropped; every genuinely new line survives, in order.
        let tail = tail();
        let mut seam = LogSeam::default();
        seam.arm(tail.clone());

        // The client registered after the first two lines were written, so the live stream
        // starts at index 2.
        let mut live: Vec<String> = tail[2..].to_vec();
        live.push("    Finished release [optimized] target(s) in 41.20s".into());
        live.push("[builder] done".into());

        assert_eq!(
            admitted(&mut seam, &live),
            vec![
                "    Finished release [optimized] target(s) in 41.20s".to_string(),
                "[builder] done".to_string(),
            ],
            "exactly the replayed overlap is dropped, the new lines pass",
        );
        assert!(matches!(seam, LogSeam::Disarmed), "and the guard disarms");
    }

    #[test]
    fn a_zero_overlap_stream_drops_nothing_and_disarms_on_the_first_line() {
        // The common case: the client registers *after* the last tailed line was written, so
        // nothing overlaps. The very first live line mismatches, disarming the guard — even
        // though a later line coincidentally repeats a tailed one.
        let tail = tail();
        let mut seam = LogSeam::default();
        seam.arm(tail.clone());

        let live = vec![
            "    Finished release [optimized] target(s) in 41.20s".to_string(),
            tail[0].clone(), // a genuine repeat, arriving after the guard is gone
        ];
        assert_eq!(admitted(&mut seam, &live), live, "nothing is filtered");
        assert!(matches!(seam, LogSeam::Disarmed));
    }

    #[test]
    fn a_repeated_text_tail_drops_the_right_count_not_the_right_index() {
        // The poll-loop shape the content key is weakest on: a tail whose lines are not
        // distinct. `admit` pops through the **first** occurrence, so it drops exactly as many
        // lines as overlapped — the count is right even though the matched index is not the
        // one the line was written at.
        let tail: Vec<String> = vec![
            "waiting for the lock…".into(),
            "waiting for the lock…".into(),
            "waiting for the lock…".into(),
        ];
        let mut seam = LogSeam::default();
        seam.arm(tail.clone());

        // Two of the three overlapped; then the loop breaks out with a new line.
        let live = vec![
            "waiting for the lock…".to_string(),
            "waiting for the lock…".to_string(),
            "lock acquired".to_string(),
        ];
        assert_eq!(
            admitted(&mut seam, &live),
            vec!["lock acquired".to_string()],
            "both overlapping repeats dropped, the new line kept",
        );
        assert!(
            matches!(seam, LogSeam::Disarmed),
            "the break-out line disarmed the guard, stranding the third remembered repeat",
        );

        // The honest weakness, pinned: had the loop polled once MORE before breaking out, that
        // third live line would have matched the third remembered repeat and been over-dropped
        // — never duplicated, but one line short. This is the cost of a content key (see
        // `LogSeam`); an offset/sequence key would be exact.
        let mut weak = LogSeam::default();
        weak.arm(tail);
        let over_polled = vec!["waiting for the lock…".to_string(); 4];
        assert_eq!(
            admitted(&mut weak, &over_polled),
            vec!["waiting for the lock…".to_string()],
            "three remembered repeats swallow three live ones — one poll's worth short; only \
             the fourth survives, and only because the guard is exhausted by then",
        );
    }

    #[test]
    fn arming_with_nothing_leaves_the_seam_disarmed() {
        // An empty in-progress `run.log` (a fire that has emitted nothing yet) arms no guard,
        // so the first live line is admitted rather than measured against an empty tail.
        let mut seam = LogSeam::default();
        seam.arm(Vec::new());
        assert!(matches!(seam, LogSeam::Disarmed));
        assert!(seam.admit("[builder] first output"));
    }

    #[test]
    fn arm_remembers_only_the_newest_guard_lines() {
        // A chatty run's whole `LOG_RING_CAPACITY` tail is not remembered: the guard keeps the
        // newest `SEAM_GUARD_LINES`, so an old line is admitted (it can no longer be in the
        // overlap window) while a recent one is still filtered.
        let texts: Vec<String> = (0..SEAM_GUARD_LINES + 50)
            .map(|i| format!("line {i}"))
            .collect();
        let mut seam = LogSeam::default();
        seam.arm(texts.clone());
        let LogSeam::Armed { expect } = &seam else {
            panic!("armed");
        };
        assert_eq!(expect.len(), SEAM_GUARD_LINES);

        // The newest remembered line is filtered; then the guard is exhausted and disarms.
        assert!(!seam.admit(texts.last().expect("a last line")));
        assert!(matches!(seam, LogSeam::Disarmed));
    }
}
