//! A bounded ring of a service's recent log lines, oldest evicted first, and the seam guard
//! that keeps a backfilled tail from doubling with the live stream.

use std::collections::VecDeque;

use afkd_engine::logclock::StampTime;

use crate::ring::Ring;

/// How many log lines a service's ring retains by default.
pub const LOG_RING_CAPACITY: usize = 2000;

/// One stored ring line: the structured capture time, needed for the stamp and the day
/// markers, plus the date-free line text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    /// The capture time.
    pub stamp: StampTime,
    /// The line text, tag plus message, already sanitized.
    pub text: String,
    /// The run-tree node that emitted the line, or `None`. Drop-oldest eviction drops an
    /// aged-out node's lines too, so filtering by node never surfaces stale ones.
    pub node: Option<u64>,
}

/// A bounded ring of a service's recent log lines, oldest evicted first.
pub type LogRing = Ring<LogEntry>;

impl Ring<LogEntry> {
    /// The entries emitted by `node`: the one predicate both the run-tree body rows and the
    /// scoped log pane fold, so a node's output cannot differ between them.
    pub(crate) fn node_entries(&self, node: u64) -> impl Iterator<Item = &LogEntry> + '_ {
        self.iter().filter(move |e| e.node == Some(node))
    }
}

impl Default for Ring<LogEntry> {
    fn default() -> Self {
        Self::new(LOG_RING_CAPACITY)
    }
}

/// How many of a backfilled tail's trailing lines a [`LogSeam`] remembers. The real overlap
/// is milliseconds of output; the cap bounds the guard's memory and its worst-case over-drop.
pub(crate) const SEAM_GUARD_LINES: usize = 256;

/// The log ring's idempotent key across the backfill seam. The on-attach backfill reads a
/// busy service's in-progress `run.log` while the daemon still streams that run live, so
/// the tail's last lines arrive a second time. The live stream is a contiguous suffix of
/// the tail followed by new lines, so popping through each match drops exactly the overlap,
/// and the first new line disarms.
///
/// The key is text, not identity: the file's and the live line's stamps come from two clock
/// reads and never match. So a service repeating one line across the seam can over-drop,
/// at most the leading live lines that also sit in the tail; it never duplicates.
#[derive(Debug, Clone, Default)]
pub enum LogSeam {
    /// Every line is admitted. A not-busy service's `run.log` is final and arms nothing.
    #[default]
    Disarmed,
    /// A backfilled tail awaiting its live overlap, oldest first.
    Armed {
        /// The remembered tail texts, newest-last, capped to [`SEAM_GUARD_LINES`].
        expect: VecDeque<String>,
    },
}

impl LogSeam {
    /// Arms the guard with the lines a backfill just pushed, oldest first; only the newest
    /// [`SEAM_GUARD_LINES`] are remembered, and an empty `texts` stays disarmed.
    pub fn arm(&mut self, texts: Vec<String>) {
        let skip = texts.len().saturating_sub(SEAM_GUARD_LINES);
        let expect: VecDeque<String> = texts.into_iter().skip(skip).collect();
        *self = if expect.is_empty() {
            Self::Disarmed
        } else {
            Self::Armed { expect }
        };
    }

    /// Whether `text` should be folded into the ring; `false` is the live replay of a line
    /// already backfilled. The first line not in the tail disarms the guard for good.
    pub fn admit(&mut self, text: &str) -> bool {
        let Self::Armed { expect } = self else {
            return true;
        };
        match expect.iter().position(|t| t == text) {
            // The overlap is contiguous, so nothing before the match can still arrive.
            Some(at) => {
                expect.drain(0..=at);
                if expect.is_empty() {
                    *self = Self::Disarmed;
                }
                false
            }
            // A new line: the overlap is over.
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
