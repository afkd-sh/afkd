//! The log-capture adapter over the engine's [`LogSink`] seam: on the interactive path each
//! line goes onto a channel as a [`LogLine`] instead of the terminal, so nothing corrupts
//! the alternate screen. The engine's `write_line` carries no service, so each sink is bound
//! to one at construction.

use std::sync::mpsc::SyncSender;
use std::sync::Arc;

use afkd_engine::log::{LogSink, LogStream};
use afkd_engine::logclock::{LogClock, StampTime};
use afkd_engine::logtext::sanitize_log_line;

/// One captured log line, tagged with the service it came from and its stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// The service whose output this line is.
    pub service: String,
    /// Which standard stream the line came from.
    pub stream: LogStream,
    /// The capture time, structured so the view can render the time-only stamp and derive
    /// day markers from adjacent entries' dates.
    pub stamp: StampTime,
    /// The line text: tag plus message, sanitized, trailing newline trimmed. It carries no
    /// date and no `[service]` label on this path.
    pub line: String,
    /// The run-tree node that emitted the line, or `None` for a line outside any node.
    pub node: Option<u64>,
}

/// The [`LogSink`] the app attaches per service. A send that fails (receiver gone or
/// channel full) drops the line: the log view is a best-effort observer and never
/// back-pressure on the run. On this path it also owns the per-physical-line split and the
/// clock read that `StampingSink` does headless.
pub struct ChannelLogSink {
    service: String,
    tx: SyncSender<LogLine>,
    clock: Arc<dyn LogClock>,
}

impl std::fmt::Debug for ChannelLogSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelLogSink")
            .field("service", &self.service)
            .field("tx", &self.tx)
            .finish_non_exhaustive()
    }
}

impl ChannelLogSink {
    /// A sink that tags every line with `service`, stamps it from `clock`, and sends it on
    /// `tx`.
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

    /// Transcribes one physical line: reads the clock once, decodes lossily, trims the
    /// trailing `\r?\n`, sanitizes, and sends best-effort.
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
        let _ = self.tx.try_send(log);
    }
}

impl LogSink for ChannelLogSink {
    /// Transcribes each physical line separately, so no ring entry holds an embedded newline.
    /// Every interactive line passes through here, so sanitizing is the no-bypass guarantee
    /// that no escape or control byte desyncs `ratatui`'s cell model from the terminal.
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        self.write_line_tagged(stream, line, None);
    }

    /// The node-tagged transcription, so the run-tree view can scope a leaf's output.
    fn write_line_tagged(&self, stream: LogStream, line: &[u8], node: Option<u64>) {
        // `split_inclusive` yields nothing for an empty slice; send one empty line.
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
        let cases: Vec<Case<'_>> = vec![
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
