//! The log-capture adapter over the engine's [`LogSink`] seam (ADR-0027).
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
//! closed channel drops the line rather than ever blocking or panicking a service run
//! (ADR-0027).

use std::sync::mpsc::SyncSender;
use std::sync::Arc;

use afkd_engine::log::{LogSink, LogStream};
use afkd_engine::logclock::{LogClock, StampTime};
use afkd_engine::logtext::sanitize_log_line;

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
/// run.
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
        // block, never panic, never fault the run.
        let _ = self.tx.try_send(log);
    }
}

impl LogSink for ChannelLogSink {
    /// Decompose `line` on every interior `\n` and transcribe **each physical line**
    /// separately (mirroring `StampingSink`), so no ring entry ever holds an embedded
    /// newline. For each physical line the clock is read once and the text is
    /// [`sanitize_log_line`]d (the shared transform in
    /// [`afkd_engine::logtext`]) — the **universal, no-bypass printable-cell guarantee**:
    /// every interactive line passes through this one inner sink, so the stored `line` is
    /// guaranteed free of ANSI escapes, embedded control bytes and invisible bidi
    /// overrides, and the corruption that desyncs `ratatui`'s cell model from the terminal
    /// cannot reach the log view.
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        self.write_line_tagged(stream, line, None);
    }

    /// The node-tagged transcription (ADR-0068): the run's child-output paths carry each
    /// line's emitting node, so the run-tree view can scope a leaf's body under it. The
    /// same per-physical-line split + sanitize as [`write_line`](Self::write_line).
    fn write_line_tagged(&self, stream: LogStream, line: &[u8], node: Option<u64>) {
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

    #[test]
    fn a_write_becomes_one_tagged_line_per_physical_line() {
        // (case, stream, the bytes written, the node it is tagged with → the stored texts).
        // Every physical line carries the bound service, the stream, the clock's structured
        // stamp and the node; its text is date-free, label-free and sanitized.
        let hostile = "[kanban] \x1b[31m部署\x1b[0m foo\rbar \u{202e}EVIL\u{202c}\tdone\n";
        type Case<'a> = (&'a str, LogStream, &'a [u8], Option<u64>, Vec<&'a str>);
        let cases: Vec<Case> = vec![
            (
                "a plain line",
                LogStream::Stdout,
                b"[cargo] running 42 tests\n",
                None,
                vec!["[cargo] running 42 tests"],
            ),
            (
                "a stderr line keeps its stream",
                LogStream::Stderr,
                b"[deploy_stage] oops\n",
                None,
                vec!["[deploy_stage] oops"],
            ),
            (
                "a CRLF terminator",
                LogStream::Stdout,
                b"line\r\n",
                None,
                vec!["line"],
            ),
            (
                "a CR-only terminator",
                LogStream::Stdout,
                b"line\r",
                None,
                vec!["line"],
            ),
            (
                "a multi-line write splits",
                LogStream::Stdout,
                b"[svc] a\nb\nc\n",
                None,
                vec!["[svc] a", "b", "c"],
            ),
            (
                "an empty write is one empty line",
                LogStream::Stdout,
                b"",
                None,
                vec![""],
            ),
            (
                "a tagged write tags every physical line",
                LogStream::Stdout,
                b"[svc] a\nb\n",
                Some(9),
                vec!["[svc] a", "b"],
            ),
            (
                "non-UTF-8 decodes lossily",
                LogStream::Stdout,
                &[0xFF, b'\n'],
                None,
                vec!["\u{FFFD}"],
            ),
            (
                "escapes, an embedded CR, bidi overrides and a tab never reach the ring",
                LogStream::Stdout,
                hostile.as_bytes(),
                None,
                vec!["[kanban] 部署 foobar EVIL done"],
            ),
        ];
        for (case, stream, bytes, node, want) in cases {
            let (tx, rx) = mpsc::sync_channel(64);
            let s = sink("deploy_stage", tx);
            match node {
                Some(node) => s.write_line_tagged(stream, bytes, Some(node)),
                None => s.write_line(stream, bytes),
            }
            let want: Vec<LogLine> = want
                .into_iter()
                .map(|line| LogLine {
                    service: "deploy_stage".into(),
                    stream,
                    stamp: fixed(),
                    line: line.into(),
                    node,
                })
                .collect();
            assert_eq!(rx.try_iter().collect::<Vec<_>>(), want, "{case}");
        }
    }

    #[test]
    fn a_closed_or_full_channel_drops_without_blocking() {
        // Best-effort (ADR-0027): a gone receiver or a full bounded channel drops the line,
        // never blocking or panicking the run.
        let (tx, rx) = mpsc::sync_channel(1);
        let s = sink("svc", tx);
        s.write_line(LogStream::Stdout, b"[svc] first\n");
        s.write_line(LogStream::Stdout, b"[svc] dropped-overflow\n");
        let got: Vec<String> = rx.try_iter().map(|l| l.line).collect();
        assert_eq!(got, vec!["[svc] first"], "the overflow was dropped");
        drop(rx);
        s.write_line(LogStream::Stdout, b"[svc] dropped\n");
    }
}
