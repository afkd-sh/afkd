//! Per-service line prefixing: the small effectful sink that makes every console
//! line a service produces self-identifying by stamping a `[service-name]` label
//! on it, so concurrent output from several services under one headless `afkd` is
//! attributable at a glance.
//!
//! This is the layer that already multiplexes per-service output (the command
//! runner), so the *policy* (label rendering + alignment) and the *streaming
//! effect* ([`drain_capturing`], draining a child pipe into the run's [`LogSink`],
//! ADR-0027) live here rather than in the pure engine. The service name flows in
//! as plain adapter data — a [`LinePrefix`] held by the
//! [`crate::command::ShellCommandRunner`], built once at construction — with no new
//! config DSL surface and no new field on the engine's `RunContext`.

use std::io::BufRead;

use afkd_engine::log::{LogSink, LogStream};

/// The fully-rendered prefix bytes for one service's output (e.g. `"[tg]      "`),
/// prepended to every line that service emits.
///
/// Built once per service at runner-construction time and held thereafter, so the
/// rendering (including the alignment padding) happens a single time rather than
/// per line.
#[derive(Debug, Clone)]
pub struct LinePrefix {
    /// The rendered prefix, ready to write verbatim ahead of each line's bytes.
    rendered: String,
}

impl LinePrefix {
    /// Render an **aligned** prefix: `"[" + name + "]"`, right-padded with spaces so
    /// the closing bracket sits in a fixed column of `name_field_width + 2` (the two
    /// brackets), then one separating space. With `name_field_width` set to the
    /// longest service name across the config, every service's message text starts in
    /// the same column regardless of name length.
    ///
    /// Width is measured in bytes; service names are expected to be ASCII-ish
    /// identifiers. A `name` longer than `name_field_width` simply gets no padding
    /// (the label is never truncated).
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

    /// Render an un-padded prefix `"[name] "` — `aligned(name, name.len())`. Used by
    /// single-service callers and unit tests where there is no cross-service column
    /// to align to.
    pub fn plain(name: &str) -> Self {
        Self::aligned(name, name.len())
    }

    /// A **truly empty** prefix — no `[service]` label, no separating space (ADR-0042).
    /// The interactive TUI log view is already per-service and its header shows the
    /// name, so its wiring drops the service segment; the `[source]` / narration tags
    /// survive because they are appended *after* this empty prefix.
    pub fn empty() -> Self {
        Self {
            rendered: String::new(),
        }
    }

    /// The rendered prefix bytes, prepended to each line by [`drain_capturing`] (the
    /// streamed child output) and [`emit_line`] (the runner's own narration).
    pub fn as_bytes(&self) -> &[u8] {
        self.rendered.as_bytes()
    }
}

/// Render a streamed child line's **source tag** onto its service `prefix`: the
/// `[<source>]` / `[<source>:err]` label that says *which* child produced the
/// line and on which stream (the service-log overhaul).
///
/// This is the **one** place the source-tag form is rendered, shared by both
/// runners (`run_cmd` and the worker). Pure: bytes in, bytes out, no sink and no
/// process.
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

/// Emit a single already-built narration `line` through `sink` on `stream`, framed with
/// `prefix` **byte-identically** to a child output line (ADR-0027). `line` carries its
/// own trailing `\n`; the framing reuses [`assemble`], so a narration line and a child
/// line are indistinguishable in how they wear the `[name]` prefix. Best-effort, like
/// every other sink write — it never faults.
pub fn emit_line(sink: &dyn LogSink, prefix: &[u8], stream: LogStream, line: &[u8]) {
    sink.write_line(stream, &assemble(prefix, line));
}

/// Assemble one output line: `prefix ++ chunk` in a single freshly-sized buffer (byte
/// for byte, no synthesised newline). The **one** place a line is built, shared by
/// [`drain_capturing`] and [`emit_line`] so the destinations can never drift in how they
/// frame a line. A stamped transcript under the sink (`run.log`, the
/// headless console) ends an unterminated record itself
/// ([`StampingSink`](afkd_engine::log::StampingSink)), so the framing here, like the
/// capture, stays the child's own bytes.
fn assemble(prefix: &[u8], chunk: &[u8]) -> Vec<u8> {
    let mut line = Vec::with_capacity(prefix.len() + chunk.len());
    line.extend_from_slice(prefix);
    line.extend_from_slice(chunk);
    line
}

/// Drain `reader` line by line to EOF: when `sink` is `Some((sink, prefix))`, stream
/// each line through it on `stream`, framed with `prefix` and tagged with the emitting
/// trace `node` (ADR-0027, ADR-0068); when `capture`, also keep the child's bytes,
/// unprefixed. The one framing loop every child pipe drains through — a `run_cmd`, a
/// v2 `sh(...)` call (which hands its capture back as the result's `stdout`/`stderr`),
/// and the workers (which hand theirs to `classify()`).
///
/// Operates on **bytes**: a line is everything up to and including the next `\n`
/// (`read_until`), so non-UTF-8 output passes through losslessly, and a final chunk
/// without a trailing newline is still framed verbatim — no newline is synthesised (a
/// stamped sink ends the record, see [`assemble`]). Lines reach the sink as the child
/// emits them, not once it exits. A `node` of `None` is the node-blind default
/// (`write_line`).
///
/// Returns the **number of lines** read — free here, since the loop sees every line, so
/// a caller can surface a node's output size with no second read; a final line with no
/// trailing newline still counts — and the captured bytes (empty unless `capture`).
/// Best-effort: EOF or a read error ends the drain and keeps what was already read. The
/// sink itself never faults (its contract), so only a read error stops the loop.
pub fn drain_capturing(
    mut reader: impl BufRead,
    sink: Option<(&dyn LogSink, &[u8])>,
    stream: LogStream,
    node: Option<u64>,
    capture: bool,
) -> (u64, Vec<u8>) {
    let mut chunk = Vec::new();
    let mut lines = 0;
    let mut captured = Vec::new();
    loop {
        chunk.clear();
        match reader.read_until(b'\n', &mut chunk) {
            Ok(0) | Err(_) => return (lines, captured),
            Ok(_) => {
                if let Some((sink, prefix)) = sink {
                    sink.write_line_tagged(stream, &assemble(prefix, &chunk), node);
                }
                lines += 1;
                if capture {
                    captured.extend_from_slice(&chunk);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_pads_short_names_to_a_common_column() {
        // The widest name in the config is `selfdev` (7); a shorter `tg` is padded
        // so both closing brackets — and thus both message columns — line up.
        let tg = LinePrefix::aligned("tg", 7);
        let selfdev = LinePrefix::aligned("selfdev", 7);
        assert_eq!(tg.as_bytes(), b"[tg]      ");
        assert_eq!(selfdev.as_bytes(), b"[selfdev] ");
        assert_eq!(tg.as_bytes().len(), selfdev.as_bytes().len());
    }

    #[test]
    fn plain_is_unpadded() {
        assert_eq!(LinePrefix::plain("tg").as_bytes(), b"[tg] ");
    }

    #[test]
    fn empty_renders_no_bytes() {
        // ADR-0042: the interactive path drops the `[service]` segment entirely, so
        // the `[source]`/narration tag that follows starts at column 0.
        assert_eq!(LinePrefix::empty().as_bytes(), b"");
    }

    use afkd_engine::log::StdioSink;
    use afkd_engine::testutil::RecordingSink;
    use std::sync::Mutex;

    /// A **node-blind** capturing sink: it implements only `write_line`, so it is
    /// reached through [`LogSink::write_line_tagged`]'s *default forward*. That is
    /// exactly the subject here — `drain_capturing` always calls the tagged entry, so a
    /// terminal/file/JSON sink (which overrides nothing) only sees a line at all
    /// because the default drops the tag and forwards. `engine::testutil`'s shared
    /// `RecordingSink` overrides the tagged entry, so using it here would delete this
    /// proof silently; this one therefore stays local.
    struct NodeBlindSink(Mutex<Vec<(LogStream, Vec<u8>)>>);
    impl LogSink for NodeBlindSink {
        fn write_line(&self, stream: LogStream, line: &[u8]) {
            self.0.lock().unwrap().push((stream, line.to_vec()));
        }
    }

    #[test]
    fn drain_capturing_tags_each_line_with_the_node() {
        // ADR-0068: every streamed line carries the emitting trace node, so an
        // attached observer can scope a `run_cmd`'s body under its own run-tree leaf.
        let sink = RecordingSink::new();
        drain_capturing(
            &b"a\nb\n"[..],
            Some((&sink, b"[x] ")),
            LogStream::Stdout,
            Some(7),
            false,
        );
        assert_eq!(
            sink.tagged(),
            vec![
                (Some(7), b"[x] a\n".to_vec()),
                (Some(7), b"[x] b\n".to_vec()),
            ],
        );
    }

    #[test]
    fn drain_capturing_prefixes_each_line_with_its_stream() {
        // The sink path assembles each line as `prefix ++ line` and tags it with the
        // stream — so a capturing sink retains the same bytes the console path would
        // have printed.
        let sink = NodeBlindSink(Mutex::new(Vec::new()));
        drain_capturing(
            &b"a\nb\n"[..],
            Some((&sink, b"[x] ")),
            LogStream::Stderr,
            None,
            false,
        );
        let seen = sink.0.lock().unwrap();
        assert_eq!(
            *seen,
            vec![
                (LogStream::Stderr, b"[x] a\n".to_vec()),
                (LogStream::Stderr, b"[x] b\n".to_vec()),
            ],
        );
    }

    #[test]
    fn drain_capturing_returns_the_line_count() {
        // The count is free from the framing loop (ADR-0068): a 3-line stream reads
        // 3, an empty stream reads 0, and a final line with no trailing newline still
        // counts — `read_until` yields it as one non-empty read before EOF.
        let lines = |input: &[u8], sink: &NodeBlindSink| {
            drain_capturing(input, Some((sink, b"")), LogStream::Stdout, None, false).0
        };
        let sink = NodeBlindSink(Mutex::new(Vec::new()));
        assert_eq!(lines(b"a\nb\nc\n", &sink), 3);
        assert_eq!(
            lines(b"a\nb\nc", &sink),
            3,
            "a final line with no trailing newline still counts",
        );
        let empty = NodeBlindSink(Mutex::new(Vec::new()));
        assert_eq!(lines(b"", &empty), 0);
        assert!(
            empty.0.lock().unwrap().is_empty(),
            "an empty input writes nothing"
        );
    }

    #[test]
    fn emit_line_frames_like_a_drained_line() {
        // A narration line is framed exactly like a child line: `prefix ++ line`,
        // with the line's own trailing newline preserved.
        let sink = NodeBlindSink(Mutex::new(Vec::new()));
        emit_line(&sink, b"[x] ", LogStream::Stderr, b"run_cmd: y\n");
        let seen = sink.0.lock().unwrap();
        assert_eq!(
            *seen,
            vec![(LogStream::Stderr, b"[x] run_cmd: y\n".to_vec())]
        );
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
        // unprefixed (invalid UTF-8 and the unterminated line included), while the
        // sink still sees every prefixed line; without it, nothing is kept.
        let input = adversarial_stream();
        let recording = NodeBlindSink(Mutex::new(Vec::new()));
        let (lines, captured) = drain_capturing(
            &input[..],
            Some((&recording, b"[svc] ")),
            LogStream::Stdout,
            None,
            true,
        );
        assert_eq!((lines, captured), (6, input.clone()));
        let recorded: Vec<Vec<u8>> = recording
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, l)| l.clone())
            .collect();
        assert_eq!(recorded.len(), 6, "six framed lines: {recorded:?}");
        // Non-UTF-8 bytes pass through the framing unchanged.
        assert_eq!(recorded[2], b"[svc] raw \xFF\xFE\n");
        assert!(
            recorded
                .concat()
                .ends_with("[svc] no trailing newline här".as_bytes()),
            "the unterminated final line is prefixed but gains no newline",
        );
        let (lines, captured) = drain_capturing(
            &input[..],
            Some((&recording, b"")),
            LogStream::Stdout,
            None,
            false,
        );
        assert_eq!((lines, captured), (6, Vec::new()));
        // And the StdioSink itself does not panic on a real line.
        StdioSink.write_line(LogStream::Stdout, b"");
    }

    #[test]
    fn drain_capturing_returns_raw_bytes_and_streams_prefixed_lines() {
        // With a sink: the returned bytes are the UNPREFIXED child output (what
        // `classify` must see), while the sink records each line FRAMED with the
        // prefix and tagged with the stream — the dual job in one drain.
        let sink = NodeBlindSink(Mutex::new(Vec::new()));
        let (_, raw) = drain_capturing(
            &b"hello\nworld\n"[..],
            Some((&sink, b"[svc] ")),
            LogStream::Stdout,
            None,
            true,
        );
        assert_eq!(raw, b"hello\nworld\n", "returned bytes are unprefixed");
        let seen = sink.0.lock().unwrap();
        assert_eq!(
            *seen,
            vec![
                (LogStream::Stdout, b"[svc] hello\n".to_vec()),
                (LogStream::Stdout, b"[svc] world\n".to_vec()),
            ],
        );
    }

    #[test]
    fn drain_capturing_without_a_sink_returns_the_same_bytes_and_records_nothing() {
        // `None` (the headless path): the same raw bytes come back, and nothing is
        // streamed — the worker drains exactly as before this seam.
        let (_, raw) = drain_capturing(&b"a\nb"[..], None, LogStream::Stderr, None, true);
        assert_eq!(
            raw, b"a\nb",
            "trailing partial line is accumulated verbatim"
        );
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

    #[test]
    fn source_tagged_line_shares_the_narration_column() {
        // A streamed line and a narration line both place their tag immediately
        // after the same `[svc] ` prefix, so the two columns line up byte-for-byte.
        // The streamed line is assembled exactly like any other child line.
        let streamed = assemble(
            &source_prefix(b"[svc] ", "cargo", LogStream::Stdout),
            b"running 42 tests\n",
        );
        assert_eq!(streamed, b"[svc] [cargo] running 42 tests\n");

        // The narration line frames its aligned tag through the same `assemble`, after
        // the same `[svc] ` prefix — so both tags start in the column right after it.
        let narration = assemble(
            b"[svc] ",
            format!("{} run_cmd: cargo test\n", afkd_engine::narrate::tag("RUN")).as_bytes(),
        );
        let after_prefix = |line: &[u8]| line[b"[svc] ".len()] == b'[';
        assert!(after_prefix(&streamed), "streamed tag follows the prefix");
        assert!(after_prefix(&narration), "narration tag follows the prefix");
    }
}
