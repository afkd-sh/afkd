//! Bounded tail read-back of a completed run's persisted `run.log` — the log sibling of
//! [`crate::tracefile`]'s trace read-back (ADR-0063/ADR-0068).
//!
//! Every supervised fire tees its captured, stamped output to `run.log` beside `trace.jsonl`
//! (`StampingSink`, `crate::engine::log`); the daemon keeps **no** log ring, so a completed
//! run's output is otherwise unrecoverable in `afkd top`. The on-attach backfill
//! ([`crate::backfill`]) tails this file into each service's scrollback ring so a cold attach
//! shows the latest run's log, not an empty view.
//!
//! Unlike the trace file this is a **flat transcript**, not a structural parse: each physical
//! line is `<19-byte civil stamp> ' ' <text>` (the exact shape `StampingSink::stamp_one`
//! writes), one logical line each, the stream/node not recorded. So the reader is a
//! **byte-bounded tail** — a multi-MB `run.log` never reads whole — that splits each line's
//! fixed stamp prefix through the same [`tracefile::parse_at`] the trace reader uses. A
//! killed run may leave a final partial line (no trailing `\n`); it is kept. An unparseable
//! stamp prefix degrades to [`tracefile::ZERO_STAMP`] plus the whole line, never a panic
//!.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use afkd_engine::logclock::StampTime;

use crate::tracefile;

/// The fixed per-run log filename (ADR-0063), the sibling of
/// [`tracefile::TRACE_FILE`](crate::tracefile) inside each run's scratch dir.
pub(crate) const RUN_LOG_FILE: &str = "run.log";

/// How many trailing bytes of a `run.log` the tail read window spans. A `run.log` is the
/// verbose full transcript and can reach many MB, so the read is bounded to the file's last
/// slice rather than reading it whole on every attach — generously sized to hold well over
/// the ring's `LOG_RING_CAPACITY` lines even for chatty output, so the byte bound never
/// starves the line bound in practice.
const TAIL_CAP_BYTES: u64 = 1 << 20; // 1 MiB

/// Tail the last `max_lines` physical lines of `run.log` at `path`, each split into its
/// `(civil stamp, text)`. A missing / empty / unreadable file yields an empty vector,
/// never an error and never a panic. The read is byte-bounded to [`TAIL_CAP_BYTES`]: when the
/// window does not reach the file start, its first (likely half-cut) line is dropped so no
/// partial line is ever emitted; a killed run's final unterminated line is kept.
pub(crate) fn tail_run_log(path: &Path, max_lines: usize) -> Vec<(StampTime, String)> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return Vec::new();
    };
    if len == 0 {
        return Vec::new();
    }
    let start = len.saturating_sub(TAIL_CAP_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    // `lines()` splits on `\n` and keeps a final unterminated line (a killed run) but drops
    // the trailing empty after a terminating `\n`. When the window started mid-file its first
    // line is a byte-cut fragment, so drop it — but never when we read from offset 0.
    let mut lines = text.lines();
    if start > 0 {
        lines.next();
    }
    let lines: Vec<&str> = lines.collect();
    let tail = lines
        .get(lines.len().saturating_sub(max_lines)..)
        .unwrap_or(&[]);
    tail.iter().map(|line| split_stamp(line)).collect()
}

/// Split one `run.log` physical line into its `(civil stamp, text)`. The stamp is the fixed
/// 19-byte prefix `StampingSink::stamp_one` prepends, followed by a single space; it is
/// parsed through [`tracefile::parse_at`] (the same code the trace reader runs). A line whose
/// prefix does not parse to a real stamp — a pre-stamp line, or a corrupt head — degrades to
/// [`tracefile::ZERO_STAMP`] and keeps the whole line as its text.
fn split_stamp(line: &str) -> (StampTime, String) {
    // A byte-19 space marks the fixed stamp/space/text boundary; `get(..19)` is `Some` only
    // when 19 is a char boundary, so the slice can never split a multi-byte scalar.
    if line.as_bytes().get(19) == Some(&b' ') {
        if let Some(prefix) = line.get(..19) {
            let stamp = tracefile::parse_at(prefix);
            if stamp != tracefile::ZERO_STAMP {
                // Byte 19 is an ASCII space, so byte 20 is a char boundary.
                return (stamp, line[20..].to_string());
            }
        }
    }
    (tracefile::ZERO_STAMP, line.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `run.log` physical line exactly as `StampingSink::stamp_one` writes it: the 19-byte
    /// `yymmdd hh:mm:ss.sss` stamp, a space, then the (already-prefixed) transcript text.
    fn stamped(text: &str) -> String {
        format!("260714 09:30:15.250 {text}")
    }

    #[test]
    fn tails_the_last_n_lines_split_into_stamp_and_text() {
        // A well-formed run.log tails its last `max_lines` lines, each split into
        // the parsed civil stamp and the transcript text (the `[svc]` tag left as-is).
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(RUN_LOG_FILE);
        let body = [
            stamped("[svc] first"),
            stamped("[svc] second"),
            stamped("[svc] third"),
        ]
        .join("\n");
        std::fs::write(&path, body).expect("write log");

        let all = tail_run_log(&path, 10);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].0.year, 2026);
        assert_eq!(all[0].0.month, 7);
        assert_eq!(all[0].0.millis, 250);
        assert_eq!(all[0].1, "[svc] first");
        assert_eq!(all[2].1, "[svc] third");

        // The line bound keeps only the newest `max_lines`, oldest→newest.
        let last_two = tail_run_log(&path, 2);
        let texts: Vec<&str> = last_two.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(texts, vec!["[svc] second", "[svc] third"]);
    }

    #[test]
    fn a_missing_or_empty_file_yields_nothing() {
        // Neither a missing file nor an empty one panics or errors — both backfill
        // nothing.
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(tail_run_log(&dir.path().join("absent.log"), 10).is_empty());
        let empty = dir.path().join(RUN_LOG_FILE);
        std::fs::write(&empty, "").expect("touch");
        assert!(tail_run_log(&empty, 10).is_empty());
    }

    #[test]
    fn a_partial_final_line_and_bad_stamp_degrade_without_panic() {
        // A killed run's final unterminated line is kept, and a line whose stamp prefix
        // does not parse degrades to the zero stamp with the whole line as text.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(RUN_LOG_FILE);
        // A valid line, an unstamped garbage line, then a partial final line (no `\n`).
        let body = format!(
            "{}\nno stamp here at all\n{}",
            stamped("[svc] ok"),
            stamped("[svc] cut")
        );
        std::fs::write(&path, body).expect("write log");

        let got = tail_run_log(&path, 10);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].1, "[svc] ok");
        // The unparseable line keeps its whole text under the zero stamp.
        assert_eq!(got[1].0, tracefile::ZERO_STAMP);
        assert_eq!(got[1].1, "no stamp here at all");
        // The final partial line (no trailing newline) still comes through.
        assert_eq!(got[2].1, "[svc] cut");
    }

    #[test]
    fn a_window_cut_leading_line_is_dropped() {
        // The byte bound: a run.log longer than the window drops the first (byte-cut)
        // fragment so no half line is emitted, and still yields the newest lines.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(RUN_LOG_FILE);
        // Pad past the 1 MiB window with filler lines, then two known trailing lines.
        let filler = stamped(&format!("[svc] {}", "x".repeat(200)));
        let mut body = String::new();
        for _ in 0..6000 {
            body.push_str(&filler);
            body.push('\n');
        }
        body.push_str(&stamped("[svc] penultimate"));
        body.push('\n');
        body.push_str(&stamped("[svc] final"));
        std::fs::write(&path, body).expect("write log");

        let got = tail_run_log(&path, 2);
        // Exactly the newest two lines, and no line is a byte-cut fragment (all parse a
        // stamp — the window-cut leader was dropped).
        let texts: Vec<&str> = got.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(texts, vec!["[svc] penultimate", "[svc] final"]);
        assert!(got.iter().all(|(stamp, _)| *stamp != tracefile::ZERO_STAMP));
    }
}
