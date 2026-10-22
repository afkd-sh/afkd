//! The log-capture seam: a [`LogSink`] that generalises *where* a service's
//! prefixed output lines go (ADR-0027).
//!
//! Today a child's stdout/stderr (and the supervisor's `init`/`cleanup`-fault
//! diagnostics) stream straight to the real `stdout`/`stderr`. That is exactly
//! wrong for the interactive TUI, which runs inside `ratatui`'s alternate screen:
//! a single stray write corrupts the frame. This seam abstracts the destination so
//! the **headless** path keeps writing the assembled line to the console (the default
//! [`StdioSink`], which renders it as printable cells —
//! [`logtext`](crate::logtext)), while the **interactive** path routes every line into
//! a capture channel (the tui crate's `ChannelLogSink`) and **never** touches the
//! terminal.
//!
//! ## DAG note — why this lives in `engine`, not `system`
//!
//! ADR-0027 nominates the `system` crate (beside `pump_prefixed`). But the
//! supervisor's `init`/`cleanup`-fault diagnostics (`supervisor.rs`) also bypass
//! capture and **must** route through the sink in interactive mode — and the
//! supervisor lives in this OS-free `engine` crate, which cannot depend on `system`
//! (the arrow points `engine ◀ system`). Defining the trait here is therefore the
//! cleaner one-way DAG: **both** `system`'s `drain_capturing` and this crate's
//! supervisor use it, and the front-end (`tui`/`app`) implements it — exactly the
//! ownership shape of the [`Reporter`](crate::report::Reporter) seam (trait in the
//! backend leaf, impl in the frontend). The seam itself is OS-free and vendor-blind:
//! it names no TTY and no `std::process`; the default [`StdioSink`] is the only place
//! the real console handles appear, and it is a `system`-free leaf so the engine
//! stays pure.

use std::io::Write;
use std::sync::{Arc, Mutex};

use crate::logclock::LogClock;
use crate::logtext::{is_format_char, sanitize_console_bytes};
use crate::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceSink};

/// Which standard stream a captured line belongs to. The default [`StdioSink`]
/// maps these to the real `stdout`/`stderr`; a capturing sink may tag the line or
/// ignore the distinction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogStream {
    /// The child's standard output.
    Stdout,
    /// The child's standard error (also the supervisor's fault diagnostics).
    Stderr,
}

/// The destination of a service's prefixed output lines (ADR-0027).
///
/// Each call receives one **fully-prefixed** line — the `[service-name]` label has
/// already been stamped (by [`crate::report`] callers or by `system`'s
/// `drain_capturing`) — as raw bytes (so non-UTF-8 child output crosses the seam
/// losslessly; what an implementation then does with it is its own contract — the
/// console and ring sinks decode lossily to render, the file sinks keep the bytes),
/// tagged with the [`LogStream`] it came from. Implementations **must
/// not block or panic**: the engine calls this on a service's hot path (every output
/// line) and never inspects a result, so a full/closed capture channel drops the line
/// rather than stalling the run.
///
/// `Send + Sync` so one shared sink (`Arc`) fans out across every service thread, the
/// same as the [`Reporter`](crate::report::Reporter) seam.
pub trait LogSink: Send + Sync {
    /// Emit one prefixed line `line` (raw bytes, including its trailing newline if the
    /// source had one) on `stream`. Best-effort: never block, never panic.
    fn write_line(&self, stream: LogStream, line: &[u8]);

    /// Emit one prefixed line tagged with the trace `node` that produced it (ADR-0068):
    /// the node-aware sibling of [`write_line`](Self::write_line), so an attached observer
    /// can scope a line's body under the run-tree leaf that emitted it. The default is
    /// **node-blind** — it drops the tag and forwards to [`write_line`](Self::write_line) —
    /// so a terminal/file/JSON sink (which records no node) needs no change. Only the sinks
    /// that mint a wire/ring line (the tui crate's `ChannelLogSink` and the app crate's
    /// `BroadcastLogSink`), and the one decorator above them on the tagged path
    /// ([`RunFileTee`]), override it to carry the tag through. Best-effort, same contract as
    /// `write_line`.
    fn write_line_tagged(&self, stream: LogStream, line: &[u8], node: Option<u64>) {
        let _ = node;
        self.write_line(stream, line);
    }
}

/// The default sink: write each prefixed line to the real `stdout`/`stderr`, rendered
/// as **printable cells** (ADR-0027, amended).
///
/// This is the headless `afkd` path: it locks the matching console handle and
/// writes the line with a single `write_all`, so a line stays atomic against other
/// threads sharing the handle — exactly the contract `pump_prefixed` had when it
/// wrote to a `stdout().lock()` directly. The seam still hands this sink the *assembled*
/// line; what changed with the amendment is the last step, [`sanitize_console_bytes`]:
/// a log line is attacker-influenced input (a forge trigger narrates a tracker title,
/// a child prints whatever it likes), so escape sequences, C0/DEL controls and Unicode
/// format characters are neutralized here rather than handed to the operator's
/// terminal. The line framing — one `write_all`, every `\n` where it was — is unchanged,
/// and the raw bytes are still preserved on disk by `run.log`.
#[derive(Debug, Default, Clone, Copy)]
pub struct StdioSink;

impl LogSink for StdioSink {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        // Render to printable cells first (total and infallible), then one `write_all`
        // per line under the locked handle: line-atomic against concurrent services,
        // exactly as the pre-seam direct-to-stdout path. A write error is ignored — a
        // broken console is not the run's concern, and the seam must never fault a run.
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

/// The default shared sink: an `Arc<StdioSink>` as an `Arc<dyn LogSink>`, so the
/// headless construction paths and the [`Supervisor`](crate::supervisor::Supervisor)
/// default both reach the same printable-cell console behaviour without naming the
/// concrete type.
pub fn stdio_sink() -> Arc<dyn LogSink> {
    Arc::new(StdioSink)
}

/// A structured sink (ADR-0059): emit **one JSON object per line** to real `stdout`,
/// for `journald`/Loki ingestion under `afkd --log-format=json`. Every record —
/// whatever the origin stream — goes to `stdout` so the output is a single
/// newline-delimited JSON stream; the original stream is carried in the `stream`
/// field. The record is `{"ts","service","stream","message"}`, where `ts` is a local
/// ISO-8601 stamp read from the shared [`LogClock`], `service` is captured at
/// construction (so a per-service sink tags every line), and `message` is the line
/// with its trailing newline trimmed (the `[TAG]` narration marker stays inline;
/// the `[service]` label is dropped upstream since it is a field here).
///
/// Best-effort like every sink: never blocks, never panics; a write error is dropped.
///
/// The record bytes are handed to an inner [`LogSink`] (default [`StdioSink`], so the
/// `--log-format=json` console stream is byte-identical to the old direct-to-stdout
/// path). [`with_sink`](Self::with_sink) swaps the destination for a file, so afkd's own
/// `daemon.log` can carry the same one-object-per-line records (ADR-0065) — the origin
/// stream still rides the `stream` field, and every record is emitted on
/// [`LogStream::Stdout`] to the inner sink so a JSON stream stays a single sequence.
pub struct JsonSink {
    service: String,
    clock: Arc<dyn LogClock>,
    inner: Arc<dyn LogSink>,
}

impl JsonSink {
    /// A JSON sink tagging every emitted line with `service`, stamping `ts` from `clock`,
    /// writing each record to the real `stdout` (the default `--log-format=json` stream).
    pub fn new(service: impl Into<String>, clock: Arc<dyn LogClock>) -> Self {
        Self::with_sink(service, clock, Arc::new(StdioSink))
    }

    /// A JSON sink writing each record to `inner` rather than the real `stdout` — the file
    /// destination `daemon.log` uses (ADR-0065). Otherwise identical to [`new`](Self::new):
    /// same four-field record, same `service` tag, same per-line `ts` stamp.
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

    /// Build the one-line JSON record (including its trailing `\n`) for `line` — the
    /// pure formatter `write_line` emits, split out so the field layout and escaping
    /// are unit-testable without capturing process stdout.
    fn record(&self, stream: LogStream, line: &[u8]) -> String {
        let t = self.clock.now_local();
        // A full-year ISO-8601 local stamp to the millisecond (Loki/journald prefer it
        // to the compact `yymmdd` console form): `2026-07-11T17:15:23.753`.
        let ts = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}",
            t.year, t.month, t.day, t.hour, t.minute, t.second, t.millis
        );
        let stream_str = match stream {
            LogStream::Stdout => "stdout",
            LogStream::Stderr => "stderr",
        };
        // Non-UTF-8 child bytes pass through lossily; drop exactly one trailing newline
        // (the record is itself newline-delimited).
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
        // Every record — whatever the origin stream — is emitted on `Stdout` to the inner
        // sink so the output is a single newline-delimited JSON stream (the origin rides
        // the `stream` field). The default `StdioSink` routes that to the real stdout,
        // byte-identical to the pre-seam direct write; a file inner (`daemon.log`) writes
        // it there instead.
        self.inner
            .write_line(LogStream::Stdout, self.record(stream, line).as_bytes());
    }
}

/// Append `s` to `out` as a JSON string literal (surrounding quotes + minimal
/// escaping): `"`, `\`, the C0 control chars, `DEL`, the Unicode format characters
/// ([`is_format_char`]), and the JSON-mandated short escapes. Enough to keep every log
/// line valid JSON without pulling a serializer into the vendor-blind engine core.
///
/// A JSON record is a **machine** stream, so the classes the render surfaces *drop*
/// ([`sanitize_log_line`](crate::logtext::sanitize_log_line)) are escaped here instead:
/// losslessness plus validity is this format's contract, and an escaped `\u202e`
/// in a record is inert text wherever it is read. Escaping exactly that set is also what keeps
/// `sanitize_console_bytes(record) == record` — so the `--log-format json` console
/// stream is unaffected by the console sanitizer above, and the `daemon.log` tee's two
/// branches stay byte-identical on that format (asserted by
/// `sanitizing_a_json_record_is_a_no_op`).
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
                // JSON has no six-digit escape, and the `Cf` set reaches beyond the BMP
                // (the tag block, the musical-notation controls): a supplementary
                // codepoint must be emitted as a **surrogate pair**, else a strict
                // parser reads `1` as `U+E004` followed by a literal `1`.
                // `encode_utf16` yields one unit for a BMP char and two above it.
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The run-trace seam's JSONL writer (ADR-0068 / ADR-0050 §3): the concrete
/// [`TraceSink`](crate::trace::TraceSink) that projects a run's node tree into the
/// run's `trace.jsonl`, **one [`TraceEvent`](crate::trace::TraceEvent) per line**. It is
/// the trace sibling of [`RunFileTee`]'s file half — the dir-minting seam (system's
/// `ServiceRunner`, forge's attempt) mints the per-run `File` (this crate owns no
/// `std::fs`) and re-points the sink each run through [`RunFileLog`]:
/// [`install`](Self::install) arms this run's file target and [`clear`](Self::clear)
/// detaches it at run end. Because services run serially, the
/// interior-mutable "current destination" has a clean single-writer lifetime.
///
/// `install` does not open the file; it stores a factory closure the sink calls **once**,
/// on the first emitted event. A run that opens no node therefore leaves no empty
/// `trace.jsonl` behind. A factory that fails (an unwritable scratch dir) drops that
/// event and every later one this run — no retry storm — and never faults the run.
///
/// **Serializer-free (ADR-0059).** Each event is rendered to JSON by hand, reusing
/// [`push_json_string`], so the engine core stays free of a serializer and
/// [`crate::trace`] names none.
///
/// **Run records.** Beside its node events the file carries the run's own beginning and
/// end, written by the service runner through [`run_began`](Self::run_began) and
/// [`run_ended`](Self::run_ended): `{"ev":"began"}` and
/// `{"ev":"ended","outcome":"ok","elapsed_ms":N}`. They settle the run's verdict for
/// `afkd runs` — an unsandboxed body opens one root per top-level step, so "every root
/// closed" cannot tell a run between two steps from one that has ended. They are not
/// [`TraceEvent`](crate::trace::TraceEvent)s, so they never reach the wire or a tree, and
/// a reader that predates them drops them as an unknown `ev`. The beginning rides the
/// lazy open — it is written as the line before the first node — so a run that opens no
/// node still leaves no file.
///
/// Best-effort throughout, like every sink: a poisoned lock or a write/flush error drops
/// the line rather than panicking, and the writer is flushed per line so a killed run
/// keeps the lines it already emitted (mirroring [`RunFile`]).
pub struct JsonlTraceSink {
    current: Mutex<TraceDest>,
}

/// The factory the sink calls once to mint this run's writer (lazy open). Returns `None`
/// when the file cannot be created, leaving the sink idle for the rest of the run.
type TraceOpen = Box<dyn FnOnce() -> Option<Box<dyn Write + Send>> + Send>;

/// The sink's current per-run destination: idle between runs, armed-but-unopened after
/// [`JsonlTraceSink::install`], or the open writer after the first event.
enum TraceDest {
    /// Between runs (and after a failed open): every event drops.
    Idle,
    /// Armed by `install`, not yet opened: the factory mints the file on the first event
    /// (the lazy-open decision). `began` is set once the run has begun, so the open
    /// writes the `began` record ahead of that event.
    Pending { open: TraceOpen, began: bool },
    /// This run's open writer, receiving one JSON line per event.
    Open(Box<dyn Write + Send>),
}

impl JsonlTraceSink {
    /// A sink with no run installed — the between-runs idle state.
    pub fn new() -> Self {
        Self {
            current: Mutex::new(TraceDest::Idle),
        }
    }

    /// Arm this run's file target: `open` is called **once**, on the first emitted event,
    /// to mint the writer (lazy open). A poisoned lock is recovered — dropping a stale
    /// destination is harmless.
    pub fn install(&self, open: TraceOpen) {
        *self.current.lock().unwrap_or_else(|p| p.into_inner()) =
            TraceDest::Pending { open, began: false };
    }

    /// Record that this run's body has begun. On an armed, unopened file the record waits
    /// for the lazy open and is written as the line before the first node; on an open file
    /// it is written now; an idle sink drops it. A poisoned lock drops it, as `emit` does.
    pub fn run_began(&self) {
        let Ok(mut dest) = self.current.lock() else {
            return;
        };
        match &mut *dest {
            TraceDest::Pending { began, .. } => *began = true,
            TraceDest::Open(writer) => write_jsonl_line(writer, RUN_BEGAN.to_owned()),
            TraceDest::Idle => {}
        }
    }

    /// Record that this run's body has returned, with its outcome and its wall time. Only
    /// an open file takes it: a run that traced nothing has no file, and nothing to settle.
    pub fn run_ended(&self, ok: bool, elapsed_ms: u64) {
        let Ok(mut dest) = self.current.lock() else {
            return;
        };
        if let TraceDest::Open(writer) = &mut *dest {
            write_jsonl_line(writer, render_run_ended(ok, elapsed_ms));
        }
    }

    /// Detach this run's destination (dropping any open writer, closing the handle), so
    /// later events drop until the next `install`. Called at run end via the seam's RAII
    /// guard.
    pub fn clear(&self) {
        *self.current.lock().unwrap_or_else(|p| p.into_inner()) = TraceDest::Idle;
    }
}

impl Default for JsonlTraceSink {
    fn default() -> Self {
        Self::new()
    }
}

impl TraceSink for JsonlTraceSink {
    fn emit(&self, ev: TraceEvent) {
        // Best-effort: a poisoned lock drops the event rather than faulting the run.
        let Ok(mut dest) = self.current.lock() else {
            return;
        };
        // Open lazily on the first event: mint the writer from the stored factory. A
        // failed create leaves `Idle`, so this event and every later one this run drop
        // (no retry storm) — an unwritable scratch dir is not a run failure.
        if matches!(&*dest, TraceDest::Pending { .. }) {
            let TraceDest::Pending { open, began } = std::mem::replace(&mut *dest, TraceDest::Idle)
            else {
                unreachable!("just matched Pending");
            };
            let Some(mut writer) = open() else {
                return;
            };
            if began {
                write_jsonl_line(&mut writer, RUN_BEGAN.to_owned());
            }
            *dest = TraceDest::Open(writer);
        }
        if let TraceDest::Open(writer) = &mut *dest {
            write_jsonl_line(writer, render_event(&ev));
        }
    }
}

/// Append one JSON line in a single write and flush it, so a killed run keeps the lines
/// it emitted; any write error is dropped (a broken file never faults a run).
fn write_jsonl_line(writer: &mut Box<dyn Write + Send>, mut line: String) {
    line.push('\n');
    let _ = writer.write_all(line.as_bytes());
    let _ = writer.flush();
}

/// The run's beginning record (see [`JsonlTraceSink`]'s run records).
const RUN_BEGAN: &str = "{\"ev\":\"began\"}";

/// Render the run's end record — its outcome (`ok` or `failed`) and wall time — as a
/// single-line JSON object, hand-rolled like [`render_event`].
fn render_run_ended(ok: bool, elapsed_ms: u64) -> String {
    let outcome = if ok { "ok" } else { "failed" };
    format!("{{\"ev\":\"ended\",\"outcome\":\"{outcome}\",\"elapsed_ms\":{elapsed_ms}}}")
}

/// Render one [`TraceEvent`] as a single-line JSON object (no trailing newline),
/// hand-rolled so the engine stays serializer-free (ADR-0059). Field order is fixed for
/// stable, greppable output; `label`/`detail` route through [`push_json_string`].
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
            // The fixed 19-byte civil stamp is pure ASCII; render it as a JSON string.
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
            push_out_size(&mut out, out_size);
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
    }
    out
}

/// The lowercase wire name of a [`NodeKind`] — the vendor-blind vocabulary the wire and
/// `trace.jsonl` share (ADR-0068 decision 2).
fn node_kind_str(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Workflow => "workflow",
        NodeKind::Agent => "agent",
        NodeKind::Cmd => "cmd",
        NodeKind::Tool => "tool",
        NodeKind::Sandbox => "sandbox",
        NodeKind::Worktree => "worktree",
        NodeKind::Guard => "guard",
        NodeKind::Parallel => "parallel",
        NodeKind::Repeat => "repeat",
        NodeKind::Sleep => "sleep",
        NodeKind::Fs => "fs",
        NodeKind::Lifecycle => "lifecycle",
    }
}

/// The lowercase wire name of a terminal [`NodeStatus`] (`Running` is the transient
/// pre-close status; rendered for match totality, never emitted at close).
fn node_status_str(status: NodeStatus) -> &'static str {
    match status {
        NodeStatus::Ok => "ok",
        NodeStatus::Failed => "failed",
        NodeStatus::Skipped => "skipped",
        NodeStatus::Killed => "killed",
        NodeStatus::Running => "running",
    }
}

/// Render an optional [`OutSize`] as `null` or its tagged object: `{"lines":N}`,
/// `{"bytes":N}`, or `{"diff":{"added":N,"removed":N}}`.
fn push_out_size(out: &mut String, size: &Option<OutSize>) {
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

/// Render an optional number as `null` or its decimal. An agent cost is bounded USD
/// (never NaN/Inf), so the default `f64` formatting is valid JSON.
fn push_opt(out: &mut String, v: Option<impl std::fmt::Display>) {
    match v {
        Some(n) => out.push_str(&n.to_string()),
        None => out.push_str("null"),
    }
}

/// The boundary decorator that stamps every line with a `yymmdd hh:mm:ss.sss`
/// timestamp (the card's log-timestamp feature).
///
/// It wraps an inner [`LogSink`] plus a [`LogClock`] and is the **single shared
/// site** both surfaces pass through: the wiring wraps the one sink it mints per
/// service *before* the `Arc` fans out to every consumer (command runner, worker
/// capture, trigger diagnostics, supervisor fault path, skill-prepare diagnostics),
/// so every `write_line` — on the headless [`StdioSink`] and the interactive
/// `ChannelLogSink` alike — is stamped exactly once, with no per-surface render
/// path and no change to the emit sites.
///
/// The stamp is read **per physical line, at emit**: a `write_line` decomposes its
/// bytes on every interior `\n` and, for each physical line, reads the clock once,
/// renders the fixed 19-byte stamp, prepends it at the head of that line's bytes, and
/// calls the inner sink once. So the clock read, the inner call, and the line-buffer
/// allocation are each **per physical line** (a single-line write does exactly one of
/// each, byte-identical to the pre-split path). The `[u8; 19]` stamp is allocation-free;
/// each physical line costs one additional line-buffer allocation, of the same order as
/// the line assembly already does (on the `[name]`-prefixed paths `assemble` allocates
/// one `Vec`, this then allocates one more). Two small allocations per physical line stay
/// well within the cheap bar. Best-effort is preserved: the clock read is infallible and
/// the inner sink keeps its drop-on-full / never-block behaviour.
///
/// Every record this sink emits **ends in `\n`**, even when the bytes it was handed did
/// not (a child's last line written with no newline, e.g. `printf '%s' x`). The
/// destinations under it — a run's `run.log`, the headless console, `daemon.log` — are
/// line-oriented byte transcripts, so an open last line would take the next record's
/// stamp onto its own line. The record sinks (the TUI ring's `ChannelLogSink`, the
/// broadcast wire, [`JsonSink`]) sit beside or above it, never under it: each keeps one
/// entry per physical line already, so they see the caller's bytes untouched, and so
/// does any `sh(…)` capture upstream.
pub struct StampingSink {
    clock: Arc<dyn LogClock>,
    inner: Arc<dyn LogSink>,
}

impl StampingSink {
    /// Wrap `inner` so each emitted line is prefixed with the civil-time stamp read
    /// from `clock`.
    pub fn new(clock: Arc<dyn LogClock>, inner: Arc<dyn LogSink>) -> Self {
        Self { clock, inner }
    }

    /// Prepending at the head keys the stamp to the line *start*, not its newline.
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
        // The universal capture-boundary guarantee: decompose `line` on every
        // interior `\n` and stamp **each physical line** separately, so the ring (and
        // the headless console) can never receive an embedded newline — whatever the
        // caller handed us. `split_inclusive` preserves each line's own terminator, so
        // a single-line write is byte-identical to the pre-split path. A final partial
        // line (no trailing `\n`) is still stamped, and `stamp_one` ends its record.
        if line.is_empty() {
            // `split_inclusive` yields nothing for an empty slice; preserve the prior
            // behaviour (one stamped empty record) so the change is a pure superset.
            self.stamp_one(stream, b"");
            return;
        }
        for chunk in line.split_inclusive(|&b| b == b'\n') {
            self.stamp_one(stream, chunk);
        }
    }
}

/// The tee's file half: the **current run's** writer, or none between runs. A
/// [`LogSink`] so the file branch can be composed under a [`StampingSink`] like any
/// other destination; the bytes it receives are written through verbatim.
struct RunFile(Mutex<Option<Box<dyn Write + Send>>>);

impl LogSink for RunFile {
    fn write_line(&self, _stream: LogStream, line: &[u8]) {
        // The stream distinction is not recorded: a run's `.log` is the interleaved
        // transcript both surfaces show. Best-effort — a poisoned lock or a
        // write/flush error drops the line, never faulting a run. Flushed per line so
        // a run's transcript is on disk the moment it is emitted (a run may be killed).
        if let Ok(mut guard) = self.0.lock() {
            if let Some(writer) = guard.as_mut() {
                let _ = writer.write_all(line);
                let _ = writer.flush();
            }
        }
    }
}

/// A per-service tee that fans every line to the service's `primary` sink **and**,
/// when one is installed, to the **current run's** file (ADR-0050 §4, as amended).
///
/// The sink minted at wiring is per *service*, but the file log is per *run*: so the
/// tee **is** the service's sink and its file handle is **re-pointed each run** at the
/// exact seam that mints the per-run scratch dir — [`install`](Self::install) opens the
/// run's `run.log`, [`clear`](Self::clear) closes it at run end. Because services
/// run serially, the interior-mutable "current file" has a clean single-writer
/// lifetime.
///
/// The two branches want **different framing**, so the stamp lives *inside* the file
/// half rather than above the fan-out point: the `primary` (the TUI's `ChannelLogSink`,
/// the only live run surface since ADR-0024 removed headless) receives the line
/// **byte-for-byte** — it renders its own time
/// stamp from the structured `StampTime` it attaches, so a shared outer [`StampingSink`]
/// would double-stamp it — while the file branch passes through its own `StampingSink`,
/// so a `.log` line carries the `yymmdd hh:mm:ss.sss` prefix ADR-0050 promised, split
/// per physical line.
///
/// The `File` itself is created by the dir-minting seam (system's `ServiceRunner`,
/// forge's attempt — which own `std::fs`) and installed through [`RunFileLog`]; this
/// decorator only takes a `Box<dyn Write + Send>`, keeping the engine free of
/// `std::fs::File`. Best-effort throughout: a write/flush error is ignored (a broken
/// file never faults a run), and a poisoned lock drops the line rather than panicking —
/// the same contract every other sink honours.
pub struct RunFileTee {
    primary: Arc<dyn LogSink>,
    file: Arc<RunFile>,
    /// The file branch's stamping decorator over `file` — the only owner of the
    /// `yymmdd hh:mm:ss.sss` prefix on this path. Held as an `Arc<dyn LogSink>` so it
    /// can be handed out by [`file_sink`](Self::file_sink) as a standalone file-only
    /// sink onto *this* run's `run.log`.
    stamped_file: Arc<dyn LogSink>,
}

impl RunFileTee {
    /// Wrap `primary` (the service's real destination) with a tee whose per-run file
    /// starts empty — installed per run by [`install`](Self::install) — and whose file
    /// branch stamps each line against `clock`. Argument order mirrors
    /// [`StampingSink::new`].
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

    /// A file-only handle onto **this run's** stamped `run.log`: the tee's own file
    /// branch, shared, that writes to the same `RunFile` but **never** touches
    /// `primary` (stdout/journald). The composition root hands this to the verbatim
    /// child-output paths under a daemon so the agent firehose lands only in `run.log`
    /// (ADR-0059) while afkd's own records keep riding the tee to the journal. Because
    /// it is the very same `stamped_file`/`RunFile` the tee writes, record and child
    /// lines still interleave byte-for-byte into the one `run.log`.
    pub fn file_sink(&self) -> Arc<dyn LogSink> {
        Arc::clone(&self.stamped_file)
    }

    /// Point the tee at this run's file `writer`, so every subsequent line is also
    /// written to it until [`clear`](Self::clear). A poisoned lock is recovered
    /// (best-effort), since dropping a stale writer is harmless.
    pub fn install(&self, writer: Box<dyn Write + Send>) {
        *self.file.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(writer);
    }

    /// Drop the current run's file writer (closing the handle), so lines fan only to
    /// the primary sink again. Called at run end via the seam's RAII guard.
    pub fn clear(&self) {
        *self.file.0.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

impl LogSink for RunFileTee {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        // Always the primary destination first (the TUI ring), byte-for-byte: the tee
        // is transparent on that branch.
        self.primary.write_line(stream, line);
        // Then the stamped copy for this run's file, if one is installed. Between runs
        // no file is installed and the stamped half renders one line buffer that
        // `RunFile` drops — cheap, and the idle state emits almost nothing. Only this
        // copy has an unterminated last line ended (`StampingSink`): the primary stores
        // one entry per physical line, so a missing `\n` cannot merge two of its records.
        self.stamped_file.write_line(stream, line);
    }

    fn write_line_tagged(&self, stream: LogStream, line: &[u8], node: Option<u64>) {
        // The one decorator above a minting sink on the interactive child path (ADR-0068):
        // carry the node tag through to the `primary` (the TUI's `ChannelLogSink`, which
        // mints a tagged ring line), while the file copy stays node-blind — `run.log` is a
        // flat transcript that records no node.
        self.primary.write_line_tagged(stream, line, node);
        self.stamped_file.write_line(stream, line);
    }
}

/// The per-run transcript afkd writes inside each run's directory (ADR-0050 §3, as
/// amended): a fixed name, since the dir already carries the timestamp, kind/id, and
/// attempt. Reserved — no agent artifact may claim it.
pub const RUN_LOG_FILE: &str = "run.log";

/// The per-run trace transcript afkd writes beside [`RUN_LOG_FILE`] inside each run's
/// directory (ADR-0068): one JSON line per trace event, a fixed name since the dir already
/// carries the timestamp/kind/id. Reserved — no agent artifact may claim it.
pub const TRACE_FILE: &str = "trace.jsonl";

/// A per-run file guard (ADR-0050 §3/§4, ADR-0068): [`open`](Self::open) installs the
/// run's [`RUN_LOG_FILE`] into the per-service tee and arms its [`TRACE_FILE`] on the
/// per-service trace sink; [`Drop`] clears both, so the handles are closed at run end even
/// on a fault. Each leg is a no-op when its sink is unwired (the `validate`/`doctor`
/// build, which never runs) or the file cannot be created (best-effort — a run is never
/// faulted by a missing transcript).
///
/// The files themselves are created by the dir-minting seam (system's `ServiceRunner`,
/// forge's attempt), which owns `std::fs` and hands in an opener; this guard only receives
/// writers, keeping the engine free of `std::fs`.
pub struct RunFileLog<'a> {
    tee: Option<&'a RunFileTee>,
    trace: Option<&'a JsonlTraceSink>,
}

impl<'a> RunFileLog<'a> {
    /// Install this run's `run.log` into `tee` and arm its `trace.jsonl` on `trace`, for
    /// whichever sinks are wired. `create` maps a file name inside the run dir to its
    /// writer. `run.log` opens eagerly; the trace file is opened **lazily** by the sink on
    /// the first emitted node, so a run that opens no node leaves no empty `trace.jsonl`.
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

/// Where a run's captured child output goes plus the rendered service prefix to
/// stamp on each line (ADR-0027). Carried **per-run** to a worker so its
/// stdout/stderr lines land in the service's scrollback, byte-aligned with the
/// `run_cmd` path: the worker streams each child line through `sink` after framing it
/// with `prefix` (the very bytes the `run_cmd` path uses), so the two share one ring.
///
/// It is exactly the per-service `{sink, prefix}` pair, so it also serves as the
/// per-service **narration** carrier: the interpreter (via `RunContext::narration`)
/// and the worktree adapter frame their tagged `[ RUN ]`/`[ OK  ]`/… lines through
/// [`CapturedOutput::emit`] onto this same sink, so a service's narration shares the
/// one ring with its child output. The name reads child-output-centric for
/// historical reasons; it is reused rather than introducing a parallel `{sink,
/// prefix}` type, to avoid churn across worker/service/app.
///
/// `Some` only in the interactive front-end for the child-output role (the wiring
/// mints the capturing sink); `None` headless, where the worker behaves exactly as
/// before this seam — it never touches a sink and the console stays byte-for-byte
/// unchanged. The narration role carries it in **both** modes (the per-service
/// stamped sink reaches the console headless), so narration appears on both surfaces.
#[derive(Clone)]
pub struct CapturedOutput {
    /// The destination for the run's captured stdout/stderr lines (the same `Arc` the
    /// `run_cmd` path writes to, so all of a service's output shares one ring).
    pub sink: Arc<dyn LogSink>,
    /// The rendered `[name]` prefix bytes stamped ahead of each captured line, so a
    /// worker's lines align with the `run_cmd` lines in the shared per-service ring.
    pub prefix: Arc<[u8]>,
    /// The trace node these captured lines belong to (ADR-0068), stamped through
    /// [`write_line_tagged`](LogSink::write_line_tagged) so an attached observer can scope
    /// the body under the emitting node. `None` for the per-service narration carrier (a
    /// container/narration line carries no leaf node); the `run_agent` worker capture is
    /// tagged with its agent node where it is cloned onto the task (via
    /// [`with_node`](Self::with_node)).
    pub node: Option<u64>,
}

impl CapturedOutput {
    /// A copy of this capture tagged with trace `node` (ADR-0068): the interpreter clones
    /// the per-service capture onto a `run_agent` task carrying the agent's own node, so the
    /// streamed agent output is scoped under that node. `..self.clone()` keeps `sink`/`prefix`.
    pub fn with_node(&self, node: Option<u64>) -> Self {
        Self {
            node,
            ..self.clone()
        }
    }

    /// Frame `text` with the service `prefix` and emit it on `stream` through `sink` —
    /// the **one** framing site the engine uses for tagged narration, byte-identical to
    /// `system`'s `prefix::assemble` (`prefix ++ text`). `text` is decomposed on every
    /// interior `\n` and emitted as **one line per physical line**, each wearing the full
    /// `[name]` prefix; a single-line `text` is one line. A trailing newline is appended
    /// when the final physical line lacks one, so a narration line and a child line are
    /// indistinguishable in how they wear the `[name]` prefix. Best-effort, like every
    /// other sink write — it never blocks or panics.
    pub fn emit(&self, stream: LogStream, text: &str) {
        // Decompose `text` on interior `\n` and frame **each physical line** with the
        // service `prefix` (mirroring the child drain), so a multi-line narration line
        // does not leave bare, prefix-less interior lines after the capture-boundary
        // split — every physical line wears the full `[name]` prefix. A single-line
        // `text` yields one chunk, byte-identical to the pre-split framing.
        // `split_inclusive` yields nothing for an empty `text`; preserve the prior
        // behaviour (one terminated, prefix-only line) so the change is a pure superset.
        if text.is_empty() {
            self.frame_one(stream, "", true);
            return;
        }
        let mut chunks = text.split_inclusive('\n').peekable();
        while let Some(chunk) = chunks.next() {
            // Supply the trailing newline only on the final chunk when it lacks one,
            // exactly as the pre-split single-line path did.
            self.frame_one(stream, chunk, chunks.peek().is_none());
        }
    }

    /// Frame one physical `chunk` as `prefix ++ chunk` and emit it on `stream`,
    /// appending a trailing `\n` when this is the `last` chunk and it lacks one — so a
    /// narration line is always terminated, indistinguishable from a child line.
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
    /// A placeholder for the `sink` (an `Arc<dyn LogSink>`, which is not `Debug`),
    /// the same hand-impl `RunContext` uses — it lets `WorkerTask` keep its derived
    /// `Debug`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<captured-output>")
    }
}

impl PartialEq for CapturedOutput {
    /// Compare by sink **identity** (`Arc::ptr_eq`) plus prefix bytes. This exists
    /// **only** to keep the `WorkerTask` derive and the test double compilable — no
    /// production path equates two tasks by `log_capture`, so the ptr-eq is a
    /// structural compile-time convenience, not a value compare.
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

    /// The narration a forge trigger emits for a **hostile** work item, as the raw bytes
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
        let rows: &[(&str, bool, Lines, Lines)] = &[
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

    use crate::trace::{TraceHandle, TraceNode};
    use std::sync::atomic::AtomicUsize;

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

    /// The factory is called only for the first node, so a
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
        idle.run_began();
        idle.run_ended(true, 1);

        let sink = JsonlTraceSink::new();
        let buf = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        sink.install(counting_factory(&buf, &calls));
        sink.run_began();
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

        sink.run_began();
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
        assert_eq!(lines[0], "{\"ev\":\"began\"}");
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
        sink.run_began();
        sink.run_ended(false, 7);

        let written = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 3, "{written}");
        assert_eq!(lines[1], "{\"ev\":\"began\"}");
        assert_eq!(
            lines[2],
            "{\"ev\":\"ended\",\"outcome\":\"failed\",\"elapsed_ms\":7}"
        );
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
        handle.opened(None, NodeKind::Cmd, "after".into(), String::new());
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
        handle.opened(None, NodeKind::Cmd, "x".into(), String::new());
        assert!(
            !run_dir.join(TRACE_FILE).exists(),
            "no trace sink wired — nothing armed"
        );

        drop(RunFileLog::open(None, None, |_| {
            panic!("nothing is wired, so nothing opens")
        }));
    }
}
