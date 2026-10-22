//! A bounded ring of a service's recent log lines (ADR-0027) — the generic
//! [`Ring`](crate::ring::Ring) of [`LogEntry`].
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

/// A bounded ring of a service's recent log lines, oldest evicted first.
pub type LogRing = Ring<LogEntry>;

impl Ring<LogEntry> {
    /// The entries emitted by `node` — the ring filtered by `entry.node == Some(node)`
    /// (ADR-0068 leaf body / ADR-0071 scoped log pane). The **single** predicate both the
    /// run-tree body rows ([`with_bodies`](crate::treeview::with_bodies)) and the scoped
    /// log pane ([`expand`](crate::logview)) fold, so a node's own output can never diverge
    /// between the two surfaces (asserted by the `parity` test).
    pub(crate) fn node_entries(&self, node: u64) -> impl Iterator<Item = &LogEntry> + '_ {
        self.iter().filter(move |e| e.node == Some(node))
    }
}

impl Default for Ring<LogEntry> {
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

    /// A realistic in-progress `run.log` tail: a narration line, an escape-stripped build line,
    /// a unicode/wide path, an empty line, and a long line — the classes a real mid-run log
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

    fn lines(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|t| t.to_string()).collect()
    }

    #[test]
    fn the_seam_drops_exactly_the_replayed_overlap() {
        let tail = tail();
        let finished = "    Finished release [optimized] target(s) in 41.20s";
        let waiting = "waiting for the lock…";
        // A chatty run's whole tail, past what the guard remembers.
        let chatty: Vec<String> = (0..SEAM_GUARD_LINES + 50)
            .map(|i| format!("line {i}"))
            .collect();
        let newest = chatty.last().expect("a last line").clone();
        let with_new = |from: usize, new: &[&str]| [&tail[from..], &lines(new)[..]].concat();

        // (case, the backfill the seam is armed with (`None`: never armed), the live lines →
        // the lines admitted, whether the guard is still armed after them).
        type Case = (
            &'static str,
            Option<Vec<String>>,
            Vec<String>,
            Vec<String>,
            bool,
        );
        let cases: Vec<Case> = vec![
            (
                "a disarmed seam keeps every copy of a repeated line",
                None,
                vec!["polling…".into(); 4],
                vec!["polling…".into(); 4],
                false,
            ),
            (
                "the replayed suffix drops and the new lines pass",
                Some(tail.clone()),
                with_new(2, &[finished, "[builder] done"]),
                lines(&[finished, "[builder] done"]),
                false,
            ),
            (
                "a partly replayed suffix keeps the guard armed",
                Some(tail.clone()),
                tail[1..3].to_vec(),
                vec![],
                true,
            ),
            (
                "no overlap: the first line disarms, so a later repeat passes",
                Some(tail.clone()),
                vec![finished.into(), tail[0].clone()],
                vec![finished.into(), tail[0].clone()],
                false,
            ),
            (
                "a repeated-text tail drops as many lines as overlapped",
                Some(vec![waiting.into(); 3]),
                lines(&[waiting, waiting, "lock acquired"]),
                lines(&["lock acquired"]),
                false,
            ),
            // The honest weakness of a content key (see `LogSeam`): one poll more and the
            // third remembered repeat swallows a live one — one line short, never doubled.
            (
                "an over-polled repeat over-drops by the remembered count",
                Some(vec![waiting.into(); 3]),
                vec![waiting.into(); 4],
                lines(&[waiting]),
                false,
            ),
            (
                "an empty backfill arms nothing",
                Some(vec![]),
                lines(&["[builder] first output"]),
                lines(&["[builder] first output"]),
                false,
            ),
            (
                "a line older than the remembered guard passes",
                Some(chatty.clone()),
                lines(&["line 0"]),
                lines(&["line 0"]),
                false,
            ),
            (
                "the newest remembered line drops and exhausts the guard",
                Some(chatty),
                vec![newest],
                vec![],
                false,
            ),
        ];
        for (case, guard, live, want, armed_after) in cases {
            let mut seam = LogSeam::default();
            let arms = guard.as_ref().is_some_and(|g| !g.is_empty());
            if let Some(guard) = guard {
                seam.arm(guard);
            }
            assert_eq!(matches!(seam, LogSeam::Armed { .. }), arms, "{case}: armed");
            let got: Vec<String> = live.iter().filter(|t| seam.admit(t)).cloned().collect();
            assert_eq!(got, want, "{case}: admitted");
            assert_eq!(
                matches!(seam, LogSeam::Armed { .. }),
                armed_after,
                "{case}: armed after"
            );
        }
    }
}
