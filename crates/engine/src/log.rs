//! The log-capture seam: a [`LogSink`] that decides where a service's prefixed output
//! lines go (ADR-0027). Headless writes them to the console; the interactive front-end
//! captures them, since one stray write would corrupt its alternate screen. It lives
//! here rather than in `system` because the OS-free supervisor routes its own fault
//! diagnostics through it too.

use std::fmt::Write as _;
use std::io::Write;
use std::sync::{Arc, Mutex};

use crate::logclock::LogClock;
use crate::logtext::{is_format_char, sanitize_console_bytes};
use crate::narrate::{tag, NarrationLevel};
use crate::secret::Mask;
use crate::sync::lock;
use crate::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceSink};

/// Which standard stream a captured line belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogStream {
    /// The child's standard output.
    Stdout,
    /// The child's standard error (also the supervisor's fault diagnostics).
    Stderr,
}

/// The destination of a service's prefixed output lines.
///
/// Each call receives one fully prefixed line as raw bytes, so non-UTF-8 child output
/// crosses the seam losslessly. Implementations must not block or panic: the engine calls
/// this on a service's hot path and never inspects a result, so a full capture channel
/// drops the line rather than stalling the run.
pub trait LogSink: Send + Sync {
    /// Emits one prefixed line (raw bytes, with its trailing newline if the source had one)
    /// on `stream`. Best-effort: never block, never panic.
    fn write_line(&self, stream: LogStream, line: &[u8]);

    /// Emits one prefixed line tagged with the trace `node` that produced it, so an observer
    /// can scope it under its run-tree leaf. The default drops the tag; only the sinks that
    /// mint a wire or ring line, and [`RunFileTee`] above them, carry it through.
    fn write_line_tagged(&self, stream: LogStream, line: &[u8], node: Option<u64>) {
        let _ = node;
        self.write_line(stream, line);
    }

    /// [`write_line_tagged`](Self::write_line_tagged), saying whether the line was
    /// written, for `io.print` (§14.11). A best-effort sink always reports it written;
    /// only a script's terminal reports a failed write, once its stream is gone.
    ///
    /// # Errors
    ///
    /// Returns the [`std::io::Error`] of a write to a terminal whose stream is gone.
    fn try_write_line_tagged(
        &self,
        stream: LogStream,
        line: &[u8],
        node: Option<u64>,
    ) -> std::io::Result<()> {
        self.write_line_tagged(stream, line, node);
        Ok(())
    }
}

/// The default sink: write each prefixed line to the real `stdout`/`stderr` as printable
/// cells, in one `write_all` so a line stays atomic against other threads. A log line is
/// attacker-influenced input, so escapes and controls are neutralized here
/// ([`sanitize_console_bytes`]); `run.log` keeps the raw bytes.
#[derive(Debug, Default, Clone, Copy)]
pub struct StdioSink;

impl LogSink for StdioSink {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        // A write error is ignored: a broken console must never fault a run.
        let out = sanitize_console_bytes(line);
        match stream {
            LogStream::Stdout => {
                let stdout = std::io::stdout();
                let _ = stdout.lock().write_all(&out);
            }
            LogStream::Stderr => {
                let stderr = std::io::stderr();
                let _ = stderr.lock().write_all(&out);
            }
        }
    }
}

/// The default shared sink: an `Arc<StdioSink>` as an `Arc<dyn LogSink>`.
#[must_use]
pub fn stdio_sink() -> Arc<dyn LogSink> {
    Arc::new(StdioSink)
}

/// A sink that shows every secret its run's [`Mask`] holds as `***` before a line reaches
/// the sink it wraps, whatever stream or tag the line carries (reference §13.3).
pub struct MaskedSink {
    inner: Arc<dyn LogSink>,
    mask: Mask,
}

impl MaskedSink {
    /// `inner`, its lines masked through `mask`, which may learn more secrets later.
    #[must_use]
    pub fn new(inner: Arc<dyn LogSink>, mask: Mask) -> Self {
        Self { inner, mask }
    }

    /// `inner` wrapped in a masked sink over `mask`, as the `Arc` a context carries.
    #[must_use]
    pub fn over(inner: &Arc<dyn LogSink>, mask: &Mask) -> Arc<dyn LogSink> {
        Arc::new(Self::new(Arc::clone(inner), mask.clone()))
    }
}

impl std::fmt::Debug for MaskedSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaskedSink")
            .field("inner", &"<log-sink>")
            .field("mask", &self.mask)
            .finish()
    }
}

impl LogSink for MaskedSink {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        self.inner.write_line(stream, &self.mask.mask_bytes(line));
    }

    fn write_line_tagged(&self, stream: LogStream, line: &[u8], node: Option<u64>) {
        self.inner
            .write_line_tagged(stream, &self.mask.mask_bytes(line), node);
    }

    fn try_write_line_tagged(
        &self,
        stream: LogStream,
        line: &[u8],
        node: Option<u64>,
    ) -> std::io::Result<()> {
        self.inner
            .try_write_line_tagged(stream, &self.mask.mask_bytes(line), node)
    }
}

/// A structured sink (ADR-0059): one JSON object per line, `{"ts","service","stream",
/// "message"}`, for `afkd --log-format=json`. Every record goes to the inner sink on
/// [`LogStream::Stdout`] so the output is one newline-delimited stream; the origin
/// stream rides the `stream` field. [`with_sink`](Self::with_sink) points it at a file,
/// as `daemon.log` does.
pub struct JsonSink {
    service: String,
    clock: Arc<dyn LogClock>,
    inner: Arc<dyn LogSink>,
}

impl std::fmt::Debug for JsonSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonSink")
            .field("service", &self.service)
            .finish_non_exhaustive()
    }
}

impl JsonSink {
    /// A JSON sink tagging every line with `service`, stamping `ts` from `clock`, writing to
    /// the real `stdout`.
    pub fn new(service: impl Into<String>, clock: Arc<dyn LogClock>) -> Self {
        Self::with_sink(service, clock, Arc::new(StdioSink))
    }

    /// A JSON sink writing each record to `inner` rather than the real `stdout`.
    pub fn with_sink(
        service: impl Into<String>,
        clock: Arc<dyn LogClock>,
        inner: Arc<dyn LogSink>,
    ) -> Self {
        Self {
            service: service.into(),
            clock,
            inner,
        }
    }

    /// Builds the one-line JSON record, trailing `\n` included, for `line`.
    fn record(&self, stream: LogStream, line: &[u8]) -> String {
        let t = self.clock.now_local();
        // A full-year stamp, which Loki and journald prefer to the compact console form.
        let ts = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}",
            t.year, t.month, t.day, t.hour, t.minute, t.second, t.millis
        );
        let stream_str = match stream {
            LogStream::Stdout => "stdout",
            LogStream::Stderr => "stderr",
        };
        // Drop exactly one trailing newline: the record is itself newline-delimited.
        let msg = String::from_utf8_lossy(line);
        let msg = msg.strip_suffix('\n').unwrap_or(&msg);
        let mut out = String::with_capacity(msg.len() + self.service.len() + 64);
        out.push_str("{\"ts\":\"");
        out.push_str(&ts);
        out.push_str("\",\"service\":");
        push_json_string(&mut out, &self.service);
        out.push_str(",\"stream\":\"");
        out.push_str(stream_str);
        out.push_str("\",\"message\":");
        push_json_string(&mut out, msg);
        out.push_str("}\n");
        out
    }
}

impl LogSink for JsonSink {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        self.inner
            .write_line(LogStream::Stdout, self.record(stream, line).as_bytes());
    }
}

/// Appends `s` to `out` as a JSON string literal, escaping `"`, `\`, C0 controls, `DEL`
/// and the Unicode format characters, so the engine needs no serializer.
///
/// The render surfaces drop the format characters; a machine stream escapes them
/// instead, which keeps it lossless and also makes `sanitize_console_bytes(record) ==
/// record`, so the console sanitizer never alters a JSON record.
fn push_json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\x7f' || is_format_char(c) => {
                // JSON has no six-digit escape and the `Cf` set reaches beyond the BMP, so a
                // supplementary codepoint must be a surrogate pair.
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The run-trace JSONL writer (ADR-0068): projects a run's node tree into its
/// `trace.jsonl`, one [`TraceEvent`] per line. The dir-minting
/// seam re-points it each run through [`RunFileLog`], since this crate owns no `std::fs`.
///
/// The file opens lazily on the first event, so a run that opens no node leaves no
/// file; a failed open drops the run's events and never faults it. Beside its node events
/// the file carries `{"ev":"began","root":…}` and `{"ev":"ended",…}` records, which settle the
/// run's verdict for `afkd runs`: an unsandboxed body opens one root per top-level step,
/// so "every root closed" cannot tell a run between steps from an ended one. Every line is
/// flushed, so a killed run keeps what it emitted.
pub struct JsonlTraceSink {
    current: Mutex<TraceDest>,
}

impl std::fmt::Debug for JsonlTraceSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonlTraceSink").finish_non_exhaustive()
    }
}

/// The factory the sink calls once to mint this run's writer (lazy open). Returns `None`
/// when the file cannot be created, leaving the sink idle for the rest of the run.
type TraceOpen = Box<dyn FnOnce() -> Option<Box<dyn Write + Send>> + Send>;

/// The sink's current per-run destination: idle between runs, armed-but-unopened after
/// [`JsonlTraceSink::install`], or the open writer after the first event.
enum TraceDest {
    /// Between runs (and after a failed open): every event drops.
    Idle,
    /// Armed by `install`, not yet opened. `began` holds the run's root line once the run
    /// has begun, so the open writes the `began` record ahead of the first event.
    Pending {
        open: TraceOpen,
        began: Option<String>,
    },
    /// This run's open writer, receiving one JSON line per event.
    Open(Box<dyn Write + Send>),
}

impl JsonlTraceSink {
    /// A sink with no run installed — the between-runs idle state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            current: Mutex::new(TraceDest::Idle),
        }
    }

    /// Arms this run's file target: `open` is called once, on the first emitted event.
    pub fn install(&self, open: TraceOpen) {
        *lock(&self.current) = TraceDest::Pending { open, began: None };
    }

    /// Records that this run's body has begun, with `root`, the line its tree's root reads
    /// as (`main`, `on_run(fix-the-build)`); on an unopened file it waits for the lazy open. An
    /// idle sink drops it.
    pub fn run_began(&self, root: &str) {
        let mut dest = lock(&self.current);
        match &mut *dest {
            TraceDest::Pending { began, .. } => *began = Some(root.to_owned()),
            TraceDest::Open(writer) => write_jsonl_line(writer, render_run_began(root)),
            TraceDest::Idle => {}
        }
    }

    /// Records that this run's body has returned; only an open file takes it.
    pub fn run_ended(&self, ok: bool, elapsed_ms: u64) {
        let mut dest = lock(&self.current);
        if let TraceDest::Open(writer) = &mut *dest {
            write_jsonl_line(writer, render_run_ended(ok, elapsed_ms));
        }
    }

    /// Detaches this run's destination, so later events drop until the next `install`.
    pub fn clear(&self) {
        *lock(&self.current) = TraceDest::Idle;
    }
}

impl Default for JsonlTraceSink {
    fn default() -> Self {
        Self::new()
    }
}

impl TraceSink for JsonlTraceSink {
    fn emit(&self, ev: TraceEvent) {
        let mut dest = lock(&self.current);
        // A failed create leaves `Idle`, so every later event this run drops with no retry
        // storm.
        if matches!(&*dest, TraceDest::Pending { .. }) {
            let TraceDest::Pending { open, began } = std::mem::replace(&mut *dest, TraceDest::Idle)
            else {
                unreachable!("just matched Pending");
            };
            let Some(mut writer) = open() else {
                return;
            };
            if let Some(root) = began {
                write_jsonl_line(&mut writer, render_run_began(&root));
            }
            *dest = TraceDest::Open(writer);
        }
        if let TraceDest::Open(writer) = &mut *dest {
            write_jsonl_line(writer, render_event(&ev));
        }
    }
}

/// Appends one JSON line in a single write and flushes it, so a killed run keeps the lines
/// it emitted.
fn write_jsonl_line(writer: &mut Box<dyn Write + Send>, mut line: String) {
    line.push('\n');
    let _ = writer.write_all(line.as_bytes());
    let _ = writer.flush();
}

/// Renders the run's beginning record, with the line its tree's root reads as.
fn render_run_began(root: &str) -> String {
    let mut out = String::from("{\"ev\":\"began\",\"root\":");
    push_json_string(&mut out, root);
    out.push('}');
    out
}

/// Renders the run's end record, its outcome and wall time, as one JSON line.
fn render_run_ended(ok: bool, elapsed_ms: u64) -> String {
    let outcome = if ok { "ok" } else { "failed" };
    format!("{{\"ev\":\"ended\",\"outcome\":\"{outcome}\",\"elapsed_ms\":{elapsed_ms}}}")
}

/// Renders one [`TraceEvent`] as a single-line JSON object, with a fixed field order.
fn render_event(ev: &TraceEvent) -> String {
    let mut out = String::new();
    match ev {
        TraceEvent::Opened { node, at } => {
            out.push_str("{\"ev\":\"opened\",\"id\":");
            out.push_str(&node.id.to_string());
            out.push_str(",\"parent\":");
            match node.parent {
                Some(p) => out.push_str(&p.to_string()),
                None => out.push_str("null"),
            }
            out.push_str(",\"kind\":\"");
            out.push_str(node_kind_str(node.kind));
            out.push_str("\",\"label\":");
            push_json_string(&mut out, &node.label);
            out.push_str(",\"detail\":");
            push_json_string(&mut out, &node.detail);
            out.push_str(",\"at\":");
            push_json_string(&mut out, &String::from_utf8_lossy(&at.format()));
            out.push('}');
        }
        TraceEvent::Closed {
            id,
            status,
            elapsed_ms,
            out: out_size,
            cost,
            turns,
            tokens,
        } => {
            out.push_str("{\"ev\":\"closed\",\"id\":");
            out.push_str(&id.to_string());
            out.push_str(",\"status\":\"");
            out.push_str(node_status_str(*status));
            out.push_str("\",\"elapsed_ms\":");
            out.push_str(&elapsed_ms.to_string());
            out.push_str(",\"out\":");
            push_out_size(&mut out, out_size.as_ref());
            out.push_str(",\"cost\":");
            push_opt(&mut out, *cost);
            out.push_str(",\"turns\":");
            push_opt(&mut out, *turns);
            out.push_str(",\"tokens\":");
            push_opt(&mut out, *tokens);
            out.push('}');
        }
        TraceEvent::Relabeled { id, label } => {
            out.push_str("{\"ev\":\"relabeled\",\"id\":");
            out.push_str(&id.to_string());
            out.push_str(",\"label\":");
            push_json_string(&mut out, label);
            out.push('}');
        }
        TraceEvent::Said { parent, text } => {
            out.push_str("{\"ev\":\"said\",\"parent\":");
            push_opt(&mut out, *parent);
            out.push_str(",\"text\":");
            push_json_string(&mut out, text);
            out.push('}');
        }
        TraceEvent::Failed { id, error } => {
            out.push_str("{\"ev\":\"failed\",\"id\":");
            push_opt(&mut out, *id);
            out.push_str(",\"error\":");
            push_json_string(&mut out, error);
            out.push('}');
        }
    }
    out
}

/// The lowercase wire name of a [`NodeKind`], shared by the wire and `trace.jsonl`.
fn node_kind_str(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Workflow => "workflow",
        NodeKind::Agent => "agent",
        NodeKind::Cmd => "cmd",
        NodeKind::Tool => "tool",
        NodeKind::Sandbox => "sandbox",
        NodeKind::Worktree => "worktree",
        NodeKind::Queue => "queue",
        NodeKind::QueueWait => "queue_wait",
        NodeKind::Guard => "guard",
        NodeKind::Parallel => "parallel",
        NodeKind::Repeat => "repeat",
        NodeKind::Sleep => "sleep",
        NodeKind::Fs => "fs",
        NodeKind::Lifecycle => "lifecycle",
        NodeKind::Http => "http",
        NodeKind::Call => "call",
    }
}

/// The lowercase wire name of a terminal [`NodeStatus`]; `Running` is never emitted at
/// close.
fn node_status_str(status: NodeStatus) -> &'static str {
    match status {
        NodeStatus::Ok => "ok",
        NodeStatus::Failed => "failed",
        NodeStatus::Skipped => "skipped",
        NodeStatus::Killed => "killed",
        NodeStatus::Running => "running",
    }
}

/// Renders an optional [`OutSize`] as `null` or its tagged object: `{"lines":N}`,
/// `{"bytes":N}`, or `{"diff":{"added":N,"removed":N}}`.
fn push_out_size(out: &mut String, size: Option<&OutSize>) {
    match size {
        None => out.push_str("null"),
        Some(OutSize::Lines(n)) => {
            out.push_str("{\"lines\":");
            out.push_str(&n.to_string());
            out.push('}');
        }
        Some(OutSize::Bytes(n)) => {
            out.push_str("{\"bytes\":");
            out.push_str(&n.to_string());
            out.push('}');
        }
        Some(OutSize::Diff { added, removed }) => {
            out.push_str("{\"diff\":{\"added\":");
            out.push_str(&added.to_string());
            out.push_str(",\"removed\":");
            out.push_str(&removed.to_string());
            out.push_str("}}");
        }
    }
}

/// Renders an optional number as `null` or its decimal; an agent cost is never NaN/Inf.
fn push_opt(out: &mut String, v: Option<impl std::fmt::Display>) {
    match v {
        Some(n) => out.push_str(&n.to_string()),
        None => out.push_str("null"),
    }
}

/// The boundary decorator that stamps every physical line with a `yymmdd hh:mm:ss.sss`
/// timestamp. The wiring wraps each service's sink before it fans out, so every line is
/// stamped exactly once on every surface.
///
/// Every record ends in `\n`, even when the caller's bytes did not: the destinations
/// under it are line-oriented transcripts, where an open last line would swallow the next
/// record's stamp. The record sinks sit beside or above it, so they see the caller's
/// bytes untouched.
pub struct StampingSink {
    clock: Arc<dyn LogClock>,
    inner: Arc<dyn LogSink>,
}

impl std::fmt::Debug for StampingSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StampingSink").finish_non_exhaustive()
    }
}

impl StampingSink {
    /// Wraps `inner` so each emitted line is prefixed with a stamp read from `clock`.
    pub fn new(clock: Arc<dyn LogClock>, inner: Arc<dyn LogSink>) -> Self {
        Self { clock, inner }
    }

    /// Reads the clock once and forwards `stamp ++ ' ' ++ chunk ++ '\n'` in one call, adding
    /// the `\n` only when `chunk` lacks its own.
    fn stamp_one(&self, stream: LogStream, chunk: &[u8]) {
        let stamp = self.clock.now_local().format();
        let mut out = Vec::with_capacity(stamp.len() + 1 + chunk.len() + 1);
        out.extend_from_slice(&stamp);
        out.push(b' ');
        out.extend_from_slice(chunk);
        if !chunk.ends_with(b"\n") {
            out.push(b'\n');
        }
        self.inner.write_line(stream, &out);
    }
}

impl LogSink for StampingSink {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        // Stamp each physical line separately, so no consumer ever receives an embedded
        // newline whatever the caller handed us.
        if line.is_empty() {
            // `split_inclusive` yields nothing for an empty slice; keep one stamped empty record.
            self.stamp_one(stream, b"");
            return;
        }
        for chunk in line.split_inclusive(|&b| b == b'\n') {
            self.stamp_one(stream, chunk);
        }
    }
}

/// The tee's file half: the current run's writer, or none between runs.
struct RunFile(Mutex<Option<Box<dyn Write + Send>>>);

impl LogSink for RunFile {
    fn write_line(&self, _stream: LogStream, line: &[u8]) {
        // The stream is not recorded: a run's log is the interleaved transcript. Flushed per
        // line, since a run may be killed.
        let mut guard = lock(&self.0);
        if let Some(writer) = guard.as_mut() {
            let _ = writer.write_all(line);
            let _ = writer.flush();
        }
    }
}

/// A per-service tee that fans every line to the service's `primary` sink and, while a
/// run is installed, to that run's `run.log` (ADR-0050).
///
/// The stamp lives inside the file half rather than above the fan-out: the primary
/// renders its own stamp from the structured time it attaches, so a shared outer
/// [`StampingSink`] would double-stamp it. The `File` is minted by the dir-minting seam
/// and installed through [`RunFileLog`], keeping the engine free of `std::fs`.
pub struct RunFileTee {
    primary: Arc<dyn LogSink>,
    file: Arc<RunFile>,
    /// The file branch's stamping decorator over `file`, also handed out by
    /// [`file_sink`](Self::file_sink).
    stamped_file: Arc<dyn LogSink>,
}

impl std::fmt::Debug for RunFileTee {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunFileTee").finish_non_exhaustive()
    }
}

impl RunFileTee {
    /// Wraps `primary` with a tee whose per-run file starts empty and whose file branch
    /// stamps each line against `clock`.
    pub fn new(clock: Arc<dyn LogClock>, primary: Arc<dyn LogSink>) -> Self {
        let file = Arc::new(RunFile(Mutex::new(None)));
        Self {
            primary,
            stamped_file: Arc::new(StampingSink::new(
                clock,
                Arc::clone(&file) as Arc<dyn LogSink>,
            )),
            file,
        }
    }

    /// A file-only handle onto this run's stamped `run.log` that never touches `primary`, so
    /// the agent firehose under a daemon lands only in `run.log` while it still interleaves
    /// with afkd's own records there.
    #[must_use]
    pub fn file_sink(&self) -> Arc<dyn LogSink> {
        Arc::clone(&self.stamped_file)
    }

    /// Points the tee at this run's file `writer` until [`clear`](Self::clear).
    pub fn install(&self, writer: Box<dyn Write + Send>) {
        *lock(&self.file.0) = Some(writer);
    }

    /// Drops the current run's file writer, so lines fan only to the primary sink again.
    pub fn clear(&self) {
        *lock(&self.file.0) = None;
    }
}

impl LogSink for RunFileTee {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        // The primary gets the line byte for byte.
        self.primary.write_line(stream, line);
        // Only the file copy has an unterminated last line ended: the primary stores one
        // entry per physical line, so a missing `\n` cannot merge two of its records.
        self.stamped_file.write_line(stream, line);
    }

    fn write_line_tagged(&self, stream: LogStream, line: &[u8], node: Option<u64>) {
        // Carry the node tag to the primary, which mints a tagged ring line; `run.log` is a
        // flat transcript that records no node.
        self.primary.write_line_tagged(stream, line, node);
        self.stamped_file.write_line(stream, line);
    }
}

/// The per-run transcript afkd writes inside each run's directory; reserved, so no agent
/// artifact may claim it.
pub const RUN_LOG_FILE: &str = "run.log";

/// The per-run trace transcript beside [`RUN_LOG_FILE`], one JSON line per trace event;
/// reserved.
pub const TRACE_FILE: &str = "trace.jsonl";

/// A per-run file guard: [`open`](Self::open) installs the run's [`RUN_LOG_FILE`] into the
/// tee and arms its [`TRACE_FILE`] on the trace sink, and [`Drop`] clears both even on a
/// fault. Each leg is a no-op when its sink is unwired or the file cannot be created; a
/// run is never faulted by a missing transcript.
#[derive(Debug)]
pub struct RunFileLog<'a> {
    tee: Option<&'a RunFileTee>,
    trace: Option<&'a JsonlTraceSink>,
}

impl<'a> RunFileLog<'a> {
    /// Installs this run's `run.log` into `tee` and arms its `trace.jsonl` on `trace`, for
    /// whichever sinks are wired; `create` maps a file name in the run dir to its writer.
    pub fn open(
        tee: Option<&'a Arc<RunFileTee>>,
        trace: Option<&'a Arc<JsonlTraceSink>>,
        create: impl Fn(&str) -> Option<Box<dyn Write + Send>> + Send + 'static,
    ) -> Self {
        let tee = tee.and_then(|tee| {
            tee.install(create(RUN_LOG_FILE)?);
            Some(&**tee)
        });
        let trace = trace.map(move |trace| {
            trace.install(Box::new(move || create(TRACE_FILE)));
            &**trace
        });
        Self { tee, trace }
    }
}

impl Drop for RunFileLog<'_> {
    fn drop(&mut self) {
        if let Some(tee) = self.tee {
            tee.clear();
        }
        if let Some(trace) = self.trace {
            trace.clear();
        }
    }
}

/// A service's log sink plus the rendered `[name]` prefix to stamp on each line. It
/// carries a worker's captured child output into the service's scrollback, framed as the
/// `run_cmd` path frames it, and the interpreter's tagged narration lines through
/// [`narrate`](Self::narrate).
#[derive(Clone)]
pub struct CapturedOutput {
    /// The destination for the run's captured stdout/stderr lines.
    pub sink: Arc<dyn LogSink>,
    /// The rendered `[name]` prefix bytes stamped ahead of each captured line.
    pub prefix: Arc<[u8]>,
    /// The trace node these lines belong to, or `None` for narration; a `run_agent` capture
    /// is tagged with its agent node via [`with_node`](Self::with_node).
    pub node: Option<u64>,
    /// Which narration lines [`narrate`](Self::narrate) shows. A worker's captured output is
    /// not narration: [`emit`](Self::emit) writes it whatever the level.
    pub level: NarrationLevel,
}

impl CapturedOutput {
    /// A copy of this capture tagged with trace `node`.
    #[must_use]
    pub fn with_node(&self, node: Option<u64>) -> Self {
        Self {
            node,
            ..self.clone()
        }
    }

    /// Emits one narration line, the `tag_label` tag then `text`, on `Stderr`, unless this
    /// channel's [`level`](Self::level) hides the tag. A multi-line `text` is shown or hidden
    /// whole, each physical line framed as [`emit`](Self::emit) frames it.
    pub fn narrate(&self, tag_label: &str, text: &str) {
        if self.level.shows(tag_label) {
            self.emit(LogStream::Stderr, &format!("{} {text}", tag(tag_label)));
        }
    }

    /// Frames `text` with the service `prefix` and emits it on `stream`, one line per physical
    /// line, each wearing the full prefix and the last terminated. Best-effort.
    pub fn emit(&self, stream: LogStream, text: &str) {
        // `split_inclusive` yields nothing for an empty `text`; keep one terminated,
        // prefix-only line.
        if text.is_empty() {
            self.frame_one(stream, "", true);
            return;
        }
        let mut chunks = text.split_inclusive('\n').peekable();
        while let Some(chunk) = chunks.next() {
            self.frame_one(stream, chunk, chunks.peek().is_none());
        }
    }

    /// Frames one physical `chunk` as `prefix ++ chunk` and emits it, terminating the `last`
    /// chunk.
    fn frame_one(&self, stream: LogStream, chunk: &str, last: bool) {
        let mut line = Vec::with_capacity(self.prefix.len() + chunk.len() + 1);
        line.extend_from_slice(&self.prefix);
        line.extend_from_slice(chunk.as_bytes());
        if last && !chunk.ends_with('\n') {
            line.push(b'\n');
        }
        self.sink.write_line_tagged(stream, &line, self.node);
    }
}

impl std::fmt::Debug for CapturedOutput {
    /// A placeholder for the `sink`, which is not `Debug`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<captured-output>")
    }
}

impl PartialEq for CapturedOutput {
    /// Compares by sink identity plus prefix bytes, only so the `WorkerTask` derive and the
    /// test double compile; no production path equates two captures.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.sink, &other.sink) && self.prefix == other.prefix
    }
}

impl Eq for CapturedOutput {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logclock::StampTime;
    use crate::testutil::RecordingSink;
    use crate::trace::{TraceHandle, TraceNode};
    use std::panic::AssertUnwindSafe;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::{AtomicU16, Ordering};
    use std::sync::Mutex;

    /// A fake [`LogClock`] returning a fixed instant, so the stamp is deterministic.
    struct FixedClock(StampTime);

    impl LogClock for FixedClock {
        fn now_local(&self) -> StampTime {
            self.0
        }
    }

    /// A fake clock that advances its millisecond on each read — proves the stamp is
    /// read per `write_line`, not once at construction.
    struct TickingClock {
        base: StampTime,
        millis: AtomicU16,
    }

    impl LogClock for TickingClock {
        fn now_local(&self) -> StampTime {
            StampTime {
                millis: self.millis.fetch_add(1, Ordering::Relaxed),
                ..self.base
            }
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

    /// A JSON record is one object with the four fields: `ts` is the full-year ISO-8601
    /// local stamp, `stream` the origin (carried, not remapped), and `message` has its
    /// trailing newline trimmed and keeps its inline `[TAG]`. `with_sink` targets a
    /// destination other than the real stdout (the `daemon.log` file path, ADR-0065), and
    /// feeds it on `Stdout` even for a stderr origin: the JSON stream is one sequence.
    #[test]
    fn a_json_record_is_one_four_field_object_on_stdout() {
        let rec = RecordingSink::shared();
        let sink = JsonSink::with_sink(
            "worker",
            Arc::new(FixedClock(fixed())),
            Arc::clone(&rec) as _,
        );
        sink.write_line(LogStream::Stdout, b"[ OK ] run_cmd: true\n");
        sink.write_line(LogStream::Stderr, b"boom\n");
        assert_eq!(
            rec.lines(),
            [
                (
                    LogStream::Stdout,
                    b"{\"ts\":\"2026-06-26T17:42:09.123\",\"service\":\"worker\",\
                      \"stream\":\"stdout\",\"message\":\"[ OK ] run_cmd: true\"}\n"
                        .to_vec()
                ),
                (
                    LogStream::Stdout,
                    b"{\"ts\":\"2026-06-26T17:42:09.123\",\"service\":\"worker\",\
                      \"stream\":\"stderr\",\"message\":\"boom\"}\n"
                        .to_vec()
                ),
            ]
        );
    }

    /// The narration a unit-driven trigger emits for a **hostile** work item, as the raw bytes
    /// the sink receives. It carries
    /// an SGR colour pair, an unterminated-payload OSC introducer with its `BEL`, a bidi
    /// override/pop pair, a zero-width space, a BOM, a raw `DEL`, CJK, and an **astral**
    /// tag character, so no assertion below can pass vacuously.
    const HOSTILE_NARRATION: &str = "[kanban] claimed card \"\u{1b}[31mRED\u{1b}[0m \
         \u{1b}]0;pwned\u{7} \u{202e}EVIL\u{202c} 日本語 \u{200b}\u{feff}\u{7f}\u{e0041}\"\n";

    /// The JSON stream is a machine record, so the classes the render surfaces
    /// drop are *escaped* here instead, losslessly. One row per input: the record holds no
    /// raw C0, DEL or `Cf` codepoint, carries each listed escape, and decodes back to the
    /// exact message. JSON has no six-digit escape, so a supplementary `Cf` codepoint (the
    /// tag block, the musical-notation controls) must be a surrogate pair: a bare
    /// five-hex-digit escape would decode as `U+E004` and a literal `1`.
    #[test]
    fn a_json_record_escapes_every_class_losslessly() {
        let rows: &[(&str, &[&str])] = &[
            ("say \"hi\"\tC:\\path\n", &[r#"say \"hi\"\tC:\\path"#]),
            (
                HOSTILE_NARRATION,
                &[
                    "\\u202e", "\\u202c", "\\u200b", "\\ufeff", "\\u007f", "\\u001b",
                ],
            ),
            (
                "tag \u{e0041} music \u{1d173} end\n",
                &["\\udb40\\udc41", "\\ud834\\udd73"],
            ),
        ];
        let sink = JsonSink::new("hostile_intake", Arc::new(FixedClock(fixed())));
        for (message, escapes) in rows {
            let record = sink.record(LogStream::Stdout, message.as_bytes());
            assert!(
                !record
                    .trim_end_matches('\n')
                    .chars()
                    .any(|c| (c as u32) < 0x20 || c == '\x7f' || is_format_char(c)),
                "a raw control or format char survived into the record: {record:?}",
            );
            for escape in *escapes {
                assert!(record.contains(escape), "missing {escape} in {record}");
            }
            let decoded: serde_json::Value = serde_json::from_str(&record).expect("valid JSON");
            assert_eq!(
                decoded["message"],
                message.trim_end_matches('\n'),
                "the record must decode back to the exact message"
            );
        }
    }

    #[test]
    fn sanitizing_a_json_record_is_a_no_op() {
        // The escape set is chosen so a JSON record survives the console sanitizer
        // untouched — `push_json_string` escapes *every* class `sanitize_log_line` drops.
        // That is what keeps the `--log-format json` console stream byte-identical to what
        // it emitted before `StdioSink` began sanitizing, and what keeps the `daemon.log`
        // tee's two branches identical on that format. It reds the moment someone widens
        // the sanitizer without widening the escaper.
        let sink = JsonSink::new("hostile_intake", Arc::new(FixedClock(fixed())));
        for line in [
            HOSTILE_NARRATION.as_bytes(),
            b"say \"hi\"\tC:\\path\n",
            b"error[E0308]\n  --> src/main.rs:4:5\n",
            b"",
            &[0xFF, b'\n'],
        ] {
            let record = sink.record(LogStream::Stdout, line);
            assert_eq!(
                sanitize_console_bytes(record.as_bytes()),
                record.as_bytes().to_vec(),
                "sanitizing the record for {line:?} changed it",
            );
        }
    }

    /// The stamping sink stamps every physical line of a write at its head (ahead of a
    /// `[name]` prefix or a bare diagnostic alike, on either stream), reading the clock
    /// once per `write_line` rather than once at construction. A line without a trailing
    /// newline, and an empty write, is ended so the next stamp starts a line of its own,
    /// and a write carrying interior newlines (a final partial line included) is split so
    /// no recorded line holds an embedded newline.
    #[test]
    fn the_stamping_sink_stamps_each_physical_line() {
        use LogStream::{Stderr, Stdout};
        type Lines<'a> = &'a [(LogStream, &'a [u8])];
        let rows: &[(&str, bool, Lines<'_>, Lines<'_>)] = &[
            (
                "prefixed",
                false,
                &[(Stdout, b"[svc] hi\n")],
                &[(Stdout, b"260626 17:42:09.123 [svc] hi\n")],
            ),
            (
                "bare diagnostic on stderr",
                false,
                &[(Stderr, b"watch: cannot arm\n")],
                &[(Stderr, b"260626 17:42:09.123 watch: cannot arm\n")],
            ),
            (
                "no trailing newline, then empty",
                false,
                &[(Stdout, b"[svc] no newline"), (Stdout, b"")],
                &[
                    (Stdout, b"260626 17:42:09.123 [svc] no newline\n"),
                    (Stdout, b"260626 17:42:09.123 \n"),
                ],
            ),
            (
                "multi-line",
                false,
                &[(Stdout, "[svc] a\nб 日本\n".as_bytes())],
                &[
                    (Stdout, b"260626 17:42:09.123 [svc] a\n"),
                    (Stdout, "260626 17:42:09.123 б 日本\n".as_bytes()),
                ],
            ),
            (
                "final partial line",
                false,
                &[(Stdout, b"[svc] a\nb")],
                &[
                    (Stdout, b"260626 17:42:09.123 [svc] a\n"),
                    (Stdout, b"260626 17:42:09.123 b\n"),
                ],
            ),
            (
                "read per line",
                true,
                &[(Stdout, b"a\n"), (Stdout, b"b\n")],
                &[
                    (Stdout, b"260626 17:42:09.001 a\n"),
                    (Stdout, b"260626 17:42:09.002 b\n"),
                ],
            ),
        ];
        for (label, ticking, writes, expected) in rows {
            let rec = RecordingSink::shared();
            let clock: Arc<dyn LogClock> = if *ticking {
                Arc::new(TickingClock {
                    base: fixed(),
                    millis: AtomicU16::new(1),
                })
            } else {
                Arc::new(FixedClock(fixed()))
            };
            let stamping = StampingSink::new(clock, Arc::clone(&rec) as _);
            for (stream, line) in *writes {
                stamping.write_line(*stream, line);
            }
            let expected: Vec<(LogStream, Vec<u8>)> =
                expected.iter().map(|(s, l)| (*s, l.to_vec())).collect();
            assert_eq!(rec.lines(), expected, "{label}");
        }
    }

    /// `CapturedOutput::emit` frames `prefix ++ text` on **every** physical line of a
    /// multi-line narration body (the `tool result:` / `167-` symptom shape), byte-identical
    /// to a child line's framing, and supplies the trailing newline when absent without
    /// double-terminating a text that already ends in one.
    #[test]
    fn captured_output_frames_every_physical_line() {
        let rec = RecordingSink::shared();
        let capture = CapturedOutput {
            sink: Arc::clone(&rec) as _,
            prefix: Arc::from(&b"[svc] "[..]),
            node: None,
            level: NarrationLevel::Every,
        };
        capture.emit(LogStream::Stderr, "[ RUN ] run_cmd: true");
        capture.emit(LogStream::Stderr, "[ OK  ] sleep 1s (0ms)\n");
        capture.emit(LogStream::Stderr, "tool result: 167-a\n168-b\n169-c");
        let lines: Vec<Vec<u8>> = rec.lines().into_iter().map(|(_, l)| l).collect();
        assert_eq!(
            lines,
            [
                b"[svc] [ RUN ] run_cmd: true\n".to_vec(),
                b"[svc] [ OK  ] sleep 1s (0ms)\n".to_vec(),
                b"[svc] tool result: 167-a\n".to_vec(),
                b"[svc] 168-b\n".to_vec(),
                b"[svc] 169-c\n".to_vec(),
            ]
        );
    }

    /// `CapturedOutput::narrate` writes `[TAG] text` on stderr as `emit` frames it, every
    /// physical line of a multi-line record wearing the prefix. At `Failures` a step that
    /// went well and the run's closing `fail` write nothing, and each failure record is
    /// written whole, its continuation lines included.
    #[test]
    fn narrate_writes_whole_the_records_its_level_shows() {
        let records = [
            ("RUN", "run_cmd: printf '%s' \"日本\n✓\""),
            ("ERR", "run_cmd: printf '%s' \"日本\n✓\" (exit 1, 5ms)"),
            ("OK", "run_agent: bot (1 turns, 7.23s)"),
            ("wf", "run_agent: bot timed out after 5s - sending SIGKILL"),
            ("SIG", "run_agent: bot (killed by SIGKILL)"),
            ("fail", "s.afk:3: boom ✗"),
        ];
        let narrated = |level: NarrationLevel| {
            let rec = RecordingSink::shared();
            let capture = CapturedOutput {
                sink: Arc::clone(&rec) as _,
                prefix: Arc::from(&b"[svc] "[..]),
                node: None,
                level,
            };
            for (tag_label, text) in records {
                capture.narrate(tag_label, text);
            }
            rec.lines()
                .into_iter()
                .map(|(stream, line)| {
                    assert_eq!(stream, LogStream::Stderr, "narration rides stderr");
                    String::from_utf8(line).unwrap()
                })
                .collect::<Vec<String>>()
        };
        assert_eq!(
            narrated(NarrationLevel::Every),
            [
                "[svc] [RUN] run_cmd: printf '%s' \"日本\n",
                "[svc] ✓\"\n",
                "[svc] [ERR] run_cmd: printf '%s' \"日本\n",
                "[svc] ✓\" (exit 1, 5ms)\n",
                "[svc] [OK] run_agent: bot (1 turns, 7.23s)\n",
                "[svc] [wf] run_agent: bot timed out after 5s - sending SIGKILL\n",
                "[svc] [SIG] run_agent: bot (killed by SIGKILL)\n",
                "[svc] [fail] s.afk:3: boom ✗\n",
            ]
        );
        assert_eq!(
            narrated(NarrationLevel::Failures),
            [
                "[svc] [ERR] run_cmd: printf '%s' \"日本\n",
                "[svc] ✓\" (exit 1, 5ms)\n",
                "[svc] [wf] run_agent: bot timed out after 5s - sending SIGKILL\n",
                "[svc] [SIG] run_agent: bot (killed by SIGKILL)\n",
            ]
        );
    }

    /// A masked sink shows every secret its mask holds as `***`, one registered after the
    /// sink was made too, on each of the three ways a line reaches a sink, keeping its stream
    /// and node; a line holding no secret passes byte for byte, a non-UTF-8 one included.
    #[test]
    fn a_masked_sink_hides_each_secret_on_every_path_a_line_takes() {
        let rec = RecordingSink::shared();
        let mask = Mask::default();
        mask.add("tok-一");
        let sink = MaskedSink::over(&(Arc::clone(&rec) as Arc<dyn LogSink>), &mask);
        sink.write_line(LogStream::Stdout, "[svc] using tok-一\n".as_bytes());
        mask.add("late-秘密");
        sink.write_line_tagged(
            LogStream::Stderr,
            "[svc] late-秘密 then tok-一\n".as_bytes(),
            Some(7),
        );
        sink.try_write_line_tagged(LogStream::Stderr, b"[svc] \xff plain\n", Some(8))
            .expect("the recording sink takes every line");
        let records: Vec<(LogStream, Vec<u8>, Option<u64>)> = rec
            .records()
            .into_iter()
            .map(|r| (r.stream, r.line, r.node))
            .collect();
        assert_eq!(
            records,
            [
                (LogStream::Stdout, b"[svc] using ***\n".to_vec(), None),
                (LogStream::Stderr, b"[svc] *** then ***\n".to_vec(), Some(7)),
                (LogStream::Stderr, b"[svc] \xff plain\n".to_vec(), Some(8)),
            ]
        );
    }

    /// A `Write` sink over a shared byte buffer, so a test can read back what the
    /// tee's installed file received.
    #[derive(Clone)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A `Write` sink that panics inside every write, standing in for a run's writer
    /// that panics while the sink holds its lock.
    struct PanickingWriter;
    impl Write for PanickingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            panic!("the writer panics mid-write");
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A tee over `rec` whose file branch stamps against the fixed clock — the
    /// production shape (the tee IS the service sink).
    fn tee_over(rec: &Arc<RecordingSink>) -> RunFileTee {
        RunFileTee::new(Arc::new(FixedClock(fixed())), Arc::clone(rec) as _)
    }

    /// §4: a line fans to BOTH the primary sink and the installed run file; after `clear`
    /// the file no longer receives lines while the primary still does, and with no file
    /// installed (between runs, any fault) the tee is a transparent pass-through. The tee
    /// stamps its **file** branch only, split per physical line, while the primary (the
    /// TUI's `ChannelLogSink`, which renders its own stamp from a structured `StampTime`)
    /// sees each write once, raw, so the ring is never double-stamped.
    #[test]
    fn tee_fans_to_primary_and_the_installed_file_until_cleared() {
        let rec = RecordingSink::shared();
        let tee = tee_over(&rec);
        tee.write_line(LogStream::Stderr, b"[svc] before\n");
        let buf = Arc::new(Mutex::new(Vec::new()));
        tee.install(Box::new(SharedBuf(Arc::clone(&buf))));
        tee.write_line(LogStream::Stdout, b"[svc] one\na\n");
        tee.clear();
        tee.write_line(LogStream::Stdout, b"[svc] two\n");

        assert_eq!(
            rec.lines(),
            [
                (LogStream::Stderr, b"[svc] before\n".to_vec()),
                (LogStream::Stdout, b"[svc] one\na\n".to_vec()),
                (LogStream::Stdout, b"[svc] two\n".to_vec()),
            ]
        );
        assert_eq!(
            &*buf.lock().unwrap(),
            b"260626 17:42:09.123 [svc] one\n260626 17:42:09.123 a\n",
            "the file is stamped per line, and a cleared file gets no more"
        );
    }

    /// ADR-0059: because `file_sink` and the tee share one `RunFile`, an afkd **record**
    /// line (via the tee) and a **child** line (via `file_sink`) interleave into the one
    /// `run.log` in write order — `run.log` stays the complete transcript even when the
    /// child branch skips the primary.
    #[test]
    fn records_and_child_interleave_into_one_run_log() {
        let rec = RecordingSink::shared();
        let tee = tee_over(&rec);
        let buf = Arc::new(Mutex::new(Vec::new()));
        tee.install(Box::new(SharedBuf(Arc::clone(&buf))));
        let child = tee.file_sink();

        tee.write_line(LogStream::Stderr, b"[svc] [RUN] step\n");
        child.write_line(LogStream::Stdout, b"[svc] hello from child\n");
        tee.write_line(LogStream::Stderr, b"[svc] [OK] step\n");

        assert_eq!(
            &*buf.lock().unwrap(),
            b"260626 17:42:09.123 [svc] [RUN] step\n\
              260626 17:42:09.123 [svc] hello from child\n\
              260626 17:42:09.123 [svc] [OK] step\n"
        );
        // The primary (stdout/journal) saw the two records but NOT the child line.
        assert_eq!(
            rec.lines()
                .iter()
                .map(|(_, l)| l.clone())
                .collect::<Vec<_>>(),
            vec![
                b"[svc] [RUN] step\n".to_vec(),
                b"[svc] [OK] step\n".to_vec()
            ]
        );
    }

    /// A writer that panics inside one run's write poisons the run file's lock. The next
    /// run's `run.log` is still written: both the tee's records and the child lines through
    /// `file_sink`, which share the one `RunFile`, stamped and in write order, while the
    /// primary still sees only the records.
    #[test]
    fn a_panic_in_one_runs_log_writer_leaves_the_next_runs_log_written() {
        let rec = RecordingSink::shared();
        let tee = tee_over(&rec);

        tee.install(Box::new(PanickingWriter));
        let first = std::panic::catch_unwind(AssertUnwindSafe(|| {
            tee.write_line(LogStream::Stderr, b"[svc] [RUN] step\n");
        }));
        assert!(first.is_err(), "run 1's writer panicked");
        assert!(tee.file.0.is_poisoned(), "run 1's panic poisoned the lock");
        tee.clear();

        let buf = Arc::new(Mutex::new(Vec::new()));
        tee.install(Box::new(SharedBuf(Arc::clone(&buf))));
        tee.write_line(LogStream::Stderr, "[svc] [OK] 部署 🚀\n".as_bytes());
        tee.file_sink()
            .write_line(LogStream::Stdout, b"[svc] hello\n");

        assert_eq!(
            String::from_utf8(buf.lock().unwrap().clone()).unwrap(),
            "260626 17:42:09.123 [svc] [OK] 部署 🚀\n\
             260626 17:42:09.123 [svc] hello\n",
            "run 2's run.log holds its record and its child line"
        );
        assert_eq!(
            rec.lines()
                .iter()
                .map(|(_, l)| l.clone())
                .collect::<Vec<_>>(),
            vec![
                b"[svc] [RUN] step\n".to_vec(),
                "[svc] [OK] 部署 🚀\n".as_bytes().to_vec()
            ],
            "the primary saw both runs' records and no child line"
        );
    }

    /// A child line with no trailing newline (`printf '%s' …`) ends its `run.log` record,
    /// so the `[OK]` record after it, and any later partial line, each start a line of
    /// their own. The primary still receives the caller's bytes unchanged.
    #[test]
    fn an_unterminated_line_ends_its_run_log_record() {
        let rec = RecordingSink::shared();
        let tee = tee_over(&rec);
        let buf = Arc::new(Mutex::new(Vec::new()));
        tee.install(Box::new(SharedBuf(Arc::clone(&buf))));

        tee.file_sink().write_line(
            LogStream::Stdout,
            "[svc] [printf] {\"a\":\"é宽\"}".as_bytes(),
        );
        tee.write_line(LogStream::Stderr, b"[svc] [OK] sh: printf\n");
        tee.write_line(LogStream::Stdout, b"[svc] partial");

        assert_eq!(
            String::from_utf8(buf.lock().unwrap().clone()).unwrap(),
            "260626 17:42:09.123 [svc] [printf] {\"a\":\"é宽\"}\n\
             260626 17:42:09.123 [svc] [OK] sh: printf\n\
             260626 17:42:09.123 [svc] partial\n"
        );
        assert_eq!(
            rec.lines()
                .iter()
                .map(|(_, l)| l.clone())
                .collect::<Vec<_>>(),
            vec![
                b"[svc] [OK] sh: printf\n".to_vec(),
                b"[svc] partial".to_vec()
            ],
            "the primary is not terminated"
        );
    }

    /// A shared `Write` factory that yields `SharedBuf` over `buf` on its one call and
    /// tallies how many times it was asked to open — so a test can prove lazy open.
    fn counting_factory(
        buf: &Arc<Mutex<Vec<u8>>>,
        calls: &Arc<AtomicUsize>,
    ) -> Box<dyn FnOnce() -> Option<Box<dyn Write + Send>> + Send> {
        let buf = Arc::clone(buf);
        let calls = Arc::clone(calls);
        Box::new(move || {
            calls.fetch_add(1, Ordering::Relaxed);
            Some(Box::new(SharedBuf(buf)) as Box<dyn Write + Send>)
        })
    }

    /// An installed sink renders one JSON line per event, in the fixed schema
    /// `tracefile.rs`'s reader mirrors: an `Opened` (kind, parent or `null`, label and
    /// detail, ASCII `at` stamp), its `Closed` (status, elapsed, tagged `out`,
    /// cost/turns/tokens, or the `null` sentinels a container's close takes), and a
    /// `Relabeled`, whose label is escaped through the same `push_json_string` so no raw
    /// control byte reaches the JSONL.
    #[test]
    fn renders_opened_and_closed_lines() {
        let sink = JsonlTraceSink::new();
        let buf = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        sink.install(counting_factory(&buf, &calls));

        let opened = |id, parent, kind, label: &str| TraceEvent::Opened {
            node: TraceNode {
                id,
                parent,
                kind,
                label: label.into(),
                detail: String::new(),
            },
            at: fixed(),
        };
        sink.emit(opened(1, None, NodeKind::Cmd, "echo hi"));
        sink.emit(TraceEvent::Closed {
            id: 1,
            status: NodeStatus::Ok,
            elapsed_ms: 12,
            out: Some(OutSize::Lines(2)),
            cost: Some(0.05),
            turns: Some(3),
            tokens: Some(100),
        });
        sink.emit(opened(2, Some(1), NodeKind::Parallel, ""));
        sink.emit(TraceEvent::Closed {
            id: 2,
            status: NodeStatus::Failed,
            elapsed_ms: 0,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        });
        sink.emit(TraceEvent::Relabeled {
            id: 7,
            label: "🚀 \"部署\"\tstep\n2".into(),
        });

        let written = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert_eq!(
            written,
            "{\"ev\":\"opened\",\"id\":1,\"parent\":null,\"kind\":\"cmd\",\
             \"label\":\"echo hi\",\"detail\":\"\",\"at\":\"260626 17:42:09.123\"}\n\
             {\"ev\":\"closed\",\"id\":1,\"status\":\"ok\",\"elapsed_ms\":12,\
             \"out\":{\"lines\":2},\"cost\":0.05,\"turns\":3,\"tokens\":100}\n\
             {\"ev\":\"opened\",\"id\":2,\"parent\":1,\"kind\":\"parallel\",\
             \"label\":\"\",\"detail\":\"\",\"at\":\"260626 17:42:09.123\"}\n\
             {\"ev\":\"closed\",\"id\":2,\"status\":\"failed\",\"elapsed_ms\":0,\
             \"out\":null,\"cost\":null,\"turns\":null,\"tokens\":null}\n\
             {\"ev\":\"relabeled\",\"id\":7,\"label\":\"🚀 \\\"部署\\\"\\tstep\\n2\"}\n"
        );
    }

    /// The lazy-open guarantee: the factory is called only for the first node, so a
    /// run that opens none mints no (empty) file even when it begins and ends; the run
    /// records ride the lazy open and never force it. An idle sink (never installed, or
    /// after `clear`) drops every event: the between-runs state writes nothing.
    #[test]
    fn no_node_no_trace_file() {
        let closed = || TraceEvent::Closed {
            id: 1,
            status: NodeStatus::Ok,
            elapsed_ms: 0,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        };
        let idle = JsonlTraceSink::new();
        idle.emit(closed());
        idle.run_began("main");
        idle.run_ended(true, 1);

        let sink = JsonlTraceSink::new();
        let buf = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        sink.install(counting_factory(&buf, &calls));
        sink.run_began("main");
        sink.run_ended(false, 5);
        sink.clear();
        sink.emit(closed());
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "the factory was never called"
        );
        assert!(buf.lock().unwrap().is_empty());
    }

    /// A factory that cannot create the file (an unwritable scratch dir) drops the
    /// event and every later one this run — no panic, nothing written, no retry.
    #[test]
    fn unwritable_dir_drops_events_without_panicking() {
        let sink = JsonlTraceSink::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);
        sink.install(Box::new(move || {
            calls_c.fetch_add(1, Ordering::Relaxed);
            None
        }));
        for _ in 0..3 {
            sink.emit(TraceEvent::Closed {
                id: 1,
                status: NodeStatus::Ok,
                elapsed_ms: 0,
                out: None,
                cost: None,
                turns: None,
                tokens: None,
            });
        }
        // The factory ran once (on the first event); the failed open reverted to Idle, so
        // the later events short-circuit and never retry.
        assert_eq!(calls.load(Ordering::Relaxed), 1, "no retry storm");
    }

    /// The run records bracket the run's nodes: the beginning, armed before the first node,
    /// is written by the lazy open as the line ahead of it, and the end follows the last
    /// node — four lines from one factory call, a multi-line unicode label left intact.
    #[test]
    fn run_records_bracket_a_runs_nodes() {
        let sink = JsonlTraceSink::new();
        let buf = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        sink.install(counting_factory(&buf, &calls));

        sink.run_began("on_run(ENG-2011)");
        sink.emit(TraceEvent::Opened {
            node: TraceNode {
                id: 1,
                parent: None,
                kind: NodeKind::Cmd,
                label: "printf '部署 🚀\nstep 2'".into(),
                detail: String::new(),
            },
            at: fixed(),
        });
        sink.emit(TraceEvent::Closed {
            id: 1,
            status: NodeStatus::Ok,
            elapsed_ms: 4,
            out: Some(OutSize::Lines(2)),
            cost: None,
            turns: None,
            tokens: None,
        });
        sink.run_ended(true, 3012);

        let written = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 4, "{written}");
        assert_eq!(lines[0], "{\"ev\":\"began\",\"root\":\"on_run(ENG-2011)\"}");
        assert!(
            lines[1].starts_with("{\"ev\":\"opened\",\"id\":1,"),
            "{}",
            lines[1]
        );
        assert!(lines[1].contains("部署 🚀\\nstep 2"), "{}", lines[1]);
        assert!(
            lines[2].starts_with("{\"ev\":\"closed\",\"id\":1,"),
            "{}",
            lines[2]
        );
        assert_eq!(
            lines[3],
            "{\"ev\":\"ended\",\"outcome\":\"ok\",\"elapsed_ms\":3012}"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1, "one lazy open");
    }

    /// On a file already open, the beginning is written at once, and a failed run's end
    /// carries `"outcome":"failed"`.
    #[test]
    fn run_began_on_an_open_file_is_written_at_once() {
        let sink = JsonlTraceSink::new();
        let buf = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        sink.install(counting_factory(&buf, &calls));
        sink.emit(TraceEvent::Relabeled {
            id: 1,
            label: "early".into(),
        });
        sink.run_began("init");
        sink.run_ended(false, 7);

        let written = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 3, "{written}");
        assert_eq!(lines[1], "{\"ev\":\"began\",\"root\":\"init\"}");
        assert_eq!(
            lines[2],
            "{\"ev\":\"ended\",\"outcome\":\"failed\",\"elapsed_ms\":7}"
        );
    }

    /// A root line is escaped as any label is, so a quote, a newline or a wide character in
    /// a claim cannot break the record.
    #[test]
    fn the_root_line_is_a_json_string() {
        let sink = JsonlTraceSink::new();
        let buf = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        sink.install(counting_factory(&buf, &calls));
        sink.run_began("on_run(\"日本\"\n2)");
        sink.emit(TraceEvent::Relabeled {
            id: 1,
            label: "x".into(),
        });
        let written = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert_eq!(
            written.lines().next(),
            Some("{\"ev\":\"began\",\"root\":\"on_run(\\\"日本\\\"\\n2)\"}")
        );
    }

    /// `Said` and `Failed` and a `call` node are written in the fixed schema the reader
    /// mirrors: an absent parent or id is `null`, and the text is escaped.
    #[test]
    fn renders_said_failed_and_call_lines() {
        let sink = JsonlTraceSink::new();
        let buf = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        sink.install(counting_factory(&buf, &calls));
        sink.emit(TraceEvent::Opened {
            node: TraceNode {
                id: 1,
                parent: None,
                kind: NodeKind::Call,
                label: "git.fetch(\"origin\", \"master\")".into(),
                detail: String::new(),
            },
            at: fixed(),
        });
        sink.emit(TraceEvent::Said {
            parent: Some(1),
            text: "done — \"日本\"\nnext".into(),
        });
        sink.emit(TraceEvent::Said {
            parent: None,
            text: "orphan".into(),
        });
        sink.emit(TraceEvent::Failed {
            id: Some(1),
            error: "exit status 1".into(),
        });
        sink.emit(TraceEvent::Failed {
            id: None,
            error: "a type fault".into(),
        });
        let written = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert_eq!(
            written,
            "{\"ev\":\"opened\",\"id\":1,\"parent\":null,\"kind\":\"call\",\
             \"label\":\"git.fetch(\\\"origin\\\", \\\"master\\\")\",\"detail\":\"\",\
             \"at\":\"260626 17:42:09.123\"}\n\
             {\"ev\":\"said\",\"parent\":1,\"text\":\"done — \\\"日本\\\"\\nnext\"}\n\
             {\"ev\":\"said\",\"parent\":null,\"text\":\"orphan\"}\n\
             {\"ev\":\"failed\",\"id\":1,\"error\":\"exit status 1\"}\n\
             {\"ev\":\"failed\",\"id\":null,\"error\":\"a type fault\"}\n"
        );
    }

    /// A panic while the sink holds its lock, in run 1's writer or in its opener, poisons
    /// the lock. The next run's `trace.jsonl` still carries its whole record: `began`, the
    /// node's `opened` and `closed`, and `ended`, from one lazy open.
    #[test]
    fn a_panic_in_one_runs_trace_writer_leaves_the_next_runs_trace_written() {
        let rows: [(&str, TraceOpen); 2] = [
            (
                "writer",
                Box::new(|| Some(Box::new(PanickingWriter) as Box<dyn Write + Send>)),
            ),
            ("opener", Box::new(|| panic!("the opener panics"))),
        ];
        let opened = || TraceEvent::Opened {
            node: TraceNode {
                id: 1,
                parent: None,
                kind: NodeKind::Cmd,
                label: "printf '部署 🚀\nstep 2'".into(),
                detail: String::new(),
            },
            at: fixed(),
        };
        for (source, open) in rows {
            let sink = JsonlTraceSink::new();
            sink.install(open);
            sink.run_began("main");
            let first = std::panic::catch_unwind(AssertUnwindSafe(|| sink.emit(opened())));
            assert!(first.is_err(), "{source}: run 1 panicked");
            assert!(
                sink.current.is_poisoned(),
                "{source}: run 1's panic poisoned the lock"
            );
            sink.clear();

            let buf = Arc::new(Mutex::new(Vec::new()));
            let calls = Arc::new(AtomicUsize::new(0));
            sink.install(counting_factory(&buf, &calls));
            sink.run_began("main");
            sink.emit(opened());
            sink.emit(TraceEvent::Closed {
                id: 1,
                status: NodeStatus::Ok,
                elapsed_ms: 4,
                out: Some(OutSize::Lines(2)),
                cost: None,
                turns: None,
                tokens: None,
            });
            sink.run_ended(true, 3012);

            let written = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
            let lines: Vec<&str> = written.lines().collect();
            assert_eq!(lines.len(), 4, "{source}: {written}");
            assert_eq!(lines[0], "{\"ev\":\"began\",\"root\":\"main\"}", "{source}");
            assert!(
                lines[1].starts_with("{\"ev\":\"opened\",\"id\":1,"),
                "{source}: {}",
                lines[1]
            );
            assert!(
                lines[1].contains("部署 🚀\\nstep 2"),
                "{source}: {}",
                lines[1]
            );
            assert!(
                lines[2].starts_with("{\"ev\":\"closed\",\"id\":1,"),
                "{source}: {}",
                lines[2]
            );
            assert_eq!(
                lines[3], "{\"ev\":\"ended\",\"outcome\":\"ok\",\"elapsed_ms\":3012}",
                "{source}"
            );
            assert_eq!(calls.load(Ordering::Relaxed), 1, "{source}: one lazy open");
        }
    }

    /// The file opener a dir-minting seam hands [`RunFileLog::open`]: each name lands
    /// inside `dir`.
    fn opener_in(
        dir: std::path::PathBuf,
    ) -> impl Fn(&str) -> Option<Box<dyn Write + Send>> + Send + 'static {
        move |file| {
            std::fs::File::create(dir.join(file))
                .ok()
                .map(|f| Box::new(f) as Box<dyn Write + Send>)
        }
    }

    /// The per-run guard (ADR-0068): [`RunFileLog::open`] wired with **both** a
    /// [`RunFileTee`] and a [`JsonlTraceSink`] over one run dir opens `run.log` eagerly
    /// and arms `trace.jsonl` lazily; a node emitted through a [`TraceHandle`] over the same
    /// sink lands in `trace.jsonl`, and — the point of the guard — a `Drop` clears **both**,
    /// so a line written / a node emitted after the run ends reaches neither file.
    #[test]
    fn open_arms_both_run_log_and_trace_then_clears_on_drop() {
        let dir = tempfile::TempDir::new().unwrap();
        // The seam has already minted the run dir; the opener writes inside it.
        let run_dir = dir.path().join("260717-114749-card-abc-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        let run_log_path = run_dir.join(RUN_LOG_FILE);
        let trace_path = run_dir.join(TRACE_FILE);

        let clock: Arc<dyn LogClock> = Arc::new(crate::logclock::EpochLogClock);
        let tee = Arc::new(RunFileTee::new(Arc::clone(&clock), RecordingSink::shared()));
        let sink = Arc::new(JsonlTraceSink::new());
        // A handle over the SAME sink, exactly as the composition root stamps onto every
        // run's context — the only thing that reaches the armed file.
        let handle = TraceHandle::new(Arc::clone(&sink) as Arc<dyn TraceSink>, "svc", clock);

        {
            let _guard = RunFileLog::open(Some(&tee), Some(&sink), opener_in(run_dir.clone()));
            // `run.log` opens eagerly; `trace.jsonl` is armed but not yet on disk (lazy).
            assert!(run_log_path.exists(), "run.log opens eagerly");
            assert!(
                !trace_path.exists(),
                "trace.jsonl is lazy — no node emitted yet"
            );

            // A nested-workflow shape: a Workflow node with a Cmd child under it.
            let outer = handle.opened(None, NodeKind::Workflow, "task".into(), String::new());
            let inner = handle.opened(
                Some(outer),
                NodeKind::Workflow,
                "implement".into(),
                String::new(),
            );
            let leaf = handle.opened(
                Some(inner),
                NodeKind::Cmd,
                "cargo build".into(),
                String::new(),
            );
            handle.closed(leaf, NodeStatus::Ok, 0, None, None, None, None);
            tee.write_line(LogStream::Stdout, b"a run.log line");
        }

        // After the guard drops, both files hold what the run wrote and no more.
        let trace = std::fs::read_to_string(&trace_path).unwrap();
        assert!(trace.contains("\"kind\":\"workflow\""), "{trace}");
        assert!(trace.contains("\"kind\":\"cmd\""), "{trace}");
        // The nested shape: the inner workflow parents onto the outer, the cmd onto the inner.
        assert!(
            trace.contains("\"parent\":null") && trace.contains("\"kind\":\"cmd\""),
            "trace holds the full workflow → sub-workflow → cmd tree: {trace}"
        );
        let run_log = std::fs::read_to_string(&run_log_path).unwrap();
        assert!(run_log.contains("a run.log line"), "{run_log}");

        // The clear is the point: post-drop the sinks are Idle, so a further node / line
        // reaches neither file (the tee cleared, the trace sink back to Idle).
        let _ = handle.opened(None, NodeKind::Cmd, "after".into(), String::new());
        tee.write_line(LogStream::Stdout, b"after-drop line");
        assert_eq!(
            std::fs::read_to_string(&trace_path).unwrap(),
            trace,
            "trace cleared on drop"
        );
        assert_eq!(
            std::fs::read_to_string(&run_log_path).unwrap(),
            run_log,
            "run.log cleared on drop"
        );
    }

    /// The `trace: None` arm (the `validate`/`doctor` build, which never runs) arms nothing:
    /// `open` with a `run.log` tee but no trace sink leaves the passed-in sink Idle, so a node
    /// emitted through a handle over it writes no `trace.jsonl` — the parity of the `run_log:
    /// None` no-op the tee leg already had. With neither sink wired, nothing opens at all.
    #[test]
    fn open_with_no_trace_sink_arms_no_trace_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let run_dir = dir.path().join("260717-114749-card-abc-1");
        std::fs::create_dir_all(&run_dir).unwrap();

        let clock: Arc<dyn LogClock> = Arc::new(crate::logclock::EpochLogClock);
        let tee = Arc::new(RunFileTee::new(Arc::clone(&clock), RecordingSink::shared()));
        let sink = Arc::new(JsonlTraceSink::new());
        let handle = TraceHandle::new(Arc::clone(&sink) as Arc<dyn TraceSink>, "svc", clock);

        let _guard = RunFileLog::open(Some(&tee), None, opener_in(run_dir.clone()));
        let _ = handle.opened(None, NodeKind::Cmd, "x".into(), String::new());
        assert!(
            !run_dir.join(TRACE_FILE).exists(),
            "no trace sink wired — nothing armed"
        );

        drop(RunFileLog::open(None, None, |_| {
            panic!("nothing is wired, so nothing opens")
        }));
    }
}
