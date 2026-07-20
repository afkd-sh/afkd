//! The log-capture adapter over the engine's [`LogSink`] seam (ADR-0027) — the
//! **sibling of [`ChannelReporter`](crate::event::ChannelReporter)**.
//!
//! Where today a service's prefixed output streams to the real `stdout`/`stderr`,
//! the interactive front-end installs a [`ChannelLogSink`] instead: each prefixed
//! line is transcribed onto an `mpsc` channel as a [`LogLine`], drained by the
//! shell's tick loop into the per-service [`LogRing`](crate::logring::LogRing) the
//! log view reads. Nothing reaches the terminal, so the `ratatui` alternate screen
//! is never corrupted.
//!
//! Each sink is **bound to one service name** (like a
//! [`ReportHandle`](afkd_engine::report::ReportHandle) binds a name): the engine
//! `LogSink::write_line` carries only the stream + bytes, so the service identity is
//! stamped here, at construction, by the wiring that builds one sink per service over
//! one shared `SyncSender`. The channel is **bounded and best-effort**: a full or
//! closed channel drops the line rather than ever blocking or panicking a service fire
//! (ADR-0027).

use std::sync::mpsc::SyncSender;
use std::sync::Arc;

use afkd_engine::log::{LogSink, LogStream};
use afkd_engine::logclock::{LogClock, StampTime};

/// One captured log line, tagged with the service it came from and its stream. The
/// shell folds it into that service's [`LogRing`](crate::logring::LogRing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// The service whose output this line is.
    pub service: String,
    /// Which standard stream the line came from.
    pub stream: LogStream,
    /// The civil time the line was captured (ADR-0042): the **structured**
    /// [`StampTime`] (not a formatted date string), so the pure view can render the
    /// time-only `HH:MM:SS.mmm` stamp *and* derive day markers by comparing adjacent
    /// entries' dates. Read once per physical line from this sink's [`LogClock`].
    pub stamp: StampTime,
    /// The captured line text — the `[source]`/narration tag plus message, decoded
    /// lossily, sanitized, and with the trailing newline trimmed so the view stores
    /// one logical line per ring entry. It carries **no** date and **no** `[service]`
    /// label on the TUI path (both are dropped by the interactive wiring, ADR-0042).
    pub line: String,
    /// The run-tree node that emitted the line (ADR-0068), or `None` for a line outside
    /// any node. Threaded through [`LogSink::write_line_tagged`], folded onto the ring's
    /// [`LogEntry`](crate::logring::LogEntry), so the run-tree view can show a leaf's own
    /// output beneath it. A plain [`write_line`](LogSink::write_line) leaves it `None`.
    pub node: Option<u64>,
}

/// The [`LogSink`] the app attaches per service: every prefixed line is transcribed
/// to a [`LogLine`] (tagged with this sink's bound `service`) and sent on the shared
/// **bounded** channel. The [`SyncSender`] is already `Sync` (rustc ≥ 1.96), so the
/// sink needs no `Mutex` — one service's stdout and stderr drains share the bare sender
/// across threads. A send that fails — the receiver (the shell) is gone
/// (`TrySendError::Disconnected`) or the bounded channel is full
/// (`TrySendError::Full`) — **drops** the line: the log view is a best-effort observer,
/// never back-pressure on the run (ADR-0027). `try_send` never blocks, so a chatty
/// service whose lines outrun the shell's drain loses a line rather than stalling its
/// fire.
///
/// On the interactive path this sink also **owns the per-physical-line split and the
/// civil-time read** that `StampingSink` performs headless (ADR-0042): the interactive
/// stack drops `StampingSink`, so this sink reads its [`LogClock`] once per physical
/// line and carries the structured [`StampTime`] onto each [`LogLine`], while the
/// stored text stays date-free.
pub struct ChannelLogSink {
    service: String,
    tx: SyncSender<LogLine>,
    clock: Arc<dyn LogClock>,
}

impl ChannelLogSink {
    /// Build a sink that tags every captured line with `service`, stamps it with the
    /// civil time read from `clock`, and sends it on `tx`, the bounded log channel's
    /// [`SyncSender`].
    pub fn new(
        service: impl Into<String>,
        tx: SyncSender<LogLine>,
        clock: Arc<dyn LogClock>,
    ) -> Self {
        Self {
            service: service.into(),
            tx,
            clock,
        }
    }

    /// Transcribe one already-split physical line's bytes to a [`LogLine`] tagged with
    /// `node` and send it best-effort. Reads the clock once (per physical line), decodes
    /// lossily, trims the single trailing `\r?\n`, and [`sanitize_log_line`]s the text.
    fn send_one(&self, stream: LogStream, chunk: &[u8], node: Option<u64>) {
        let text = String::from_utf8_lossy(chunk);
        let trimmed = text.trim_end_matches('\n').trim_end_matches('\r');
        let log = LogLine {
            service: self.service.clone(),
            stream,
            stamp: self.clock.now_local(),
            line: sanitize_log_line(trimmed),
            node,
        };
        // Best-effort (ADR-0027): `try_send` returns immediately. A full bounded
        // channel (`Full`) or a gone receiver (`Disconnected`) drops the line — never
        // block, never panic, never fault the fire.
        let _ = self.tx.try_send(log);
    }

    /// Decompose `line` on every interior `\n` and transcribe **each physical line**
    /// separately (mirroring `StampingSink`), tagging each with `node`. The one split site
    /// [`write_line`](Self::write_line) (node `None`) and
    /// [`write_line_tagged`](Self::write_line_tagged) share.
    fn split_and_send(&self, stream: LogStream, line: &[u8], node: Option<u64>) {
        // `split_inclusive` yields nothing for an empty slice; preserve the prior
        // behaviour (one empty line) so the change is a pure superset.
        if line.is_empty() {
            self.send_one(stream, b"", node);
            return;
        }
        for chunk in line.split_inclusive(|&b| b == b'\n') {
            self.send_one(stream, chunk, node);
        }
    }
}

impl LogSink for ChannelLogSink {
    /// Decompose `line` on every interior `\n` and transcribe **each physical line**
    /// separately (mirroring `StampingSink`), so no ring entry ever holds an embedded
    /// newline. For each physical line the clock is read once and the text is
    /// [`sanitize_log_line`]d — the **universal, no-bypass printable-cell guarantee**: every
    /// interactive line passes through this one inner sink, so the stored `line` is
    /// guaranteed free of ANSI escapes and embedded control bytes, and the corruption
    /// that desyncs `ratatui`'s cell model from the terminal cannot reach the log view.
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        self.split_and_send(stream, line, None);
    }

    /// The node-tagged transcription (ADR-0068): the run's child-output paths carry each
    /// line's emitting node, so the run-tree view can scope a leaf's body under it. The
    /// same per-physical-line split + sanitize as [`write_line`](Self::write_line).
    fn write_line_tagged(&self, stream: LogStream, line: &[u8], node: Option<u64>) {
        self.split_and_send(stream, line, node);
    }
}

/// Turn one already-trailing-trimmed logical line into printable, single-logical-line
/// text so every surviving char is a renderable cell. A pure `&str → String` transform
/// (one allocation), total over its input, so it preserves ADR-0027's best-effort,
/// no-panic semantics:
///
/// - **ANSI CSI/SGR**: an `ESC` (`\x1b`) followed by `[` opens a CSI; the whole sequence
///   is dropped up to and including its final byte in `@`..=`~` (0x40–0x7E), covering SGR
///   `…m` and every other CSI form. An unterminated CSI is dropped to end of line.
/// - **Other escapes / lone `ESC`**: any other `\x1b` drops just the `ESC` byte (no
///   OSC/DCS state machine); its payload, if any, is then handled per-char below.
/// - **Tab** (`\t`) becomes a single space.
/// - **All other C0 controls** (0x00–0x1F) **and DEL** (0x7F) are dropped — this is where
///   an *embedded* `\r` is neutralized in place, so `foo\rbar` renders as `foobar`.
/// - Every other char — all printable Unicode, including multi-byte — passes unchanged.
///
/// **Public** because the live capture is not the only producer of ring text: the on-attach
/// backfill reads a run's persisted `run.log` — raw child bytes, escapes and all — straight off
/// disk, and must produce the *same* text this sink would have produced for the same source
/// line. Sharing this one transform is what makes the two paths byte-identical (asserted by the
/// `app::parity` log-text assertion) and is what lets the ring's [`LogSeam`](crate::LogSeam)
/// key the backfill↔live overlap on content at all.
pub fn sanitize_log_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // A CSI (`ESC [`) runs to its final byte in 0x40–0x7E; consume the
                // whole sequence, including an unterminated one (to end of line). Any
                // other escape drops just the `ESC`, leaving its payload to fall through.
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for p in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&p) {
                            break;
                        }
                    }
                }
            }
            '\t' => out.push(' '),
            c if (c as u32) < 0x20 || c == '\x7f' => {} // other C0 controls + DEL: drop
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// A fixed-instant clock so the stamp is deterministic — mirrors the `engine::log`
    /// test double.
    struct FixedClock(StampTime);

    impl LogClock for FixedClock {
        fn now_local(&self) -> StampTime {
            self.0
        }
    }

    fn fixed() -> StampTime {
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

    /// A `ChannelLogSink` over a fixed clock, so the captured `stamp` is deterministic.
    fn sink(service: &str, tx: SyncSender<LogLine>) -> ChannelLogSink {
        ChannelLogSink::new(service, tx, Arc::new(FixedClock(fixed())))
    }

    /// A generously-sized bounded channel for the tests that only check tagging /
    /// trimming (never the full-drop edge), matching the production `sync_channel`.
    fn channel() -> (
        std::sync::mpsc::SyncSender<LogLine>,
        std::sync::mpsc::Receiver<LogLine>,
    ) {
        mpsc::sync_channel(64)
    }

    #[test]
    fn each_line_is_tagged_with_the_bound_service_stream_and_stamp() {
        let (tx, rx) = channel();
        let s = sink("deploy_stage", tx);
        s.write_line(LogStream::Stdout, b"[deploy_stage] hello\n");
        s.write_line(LogStream::Stderr, b"[deploy_stage] oops\n");
        let got: Vec<LogLine> = rx.try_iter().collect();
        assert_eq!(
            got,
            vec![
                LogLine {
                    service: "deploy_stage".into(),
                    stream: LogStream::Stdout,
                    stamp: fixed(),
                    line: "[deploy_stage] hello".into(),
                    node: None,
                },
                LogLine {
                    service: "deploy_stage".into(),
                    stream: LogStream::Stderr,
                    stamp: fixed(),
                    line: "[deploy_stage] oops".into(),
                    node: None,
                },
            ],
        );
    }

    #[test]
    fn a_captured_line_carries_the_structured_stamp_and_a_date_free_text() {
        // The captured `LogLine` carries the structured `StampTime` (not a
        // baked date string), and its `line` is free of any date and of any `[service]`
        // segment — the interactive wiring supplies neither. Only the `[source]`/tag +
        // message reach the ring.
        let (tx, rx) = channel();
        let s = sink("svc", tx);
        s.write_line(LogStream::Stdout, b"[cargo] running 42 tests\n");
        let got = rx.recv().unwrap();
        assert_eq!(got.stamp, fixed());
        assert_eq!(got.line, "[cargo] running 42 tests");
        // No `yymmdd hh:mm:ss.sss` date and no `[svc]` label baked into the text.
        assert!(!got.line.contains("260626"));
        assert!(!got.line.contains("[svc]"));
    }

    #[test]
    fn the_trailing_newline_is_trimmed_to_one_logical_line() {
        // Both a `\r\n` and a `\r`-only terminator collapse to one logical entry: the
        // trailing trim drops the terminator, so each yields exactly one `LogLine` .
        let (tx, rx) = channel();
        let s = sink("svc", tx);
        s.write_line(LogStream::Stdout, b"line\r\n");
        s.write_line(LogStream::Stdout, b"line\r");
        let got: Vec<LogLine> = rx.try_iter().collect();
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|l| l.line == "line"));
    }

    #[test]
    fn an_embedded_carriage_return_collapses_in_place() {
        // An *embedded* `\r` (not the terminator) is neutralized in place, so the
        // stored line carries no literal `\r` and reads as one logical line.
        let (tx, rx) = channel();
        let s = sink("svc", tx);
        s.write_line(LogStream::Stdout, b"[svc] foo\rbar\n");
        let line = rx.recv().unwrap().line;
        assert_eq!(line, "[svc] foobar");
        assert!(!line.contains('\r'));
    }

    #[test]
    fn ansi_escape_sequences_are_stripped() {
        // SGR colour escapes are removed wholesale — neither the `ESC` byte nor the
        // bracketed parameters survive into the rendered cell text.
        let (tx, rx) = channel();
        let s = sink("svc", tx);
        s.write_line(LogStream::Stdout, b"\x1b[31mred\x1b[0m\n");
        let line = rx.recv().unwrap().line;
        assert_eq!(line, "red");
        assert!(!line.contains('\x1b'));
        assert!(!line.contains("[31m"));
        assert!(!line.contains("[0m"));
    }

    #[test]
    fn tabs_become_single_spaces() {
        // A tab is mapped to one space, so no `\t` reaches the cell model (its
        // tab-stop expansion is the terminal's job, which the log view never reaches).
        let (tx, rx) = channel();
        let s = sink("svc", tx);
        s.write_line(LogStream::Stdout, b"a\tb\n");
        let line = rx.recv().unwrap().line;
        assert_eq!(line, "a b");
        assert!(!line.contains('\t'));
    }

    #[test]
    fn a_send_after_the_receiver_drops_is_silently_ignored() {
        // Best-effort (ADR-0027): a closed channel must never block or panic a fire.
        let (tx, rx) = channel();
        let s = sink("svc", tx);
        drop(rx);
        s.write_line(LogStream::Stdout, b"[svc] dropped\n"); // no panic
    }

    #[test]
    fn a_full_bounded_channel_drops_without_blocking_or_panicking() {
        // ADR-0027 best-effort under backpressure: a bounded channel whose receiver
        // has not drained must DROP further lines (never block the fire, never panic).
        // A capacity-1 channel filled once cannot accept a second line — and the
        // `try_send` returns at once rather than parking the writer.
        let (tx, rx) = mpsc::sync_channel(1);
        let s = sink("svc", tx);
        s.write_line(LogStream::Stdout, b"[svc] first\n"); // fills the one slot
                                                           // The channel is now full; this line is dropped, not blocked-on.
        s.write_line(LogStream::Stdout, b"[svc] dropped-overflow\n");
        // Exactly the first line is retained; the overflow was dropped best-effort.
        let got: Vec<LogLine> = rx.try_iter().collect();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].line, "[svc] first");
    }

    #[test]
    fn a_multiline_write_yields_one_logline_per_physical_line() {
        // The capture boundary must never store an embedded newline. A single
        // multi-line `write_line` is decomposed into one `LogLine` per physical line,
        // each newline-free, each carrying the structured stamp and a date-free text
        // (no `StampingSink` wrapper on the interactive path anymore).
        let (tx, rx) = channel();
        let s = sink("svc", tx);
        s.write_line(LogStream::Stdout, b"[svc] a\nb\nc\n");
        let got: Vec<LogLine> = rx.try_iter().collect();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].line, "[svc] a");
        assert_eq!(got[1].line, "b");
        assert_eq!(got[2].line, "c");
        assert!(got.iter().all(|l| l.stamp == fixed()));
        assert!(got.iter().all(|l| !l.line.contains('\n')));
    }

    #[test]
    fn a_tagged_write_carries_the_node_onto_each_logline() {
        // ADR-0068: `write_line_tagged` folds its node onto every physical line's
        // `LogLine`, while a plain `write_line` leaves `None` (a line outside any node).
        let (tx, rx) = channel();
        let s = sink("svc", tx);
        s.write_line_tagged(LogStream::Stdout, b"[svc] a\nb\n", Some(9));
        s.write_line(LogStream::Stdout, b"[svc] untagged\n");
        let got: Vec<LogLine> = rx.try_iter().collect();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].node, Some(9));
        assert_eq!(got[1].node, Some(9), "every physical line carries the tag");
        assert_eq!(got[2].node, None, "a plain write is node-blind");
    }

    #[test]
    fn non_utf8_bytes_are_decoded_lossily_without_panic() {
        let (tx, rx) = channel();
        let s = sink("svc", tx);
        s.write_line(LogStream::Stdout, &[0xFF, b'\n']);
        // The replacement char is fine; the point is no panic and a line arrives.
        assert!(!rx.recv().unwrap().line.is_empty());
    }
}
