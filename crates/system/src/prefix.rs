//! Per-service line prefixing: the small effectful sink that makes every console
//! line a service produces self-identifying by stamping a `[service-name]` label
//! on it, so concurrent output from several services under one headless `afkd` is
//! attributable at a glance.
//!
//! This is the layer that already multiplexes per-service output (the command
//! runner), so the *policy* (label rendering + alignment) and the *streaming
//! effect* ([`pump_to_sink`], draining a child pipe into the run's [`LogSink`],
//! ADR-0027) live here rather than in the pure engine. The service name flows in
//! as plain adapter data — a [`LinePrefix`] held by the
//! [`crate::command::ShellCommandRunner`], built once at construction — with no new
//! config DSL surface and no new field on the engine's `RunContext`.

use std::io::{self, BufRead, Write};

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

    /// The rendered prefix bytes, prepended to each line by [`pump_to_sink`] (the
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

/// Stream `reader` line by line into `out`, prepending `prefix` to each line.
///
/// Operates on **bytes**, not text: a line is everything up to and including the
/// next `\n` (`read_until`), so non-UTF-8 output passes through losslessly. Each
/// line is assembled as `prefix ++ chunk` and written with a single
/// [`Write::write_all`], so a line stays atomic against other threads sharing the
/// destination handle (concurrent services interleave only at whole-line
/// boundaries). A final chunk without a trailing newline is still prefixed and
/// written verbatim — no newline is synthesised. Empty input writes nothing.
///
/// Lines appear incrementally as the child emits them (the read/write happens per
/// line), rather than being buffered until the child exits.
pub fn pump_prefixed(
    mut reader: impl BufRead,
    prefix: &[u8],
    out: &mut impl Write,
) -> io::Result<()> {
    let mut chunk = Vec::new();
    loop {
        chunk.clear();
        let n = reader.read_until(b'\n', &mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        out.write_all(&assemble(prefix, &chunk))?;
    }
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
/// [`pump_prefixed`], [`pump_to_sink`], and [`emit_line`] so the destinations can never
/// drift in how they frame a line. A stamped transcript under the sink (`run.log`, the
/// headless console) ends an unterminated record itself
/// ([`StampingSink`](afkd_engine::log::StampingSink)), so the framing here, like the
/// capture, stays the child's own bytes.
fn assemble(prefix: &[u8], chunk: &[u8]) -> Vec<u8> {
    let mut line = Vec::with_capacity(prefix.len() + chunk.len());
    line.extend_from_slice(prefix);
    line.extend_from_slice(chunk);
    line
}

/// Stream `reader` line by line into a [`LogSink`] on `stream`, prepending `prefix`
/// to each line — the **destination-generalised** sibling of [`pump_prefixed`]
/// (ADR-0027).
///
/// Each line is assembled identically to [`pump_prefixed`] (`prefix ++ chunk`, byte
/// for byte, no synthesised newline — a stamped sink ends the record, see `assemble`)
/// and handed to `sink.write_line`. With the default
/// [`StdioSink`](afkd_engine::log::StdioSink) the assembled line reaches the real
/// `stdout`/`stderr`, rendered there as printable cells (the direct-write path
/// wrote it raw). With a capturing sink the same bytes are retained off the terminal for
/// the TUI's scrollback. The sink is best-effort and never faults, so this loop never
/// returns an error from a write — it only propagates a **read** error from the child
/// pipe (the same `?` points as [`pump_prefixed`]).
///
/// Returns the **number of lines written** — the count is free here, since the loop
/// already sees (and frames) every line, so a caller can surface a `run_cmd` node's
/// output size with no second read (ADR-0068). A final line with no trailing newline
/// still counts: `read_until` yields it as one non-empty read before EOF.
pub fn pump_to_sink(
    reader: impl BufRead,
    prefix: &[u8],
    sink: &dyn LogSink,
    stream: LogStream,
    node: Option<u64>,
) -> io::Result<u64> {
    pump_capturing(reader, prefix, sink, stream, node, false).map(|(lines, _)| lines)
}

/// [`pump_to_sink`], also keeping the child's bytes, unprefixed, when `capture`: the
/// one framing loop both a `run_cmd` and a v2 `sh(...)` call stream through, the
/// latter handing its captured output back as the result's `stdout`/`stderr`.
///
/// Returns the line count and the captured bytes (empty unless `capture`).
pub fn pump_capturing(
    mut reader: impl BufRead,
    prefix: &[u8],
    sink: &dyn LogSink,
    stream: LogStream,
    node: Option<u64>,
    capture: bool,
) -> io::Result<(u64, Vec<u8>)> {
    let mut chunk = Vec::new();
    let mut lines = 0;
    let mut captured = Vec::new();
    loop {
        chunk.clear();
        let n = reader.read_until(b'\n', &mut chunk)?;
        if n == 0 {
            return Ok((lines, captured));
        }
        // Tag each line with the emitting trace `node` (ADR-0068), so an attached observer
        // can scope a `run_cmd`'s output under its own run-tree leaf. `None` outside any node
        // is the node-blind default (`write_line`) — behaviour is unchanged.
        sink.write_line_tagged(stream, &assemble(prefix, &chunk), node);
        lines += 1;
        if capture {
            captured.extend_from_slice(&chunk);
        }
    }
}

/// Drain `reader` to EOF, returning its raw bytes, and — when `sink` is `Some` —
/// stream each prefixed line through it on `stream` (ADR-0027).
///
/// The dual job: the returned `Vec<u8>` is the **complete accumulated child output**
/// the worker hands to `classify()`/its diagnostic (so classification sees exactly
/// the child's bytes, unprefixed), while the optional sink retains the **same lines,
/// framed with `prefix`**, for the captured per-service log view. A captured line is
/// assembled with [`assemble`] — identical framing to [`pump_prefixed`]/
/// [`pump_to_sink`] (the single line-builder invariant).
///
/// Best-effort, like the worker's prior error-ignoring `read_to_string`: an `Ok(0)`
/// (EOF) or a read `Err(_)` ends the drain and returns whatever was accumulated, so a
/// late read error never discards the bytes already read. The sink itself never
/// faults (its contract), so only a read error stops the loop.
pub fn drain_capturing(
    mut reader: impl BufRead,
    sink: Option<(&dyn LogSink, &[u8])>,
    stream: LogStream,
) -> Vec<u8> {
    let mut acc = Vec::new();
    let mut chunk = Vec::new();
    loop {
        chunk.clear();
        match reader.read_until(b'\n', &mut chunk) {
            Ok(0) | Err(_) => return acc,
            Ok(_) => {
                if let Some((sink, prefix)) = sink {
                    sink.write_line(stream, &assemble(prefix, &chunk));
                }
                acc.extend_from_slice(&chunk);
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

    #[test]
    fn pump_prefixes_each_line() {
        let mut out = Vec::new();
        pump_prefixed(&b"a\nb\n"[..], b"[x] ", &mut out).unwrap();
        assert_eq!(out, b"[x] a\n[x] b\n");
    }

    #[test]
    fn final_line_without_newline_is_prefixed_verbatim() {
        // A trailing partial line is still prefixed, but no newline
        // is invented.
        let mut out = Vec::new();
        pump_prefixed(&b"a\nb"[..], b"[x] ", &mut out).unwrap();
        assert_eq!(out, b"[x] a\n[x] b");
    }

    #[test]
    fn empty_input_writes_nothing() {
        let mut out = Vec::new();
        pump_prefixed(&b""[..], b"[x] ", &mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn non_utf8_bytes_pass_through() {
        // Byte-oriented handling: a 0xFF (invalid UTF-8) survives unchanged.
        let mut out = Vec::new();
        pump_prefixed(&[0xFFu8, b'\n'][..], b"[x] ", &mut out).unwrap();
        assert_eq!(out, &[b'[', b'x', b']', b' ', 0xFF, b'\n']);
    }

    use afkd_engine::log::StdioSink;
    use afkd_engine::testutil::RecordingSink;
    use std::sync::Mutex;

    /// A **node-blind** capturing sink: it implements only `write_line`, so it is
    /// reached through [`LogSink::write_line_tagged`]'s *default forward*. That is
    /// exactly the subject here — `pump_to_sink` always calls the tagged entry, so a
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
    fn pump_to_sink_tags_each_line_with_the_node() {
        // ADR-0068: every streamed line carries the emitting trace node, so an
        // attached observer can scope a `run_cmd`'s body under its own run-tree leaf.
        let sink = RecordingSink::new();
        pump_to_sink(&b"a\nb\n"[..], b"[x] ", &sink, LogStream::Stdout, Some(7)).unwrap();
        assert_eq!(
            sink.tagged(),
            vec![
                (Some(7), b"[x] a\n".to_vec()),
                (Some(7), b"[x] b\n".to_vec()),
            ],
        );
    }

    #[test]
    fn pump_to_sink_prefixes_each_line_with_its_stream() {
        // The sink path assembles each line identically to `pump_prefixed` and tags
        // it with the stream — so a capturing sink retains the same bytes the
        // console path would have printed.
        let sink = NodeBlindSink(Mutex::new(Vec::new()));
        pump_to_sink(&b"a\nb\n"[..], b"[x] ", &sink, LogStream::Stderr, None).unwrap();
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
    fn pump_to_sink_returns_the_line_count() {
        // The count is free from the framing loop (ADR-0068): a 3-line stream reads
        // 3, an empty stream reads 0, and a final line with no trailing newline still
        // counts — `read_until` yields it as one non-empty read before EOF.
        let sink = NodeBlindSink(Mutex::new(Vec::new()));
        assert_eq!(
            pump_to_sink(&b"a\nb\nc\n"[..], b"", &sink, LogStream::Stdout, None).unwrap(),
            3,
        );
        assert_eq!(
            pump_to_sink(&b"a\nb\nc"[..], b"", &sink, LogStream::Stdout, None).unwrap(),
            3,
            "a final line with no trailing newline still counts",
        );
        assert_eq!(
            pump_to_sink(&b""[..], b"", &sink, LogStream::Stdout, None).unwrap(),
            0,
        );
    }

    #[test]
    fn emit_line_frames_identically_to_pump_to_sink() {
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

    /// The one fixture both framing paths are compared over: everything a child
    /// actually emits and a naive line-splitter gets wrong — a wide/CJK line, a
    /// combining-accent line, an embedded invalid-UTF-8 byte, a blank line, a very
    /// long line, and a final line with **no** trailing newline.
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
    fn pump_to_sink_frames_the_same_bytes_as_pump_prefixed() {
        // The two framing surfaces — the direct writer (`pump_prefixed`) and the sink
        // (`pump_to_sink`, every production path) — must assemble the SAME bytes for the
        // SAME stream. This locks the *assembly*, not the destination: what a `StdioSink`
        // then renders to the console is `logtext`'s business, and the recording sink
        // below is deliberately not one. Asserted over one shared adversarial fixture
        // rather than two hand-written expectations, so a divergence in *any* of its
        // shapes (wide chars, invalid UTF-8, a blank line, a 4 KiB line, an unterminated
        // final line) reds this rather than slipping between two ASCII cases.
        let input = adversarial_stream();
        let mut direct = Vec::new();
        pump_prefixed(&input[..], b"[svc] ", &mut direct).unwrap();
        let recording = NodeBlindSink(Mutex::new(Vec::new()));
        let lines =
            pump_to_sink(&input[..], b"[svc] ", &recording, LogStream::Stdout, None).unwrap();
        let joined: Vec<u8> = recording
            .0
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(_, l)| l.clone())
            .collect();
        assert_eq!(
            joined, direct,
            "sink-assembled bytes match the direct-write bytes"
        );
        // The fixture really did exercise six lines — otherwise the equality above
        // could hold vacuously over a stream neither path split.
        assert_eq!(lines, 6, "six framed lines: {joined:?}");
        assert!(
            direct.ends_with("[svc] no trailing newline här".as_bytes()),
            "the unterminated final line is prefixed but gains no newline",
        );
        // And the StdioSink itself does not panic on a real line.
        StdioSink.write_line(LogStream::Stdout, b"");
    }

    #[test]
    fn pump_capturing_keeps_the_raw_bytes_it_streams() {
        // Over the adversarial fixture: capturing keeps exactly the child's bytes,
        // unprefixed (invalid UTF-8 and the unterminated line included), while the
        // sink still sees every prefixed line; without it, nothing is kept.
        let input = adversarial_stream();
        let recording = NodeBlindSink(Mutex::new(Vec::new()));
        let (lines, captured) = pump_capturing(
            &input[..],
            b"[svc] ",
            &recording,
            LogStream::Stdout,
            None,
            true,
        )
        .unwrap();
        assert_eq!((lines, captured), (6, input.clone()));
        assert_eq!(recording.0.lock().unwrap().len(), 6);
        let (lines, captured) =
            pump_capturing(&input[..], b"", &recording, LogStream::Stdout, None, false).unwrap();
        assert_eq!((lines, captured), (6, Vec::new()));
    }

    #[test]
    fn drain_capturing_returns_raw_bytes_and_streams_prefixed_lines() {
        // With a sink: the returned bytes are the UNPREFIXED child output (what
        // `classify` must see), while the sink records each line FRAMED with the
        // prefix and tagged with the stream — the dual job in one drain.
        let sink = NodeBlindSink(Mutex::new(Vec::new()));
        let raw = drain_capturing(
            &b"hello\nworld\n"[..],
            Some((&sink, b"[svc] ")),
            LogStream::Stdout,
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
        let raw = drain_capturing(&b"a\nb"[..], None, LogStream::Stderr);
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
