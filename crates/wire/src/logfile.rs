//! Bounded tail read-back of a run's `run.log`, for the on-attach backfill: the daemon keeps
//! no log ring, so a finished run's output is otherwise lost to `afkd top`. Each line is a
//! 19-byte civil stamp, a space and the text. The read is byte-bounded, so a multi-MB log
//! never reads whole; an unparseable stamp keeps the whole line with a zero stamp.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use afkd_engine::logclock::StampTime;

use crate::tracefile;

/// How many trailing bytes of a `run.log` the tail reads: well over the ring's capacity in
/// lines, even for chatty output.
const TAIL_CAP_BYTES: u64 = 1 << 20; // 1 MiB

/// The last `max_lines` lines of `run.log` at `path`, split into stamp and text; empty on any
/// failure. When the window starts mid-file its first, cut line is dropped; a killed run's
/// final unterminated line is kept.
#[must_use]
pub fn tail_run_log(path: &Path, max_lines: usize) -> Vec<(StampTime, String)> {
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
    // `lines()` keeps a final unterminated line. A window that started mid-file begins with a
    // cut fragment, so drop it.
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

/// Splits one `run.log` line into stamp and text. A prefix that does not parse keeps the
/// whole line under [`tracefile::ZERO_STAMP`].
fn split_stamp(line: &str) -> (StampTime, String) {
    // `get(..19)` is `Some` only on a char boundary, so it never splits a scalar.
    if line.as_bytes().get(19) == Some(&b' ') {
        if let Some(prefix) = line.get(..19) {
            let stamp = tracefile::parse_at(prefix);
            if stamp != tracefile::ZERO_STAMP {
                // Byte 19 is an ASCII space, so byte 20 is a char boundary.
                return (stamp, line[20..].to_string());
            }
        }
    }
    (tracefile::ZERO_STAMP, line.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::log::RUN_LOG_FILE;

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
    fn a_short_broken_or_oversized_log_tails_without_panic() {
        // Neither a missing file nor an empty one panics or errors — both backfill
        // nothing.
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            tail_run_log(&dir.path().join("absent.log"), 10),
            [] as [(StampTime, String); 0]
        );
        let empty = dir.path().join(RUN_LOG_FILE);
        std::fs::write(&empty, "").expect("touch");
        assert_eq!(tail_run_log(&empty, 10), [] as [(StampTime, String); 0]);

        // A killed run's final unterminated line is kept, and a line whose stamp prefix
        // does not parse degrades to the zero stamp with the whole line as text.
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

        // The byte bound: a run.log longer than the window drops the first (byte-cut)
        // fragment so no half line is emitted, and still yields the newest lines.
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

        let got = tail_run_log(&path, usize::MAX);
        // The whole window, ending on the newest two lines, and no line is a byte-cut
        // fragment (all parse a stamp — the window-cut leader was dropped).
        let texts: Vec<&str> = got.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(
            texts[texts.len() - 2..],
            ["[svc] penultimate", "[svc] final"]
        );
        assert!(
            got.len() < 6002,
            "the window cut the oldest lines: {}",
            got.len()
        );
        assert!(got.iter().all(|(stamp, _)| *stamp != tracefile::ZERO_STAMP));
    }
}
