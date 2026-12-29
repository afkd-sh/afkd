//! Per-service line prefixing: the `[service-name]` label that makes every line a
//! service produces attributable, and [`drain_capturing`], the one loop that streams a
//! child pipe into the run's [`LogSink`].

use std::collections::VecDeque;
use std::io::{self, BufRead};

use afkd_engine::log::{LogSink, LogStream};

/// The rendered prefix for one service's output, built once rather than per line.
#[derive(Debug, Clone)]
pub struct LinePrefix {
    /// The rendered prefix, ready to write verbatim ahead of each line's bytes.
    rendered: String,
}

impl LinePrefix {
    /// Renders an aligned prefix: `"[" + name + "]"` padded so every service's text starts in
    /// the same column when `name_field_width` is the longest name, then one space. Width is
    /// in bytes; a longer name is never truncated.
    #[must_use]
    pub fn aligned(name: &str, name_field_width: usize) -> Self {
        let pad = name_field_width.saturating_sub(name.len());
        let mut rendered = String::with_capacity(name.len() + pad + 3);
        rendered.push('[');
        rendered.push_str(name);
        rendered.push(']');
        for _ in 0..pad {
            rendered.push(' ');
        }
        rendered.push(' ');
        Self { rendered }
    }

    /// Renders an un-padded prefix `"[name] "`, for a caller with no column to align to.
    #[must_use]
    pub fn plain(name: &str) -> Self {
        Self::aligned(name, name.len())
    }

    /// An empty prefix, no label and no space (ADR-0042): the TUI's per-service log view
    /// already shows the name; the source and narration tags still follow it.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            rendered: String::new(),
        }
    }

    /// A prefix that is already rendered, as [`as_str`](Self::as_str) gave it: a jail's child
    /// process is handed its daemon's.
    #[must_use]
    pub fn from_rendered(rendered: impl Into<String>) -> Self {
        Self {
            rendered: rendered.into(),
        }
    }

    /// The rendered prefix bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.rendered.as_bytes()
    }

    /// The rendered prefix.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.rendered
    }
}

/// Renders a streamed child line's source tag onto its service `prefix`:
/// `service_prefix ++ "[" ++ source ++ (":err" iff Stderr) ++ "] "`, in the column the
/// narration tags use. The one place the form is rendered, shared by both runners.
#[must_use]
pub fn source_prefix(service_prefix: &[u8], source: &str, stream: LogStream) -> Vec<u8> {
    let suffix: &[u8] = match stream {
        LogStream::Stdout => b"] ",
        LogStream::Stderr => b":err] ",
    };
    let mut rendered = Vec::with_capacity(service_prefix.len() + 1 + source.len() + suffix.len());
    rendered.extend_from_slice(service_prefix);
    rendered.push(b'[');
    rendered.extend_from_slice(source.as_bytes());
    rendered.extend_from_slice(suffix);
    rendered
}

/// Emits one already-built narration `line` through `sink`, framed with `prefix` exactly
/// as a child output line is. Best-effort.
pub fn emit_line(sink: &dyn LogSink, prefix: &[u8], stream: LogStream, line: &[u8]) {
    sink.write_line(stream, &assemble(prefix, line));
}

/// Writes `text` through `sink` a line at a time, each framed with `prefix` and tagged with
/// `node`, as a child's drained output is; with `terminate`, an unterminated last line
/// gets its `\n`, so it never merges into the next record.
///
/// # Errors
///
/// Stops at the first line the sink could not write, with its error.
pub fn emit_text(
    sink: &dyn LogSink,
    prefix: &[u8],
    stream: LogStream,
    text: &[u8],
    node: Option<u64>,
    terminate: bool,
) -> io::Result<()> {
    for chunk in text.split_inclusive(|&byte| byte == b'\n') {
        let mut line = assemble(prefix, chunk);
        if terminate && !chunk.ends_with(b"\n") {
            line.push(b'\n');
        }
        sink.try_write_line_tagged(stream, &line, node)?;
    }
    Ok(())
}

/// Assembles one output line, `prefix ++ chunk`, byte for byte with no synthesised
/// newline: the one place a line is built, so no destination frames one differently. A
/// stamped transcript under the sink ends an unterminated record itself.
fn assemble(prefix: &[u8], chunk: &[u8]) -> Vec<u8> {
    let mut line = Vec::with_capacity(prefix.len() + chunk.len());
    line.extend_from_slice(prefix);
    line.extend_from_slice(chunk);
    line
}

/// Which of the bytes it drains [`drain_capturing`] keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capture {
    /// None of them.
    Nothing,
    /// Every one.
    All,
    /// Those of the last this many lines, the earlier ones let go as it reads, so a
    /// long-lived child cannot grow what is kept without bound.
    LastLines(usize),
}

/// Drains `reader` line by line to EOF: streams each line through `sink`, when given,
/// framed with its prefix and tagged with `node`, and keeps what `capture` names of the
/// child's bytes, unprefixed. The one loop every child pipe drains through.
///
/// A line is everything through the next `\n`, so non-UTF-8 passes losslessly, and a
/// final chunk without one is framed verbatim. Lines reach the sink as the child emits
/// them. Returns the line count and the kept bytes; a read error ends the drain
/// keeping what was read.
pub fn drain_capturing(
    mut reader: impl BufRead,
    sink: Option<(&dyn LogSink, &[u8])>,
    stream: LogStream,
    node: Option<u64>,
    capture: Capture,
) -> (u64, Vec<u8>) {
    let mut chunk = Vec::new();
    let mut lines = 0;
    let mut all = Vec::new();
    let mut last = VecDeque::new();
    while matches!(reader.read_until(b'\n', &mut chunk), Ok(read) if read > 0) {
        if let Some((sink, prefix)) = sink {
            sink.write_line_tagged(stream, &assemble(prefix, &chunk), node);
        }
        lines += 1;
        match capture {
            Capture::Nothing => {}
            Capture::All => all.extend_from_slice(&chunk),
            Capture::LastLines(n) => {
                last.push_back(chunk.clone());
                if last.len() > n {
                    last.pop_front();
                }
            }
        }
        chunk.clear();
    }
    all.extend(last.into_iter().flatten());
    (lines, all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::testutil::RecordingSink;

    #[test]
    fn line_prefix_renders_each_form() {
        let cases: [(LinePrefix, &[u8]); 4] = [
            // The widest name in the config is `selfdev` (7); a shorter `tg` is padded
            // so both closing brackets — and thus both message columns — line up.
            (LinePrefix::aligned("tg", 7), b"[tg]      "),
            (LinePrefix::aligned("selfdev", 7), b"[selfdev] "),
            (LinePrefix::plain("tg"), b"[tg] "),
            // ADR-0042: the interactive path drops the `[service]` segment entirely, so
            // the `[source]`/narration tag that follows starts at column 0.
            (LinePrefix::empty(), b""),
        ];
        for (prefix, expected) in cases {
            assert_eq!(prefix.as_bytes(), expected);
        }
    }

    /// The one fixture the framing is asserted over: everything a child actually emits
    /// and a naive line-splitter gets wrong — a wide/CJK line, a combining-accent line, an
    /// embedded invalid-UTF-8 byte, a blank line, a very long line, and a final line with
    /// **no** trailing newline.
    fn adversarial_stream() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice("汉字とカタカナ — wide\n".as_bytes());
        bytes.extend_from_slice("re\u{0301}sume\u{0301} sparad 😀\n".as_bytes());
        bytes.extend_from_slice(&[b'r', b'a', b'w', b' ', 0xFF, 0xFE, b'\n']);
        bytes.push(b'\n'); // a blank line frames to just the prefix
        bytes.extend_from_slice("x".repeat(4096).as_bytes());
        bytes.push(b'\n');
        bytes.extend_from_slice("no trailing newline här".as_bytes());
        bytes
    }

    #[test]
    fn drain_capturing_keeps_the_raw_bytes_it_streams() {
        // Over the adversarial fixture: capturing keeps exactly the child's bytes,
        // unprefixed (invalid UTF-8 and the unterminated line included) — what
        // `classify` must see — while the sink sees every line framed `prefix ++ line`
        // on the drained stream, tagged with the emitting trace node (ADR-0068), so an
        // observer can scope a `run_cmd`'s body under its own run-tree leaf. The line
        // count is free from the framing loop, the unterminated last line included.
        let input = adversarial_stream();
        let sink = RecordingSink::new();
        let (lines, captured) = drain_capturing(
            &input[..],
            Some((&sink, b"[svc] ")),
            LogStream::Stderr,
            Some(7),
            Capture::All,
        );
        assert_eq!((lines, captured), (6, input.clone()));
        let tagged = sink.tagged();
        assert_eq!(tagged.len(), 6, "six framed lines: {tagged:?}");
        assert!(
            tagged.iter().all(|(node, _)| *node == Some(7)),
            "{tagged:?}"
        );
        assert!(
            sink.lines()
                .iter()
                .all(|(stream, _)| *stream == LogStream::Stderr),
            "every line on its own stream"
        );
        let recorded: Vec<Vec<u8>> = tagged.into_iter().map(|(_, line)| line).collect();
        assert_eq!(recorded[0], "[svc] 汉字とカタカナ — wide\n".as_bytes());
        // Non-UTF-8 bytes pass through the framing unchanged; a blank line frames to
        // just the prefix.
        assert_eq!(recorded[2], b"[svc] raw \xFF\xFE\n");
        assert_eq!(recorded[3], b"[svc] \n");
        assert!(
            recorded
                .concat()
                .ends_with("[svc] no trailing newline här".as_bytes()),
            "the unterminated final line is prefixed but gains no newline",
        );
        // Not capturing keeps nothing, and an empty input writes nothing.
        let (lines, captured) = drain_capturing(
            &input[..],
            Some((&sink, b"")),
            LogStream::Stdout,
            None,
            Capture::Nothing,
        );
        assert_eq!((lines, captured), (6, Vec::new()));
        let empty = RecordingSink::new();
        let (lines, _) = drain_capturing(
            &b""[..],
            Some((&empty, b"")),
            LogStream::Stdout,
            None,
            Capture::All,
        );
        assert_eq!(lines, 0);
        assert!(empty.lines().is_empty(), "an empty input writes nothing");
        // `None` (the headless path): the same raw bytes come back, nothing streamed.
        let (_, raw) = drain_capturing(&input[..], None, LogStream::Stderr, None, Capture::All);
        assert_eq!(raw, input);
        // The last lines are kept byte for byte, the unterminated one included, and the
        // sink still sees every line.
        let tail = [
            b"\n".as_slice(),
            "x".repeat(4096).as_bytes(),
            b"\n",
            "no trailing newline här".as_bytes(),
        ]
        .concat();
        let every = RecordingSink::new();
        for (n, kept) in [
            (0, Vec::new()),
            (3, tail),
            (6, input.clone()),
            (100, input.clone()),
        ] {
            let (lines, captured) = drain_capturing(
                &input[..],
                Some((&every, b"")),
                LogStream::Stderr,
                None,
                Capture::LastLines(n),
            );
            assert_eq!((lines, captured), (6, kept), "the last {n}");
        }
        assert_eq!(every.lines().len(), 4 * 6);
    }

    #[test]
    fn source_prefix_renders_stdout_and_err_forms() {
        // The source tag rides on the service prefix in the literal `[source]`
        // form, with `:err` distinguishing stderr from stdout.
        assert_eq!(
            source_prefix(b"[svc] ", "cargo", LogStream::Stdout),
            b"[svc] [cargo] "
        );
        assert_eq!(
            source_prefix(b"[svc] ", "cargo", LogStream::Stderr),
            b"[svc] [cargo:err] "
        );
    }

    /// A terminal whose stream closes after `room` lines: each later write fails.
    struct ClosesAfter {
        room: std::sync::atomic::AtomicUsize,
        inner: RecordingSink,
    }

    impl LogSink for ClosesAfter {
        fn write_line(&self, stream: LogStream, line: &[u8]) {
            let _ = self.try_write_line_tagged(stream, line, None);
        }

        fn try_write_line_tagged(
            &self,
            stream: LogStream,
            line: &[u8],
            node: Option<u64>,
        ) -> io::Result<()> {
            use std::sync::atomic::Ordering;
            let left = self.room.load(Ordering::SeqCst);
            if left == 0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.room.store(left - 1, Ordering::SeqCst);
            self.inner.write_line_tagged(stream, line, node);
            Ok(())
        }
    }

    #[test]
    fn emit_text_stops_at_the_first_line_its_sink_could_not_write() {
        let sink = ClosesAfter {
            room: 1.into(),
            inner: RecordingSink::new(),
        };
        let written = emit_text(&sink, b"", LogStream::Stdout, b"a\nb\nc", None, false);
        assert_eq!(written.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(sink.inner.texts(), ["a\n"]);
    }
}
