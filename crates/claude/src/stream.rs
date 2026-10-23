//!
//! Under `stream-json` the CLI emits one JSON object per line — assistant turns,
//! tool calls, tool results, `system` housekeeping, and the terminal `result`
//! envelope — instead of the single buffered envelope `--output-format json`
//! produces. This module is the vendor-specific, **pure** half of streaming those
//! events into the readable log:
//!
//! - [`decode_event`] renders one event line to zero, one, or many human-readable
//!   lines through a typed [`Frame`] model. Recognized noise frames (`system`,
//!   `result`, `rate_limit_event`, `thinking`) render **nothing**; a genuinely
//!   unparseable line survives as raw text; everything else decodes to terse lines.
//! - [`result_envelope`] locates the terminal `{"type":"result"}` line in the JSONL
//!   stdout so the unchanged [`crate::worker::classify`] keeps its single-envelope
//!   contract — even though that line no longer prints.
//! - [`StreamState`] is the one **stateful** part: alongside the very same rendered
//!   lines, it pairs each `tool_use` with its `tool_result` **by id** and emits the
//!   trace events (ADR-0068) a run tree reconstructs the agent's tool subtree from. It
//!   stays pure and sink-free — the drain owns the sink, clock, and id allocator.
//!
//! [`decode_event`]/[`result_envelope`] are total functions over `&str` and
//! [`StreamState`] is pure state over hand-built stamps; all are unit-tested with no
//! sink and no process. The effectful drain that calls them lives in [`crate::worker`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceNode};

/// One `stream-json` envelope. Internally tagged on `type`; the `#[serde(other)]`
/// `Unknown` arm swallows a future frame type instead of dumping it. The noise
/// frames (`System`/`Result`/`RateLimitEvent`) are empty **struct** variants, not
/// unit variants: an internally-tagged map with extra fields (`subtype`, …) fails
/// to deserialize into a unit variant, but a struct variant ignores them cleanly.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Frame {
    Assistant {
        message: Message,
        /// The id of the `Task` tool call whose sub-agent produced this frame, or
        /// `None` for the top-level agent's own turns. It is the sub-agent nesting
        /// edge: a `Task`'s child tool calls carry its `tool_use.id` here so the
        /// correlator parents them under the `Task` node, not the agent (§2). Read
        /// only by [`StreamState::correlate`]; the renderer ignores it.
        #[serde(default)]
        parent_tool_use_id: Option<String>,
    },
    User {
        message: Message,
        #[serde(default)]
        parent_tool_use_id: Option<String>,
    },
    System {},
    Result {},
    RateLimitEvent {},
    #[serde(other)]
    Unknown,
}

/// The `message` payload of an `assistant`/`user` frame: a list of content blocks.
#[derive(Deserialize)]
struct Message {
    #[serde(default)]
    content: Vec<Block>,
}

/// One content block inside a `message`. Self-describing on its own `type`, so it
/// renders identically under `assistant` or `user`. `thinking`/`redacted_thinking`
/// and any `Unknown` block render nothing.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        text: String,
    },
    Thinking {},
    RedactedThinking {},
    ToolUse {
        /// The tool call's id — **the join key** the matching `tool_result` carries
        /// back as `tool_use_id`, and the key a child frame's `parent_tool_use_id`
        /// points at. Additive: the renderer never reads it.
        #[serde(default)]
        id: String,
        name: String,
        #[serde(default)]
        input: Value,
    },
    ToolResult {
        /// The id of the `tool_use` this result closes (the other half of the join).
        #[serde(default)]
        tool_use_id: String,
        /// Whether the tool call faulted — the per-call status (`Failed` vs `Ok`).
        #[serde(default)]
        is_error: bool,
        content: ToolResultContent,
    },
    #[serde(other)]
    Unknown,
}

/// A `tool_result`'s `content`: either a bare string, or an array of blocks whose
/// `text` fields are concatenated (non-text pieces contribute nothing).
#[derive(Deserialize)]
#[serde(untagged)]
enum ToolResultContent {
    Text(String),
    Blocks(Vec<ContentPiece>),
}

/// One block of an array-shaped `tool_result` content; only its `text` is read.
#[derive(Deserialize)]
struct ContentPiece {
    #[serde(default)]
    text: Option<String>,
}

/// Render one `stream-json` event `line` to zero, one, or many readable lines.
///
/// An `assistant`/`user` frame walks **all** of `message.content`, projecting each
/// block through [`render_block`]. Noise frames (`system`, `result`,
/// `rate_limit_event`, unknown types, and `thinking`/`redacted_thinking` blocks)
/// render **nothing** — they are provably empty and only burn the TUI ring
/// (ADR-0035 amendment). Only a line that does not parse as JSON survives raw, as a
/// genuine "we have no idea what this is" case. Returned strings carry no trailing
/// newline; the drain frames each physical line itself.
pub(crate) fn decode_event(line: &str) -> Vec<String> {
    let trimmed = line.trim_end_matches(['\n', '\r']);
    match serde_json::from_str::<Frame>(trimmed) {
        Ok(frame) => render_frame(&frame),
        // Unparseable (not JSON): keep the line raw so the event is never lost.
        Err(_) => vec![trimmed.to_string()],
    }
}

/// Render one parsed [`Frame`] to its readable lines — the pure projection half,
/// shared by the stateless [`decode_event`] and the stateful [`StreamState::feed`] so
/// both walk the frame identically off a single parse. An `assistant`/`user` frame
/// walks all of `message.content`; every other frame renders nothing.
fn render_frame(frame: &Frame) -> Vec<String> {
    match frame {
        Frame::Assistant { message, .. } | Frame::User { message, .. } => {
            message.content.iter().filter_map(render_block).collect()
        }
        _ => Vec::new(),
    }
}

/// Render one content block, or `None` for a block that should stay silent.
fn render_block(block: &Block) -> Option<String> {
    match block {
        Block::Text { text } => Some(text.clone()),
        Block::ToolUse { name, input, .. } => {
            Some(format!("tool: {name}({})", tool_arg(name, input)))
        }
        Block::ToolResult { content, .. } => {
            Some(format!("tool result: {}", flatten_result(content)))
        }
        Block::Thinking {} | Block::RedactedThinking {} | Block::Unknown => None,
    }
}

/// Project a `tool_use` argument **per tool**, not per field: each known tool reads
/// its own most-informative input key. An unrecognized tool — or a known one whose
/// key is absent — falls through to [`default_arg`], which always yields a string,
/// so the render is always a line and never a JSON dump.
fn tool_arg(name: &str, input: &Value) -> String {
    let str_field = |key: &str| input.get(key).and_then(Value::as_str);
    match name {
        "Bash" => str_field("command").map(ToString::to_string),
        "Read" | "Write" | "Edit" | "NotebookEdit" => {
            str_field("file_path").map(ToString::to_string)
        }
        "Grep" => str_field("pattern").map(|pattern| match str_field("path") {
            Some(path) => format!("{pattern} {path}"),
            None => pattern.to_string(),
        }),
        "Glob" => str_field("pattern").map(ToString::to_string),
        "Task" => str_field("description").map(ToString::to_string),
        "WebFetch" => str_field("url").map(ToString::to_string),
        "WebSearch" => str_field("query").map(ToString::to_string),
        "TodoWrite" => {
            let count = input
                .get("todos")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Some(format!("{count} items"))
        }
        _ => None,
    }
    .unwrap_or_else(|| default_arg(input))
}

/// The fallback tool argument: the first string-valued entry of `input`, or a
/// literal `…` when there is none. Never a dump.
fn default_arg(input: &Value) -> String {
    input
        .as_object()
        .and_then(|obj| obj.values().find_map(Value::as_str))
        .map_or_else(|| "…".to_string(), ToString::to_string)
}

/// Flatten a `tool_result` content into its rendered text: the string itself, or
/// the `text` of each array piece concatenated.
fn flatten_result(content: &ToolResultContent) -> String {
    match content {
        ToolResultContent::Text(text) => text.clone(),
        ToolResultContent::Blocks(pieces) => {
            pieces.iter().filter_map(|p| p.text.as_deref()).collect()
        }
    }
}

/// A stateful, pure correlator over a `stream-json` stream: alongside each line's
/// rendered lines (unchanged from [`decode_event`]), it pairs every `tool_use` with
/// its `tool_result` **by id** and emits the [`TraceEvent`]s an attached run tree
/// (ADR-0068) reconstructs the agent's tool subtree from.
///
/// It stays **pure and sink-free** — no I/O, no process, no clock of its own — so it
/// unit-tests with a hand-built [`StampTime`] and a fresh id allocator (ADR-0035 is
/// otherwise stateless; this is the one place pairing needs state across lines). The
/// effectful drain in [`crate::worker`] owns the sink, the clock, and the shared id
/// allocator; it feeds lines in and forwards the emitted events.
///
/// **Vendor-blindness (ADR-0006 §3/§5).** All the projection knowledge lives here: the
/// `id`/`tool_use_id`/`is_error`/`parent_tool_use_id` fields, which `input` key names a
/// tool's `OUT`, and the per-tool line/diff shape. The engine's [`TraceEvent`] carries
/// only plain enums and strings.
pub(crate) struct StreamState {
    /// The agent's own node — the default parent for a tool call, and the fallback when
    /// a child frame names a `parent_tool_use_id` this stream never opened.
    parent: Option<u64>,
    /// The **service's shared** id allocator, cloned from the run's `TraceHandle`, so a
    /// tool node's id is drawn from the same sequence the interpreter's own nodes are —
    /// otherwise ids would collide and break the client fold (ADR-0068 decision 3).
    ids: Arc<AtomicU64>,
    /// `tool_use.id` → node id, retained across the whole stream so a later child frame's
    /// `parent_tool_use_id` resolves to the `Task` node even after it closed.
    node_of: HashMap<String, u64>,
    /// `tool_use.id` → the pending close facts, removed when the matching result arrives.
    /// A call with no result stays here (leaving the node open — §7).
    open: HashMap<String, Pending>,
}

/// The facts a `tool_use` carries until its `tool_result` closes it: the node to close,
/// when it opened (for the elapsed span), and how to size its output.
struct Pending {
    node_id: u64,
    started_at: StampTime,
    out: PendingOut,
}

/// How a pending tool call's `OUT` will be measured at close. `Edit`/`Write` size from
/// the **call's** input (the strings are there at open); `Bash`/`Read` size from the
/// **result** body's line count; any other tool reports no output of its own.
enum PendingOut {
    /// An edit's line delta, computed at open from the tool's input strings.
    Diff { added: u64, removed: u64 },
    /// The result body's line count, computed at close.
    ResultLines,
    /// No output size to report.
    None,
}

impl StreamState {
    /// A fresh correlator whose tool nodes parent onto `parent` (the agent's node) and
    /// draw ids from `ids` (the service's shared allocator, cloned from the handle).
    pub(crate) fn new(parent: Option<u64>, ids: Arc<AtomicU64>) -> Self {
        Self {
            parent,
            ids,
            node_of: HashMap::new(),
            open: HashMap::new(),
        }
    }

    /// Feed one `stream-json` `line`, stamped `now`, and return both halves: the same
    /// rendered lines [`decode_event`] would yield (byte-identical), and the trace events
    /// this line correlated. A line that does not parse mirrors `decode_event`'s raw-line
    /// fallback and correlates nothing.
    pub(crate) fn feed(&mut self, line: &str, now: StampTime) -> (Vec<String>, Vec<TraceEvent>) {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        match serde_json::from_str::<Frame>(trimmed) {
            Ok(frame) => (render_frame(&frame), self.correlate(&frame, now)),
            Err(_) => (vec![trimmed.to_string()], Vec::new()),
        }
    }

    /// Walk a frame's blocks, opening a node per `tool_use` and closing the matching one
    /// per `tool_result`. A `tool_use` draws an id, records its pending close, and emits
    /// an [`TraceEvent::Opened`] parented to the frame's `parent_tool_use_id` node (a
    /// `Task` sub-agent's calls nest under it — §6) or the agent otherwise. A
    /// `tool_result` removes its pending entry and emits an [`TraceEvent::Closed`]; an
    /// unknown `tool_use_id` is ignored.
    fn correlate(&mut self, frame: &Frame, now: StampTime) -> Vec<TraceEvent> {
        let (message, parent_tool_use_id) = match frame {
            Frame::Assistant {
                message,
                parent_tool_use_id,
            }
            | Frame::User {
                message,
                parent_tool_use_id,
            } => (message, parent_tool_use_id),
            _ => return Vec::new(),
        };
        let mut events = Vec::new();
        for block in &message.content {
            match block {
                Block::ToolUse { id, name, input } => {
                    let node_id = self.ids.fetch_add(1, Ordering::Relaxed);
                    // Parent onto the `Task` node this frame descends from (its
                    // `parent_tool_use_id`), falling back to the agent's own node when
                    // there is none or it was never opened here.
                    let parent = parent_tool_use_id
                        .as_deref()
                        .and_then(|pid| self.node_of.get(pid).copied())
                        .or(self.parent);
                    self.node_of.insert(id.clone(), node_id);
                    self.open.insert(
                        id.clone(),
                        Pending {
                            node_id,
                            started_at: now,
                            out: pending_out(name, input),
                        },
                    );
                    events.push(TraceEvent::Opened {
                        node: TraceNode {
                            id: node_id,
                            parent,
                            kind: NodeKind::Tool,
                            label: name.clone(),
                            detail: tool_arg(name, input),
                        },
                        at: now,
                    });
                }
                Block::ToolResult {
                    tool_use_id,
                    is_error,
                    content,
                } => {
                    // Pair by id, not by arrival order: an interleaved B-open/B-close
                    // between A-open and A-close closes exactly B's node (§5).
                    if let Some(pending) = self.open.remove(tool_use_id) {
                        let out = match pending.out {
                            PendingOut::Diff { added, removed } => {
                                Some(OutSize::Diff { added, removed })
                            }
                            PendingOut::ResultLines => Some(OutSize::Lines(
                                flatten_result(content).lines().count() as u64,
                            )),
                            PendingOut::None => None,
                        };
                        let status = if *is_error {
                            NodeStatus::Failed
                        } else {
                            NodeStatus::Ok
                        };
                        events.push(TraceEvent::Closed {
                            id: pending.node_id,
                            status,
                            elapsed_ms: now.millis_since(pending.started_at),
                            out,
                            cost: None,
                            turns: None,
                            tokens: None,
                        });
                    }
                }
                _ => {}
            }
        }
        events
    }
}

/// How a tool call's `OUT` will be sized at close, decided from its name + input at
/// open. `Edit`/`Write` carry their strings in the call input, so the diff is known
/// now; `Bash`/`Read` size from their result body; any other tool has no output size.
fn pending_out(name: &str, input: &Value) -> PendingOut {
    let str_field = |key: &str| input.get(key).and_then(Value::as_str);
    match name {
        "Edit" => PendingOut::Diff {
            added: line_count(str_field("new_string")),
            removed: line_count(str_field("old_string")),
        },
        "Write" => PendingOut::Diff {
            added: line_count(str_field("content")),
            removed: 0,
        },
        "Bash" | "Read" => PendingOut::ResultLines,
        _ => PendingOut::None,
    }
}

/// The line count of an optional string field (`None` ⇒ `0`), by `str::lines`.
fn line_count(field: Option<&str>) -> u64 {
    field.map_or(0, |s| s.lines().count() as u64)
}

/// Locate the terminal `{"type":"result"}` envelope in a `stream-json` `stdout`:
/// the **last** line that parses as JSON with `type == "result"`, returned for the
/// unchanged [`crate::worker::classify`] to read. `None` when the stream produced
/// no result line (a run that never finished), which the caller maps to the same
/// empty-input arm `classify` already treats as `NoReply`. The result line no
/// longer prints to the log (ADR-0035 amendment), but the raw bytes it is scanned
/// from are still accumulated, so this keeps working unchanged.
pub(crate) fn result_envelope(stdout: &str) -> Option<&str> {
    stdout.lines().rev().find(|line| is_result_line(line))
}

/// Whether one `stream-json` line is a `{"type":"result"}` envelope — the same test
/// [`result_envelope`] scans a whole stream with, factored out so the **live** drain
/// can apply it per line as the bytes arrive.
///
/// A result marks the end of a *turn*, not necessarily of the run: under a streamed
/// prompt ([`PromptDelivery::Streamed`](crate::args::PromptDelivery)) the CLI emits
/// one and then waits for more input, so this is the signal that the agent has gone
/// quiet and can be either spoken to again or released by closing its stdin.
pub(crate) fn is_result_line(line: &str) -> bool {
    // The byte prefilter is not a micro-optimisation: without it this parses a full
    // JSON DOM for *every* line of the live stream, and the lines it costs most on are
    // the big ones — a `tool_result` carrying a whole file read. A result envelope
    // always spells this key, so a line lacking it cannot be one, and the parse below
    // then runs about once per turn instead of once per event.
    if !line.contains(RESULT_TYPE_KEY) {
        return false;
    }
    serde_json::from_str::<Value>(line.trim())
        .ok()
        .and_then(|v| v.get("type").and_then(Value::as_str).map(|t| t == "result"))
        .unwrap_or(false)
}

/// The `"type":"result"` needle [`is_result_line`] prefilters on. Serialized JSON from
/// the CLI carries no space around the colon; a line that somehow did would fail the
/// prefilter and be treated as a non-result, which costs a turn boundary, never
/// correctness of the run's outcome (that is read from the accumulated bytes by
/// [`result_envelope`], which does not prefilter).
const RESULT_TYPE_KEY: &str = "\"type\":\"result\"";

/// How many background tasks the run had started and not yet seen end at its **last**
/// `{"type":"result"}` line — the work claude kills the moment a headless run writes its
/// final result. `0` when the stream has no result line (that run is already a
/// `NoReply`, whose reason is the more useful one).
///
/// Keyed off the SDK's task message pair — `system/task_started` opens a task,
/// `system/task_notification` closes it — and not the `background_tasks_changed`
/// snapshot. Probed against claude 2.1.280: a backgrounded Bash call is started before
/// the only result and notified (`stopped`, killed) after it, so it counts; a Monitor
/// holds the session open and is notified between the first and a second result, so
/// the last result sees nothing pending; a foreground command emits neither event.
/// Under a streamed prompt (one result per turn) the same last-result rule applies.
/// Any other `task_*` subtype (`task_updated`, `task_progress`) is ignored.
pub(crate) fn pending_background_tasks(stdout: &str) -> usize {
    let mut pending = std::collections::BTreeSet::new();
    let mut at_last_result = 0;
    for line in stdout.lines() {
        if is_result_line(line) {
            at_last_result = pending.len();
            continue;
        }
        // Prefilter as `is_result_line` does: a big `tool_result` line is never parsed.
        if !line.contains(TASK_SUBTYPE_KEY) {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("system") {
            continue;
        }
        let Some(id) = value.get("task_id").and_then(Value::as_str) else {
            continue;
        };
        match value.get("subtype").and_then(Value::as_str) {
            Some("task_started") => {
                pending.insert(id.to_owned());
            }
            Some("task_notification") => {
                pending.remove(id);
            }
            _ => {}
        }
    }
    at_last_result
}

/// The `"subtype":"task_` needle [`pending_background_tasks`] prefilters on, so the scan
/// costs one parse per task event rather than one per `tool_result` line. Same
/// no-space serialization assumption as [`RESULT_TYPE_KEY`].
const TASK_SUBTYPE_KEY: &str = "\"subtype\":\"task_";

/// Encode one user message in the CLI's `stream-json` **input** framing: a single
/// self-delimiting JSON line the CLI reads off stdin as a turn of conversation.
///
/// Built through `serde_json` rather than by formatting a template, so a message
/// carrying quotes, newlines or non-ASCII (an issue comment is arbitrary human text)
/// is escaped rather than corrupting the frame. The trailing newline is part of the
/// value: the CLI reads line-delimited JSON, so a frame without it is never seen.
pub(crate) fn user_message(text: &str) -> String {
    let frame = serde_json::json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{"type": "text", "text": text}],
        },
    });
    format!("{frame}\n")
}

/// The `stream-json` lines claude 2.1.280 printed in the background-task probes, reduced to their `system`/`result` frames. Shared by the
/// [`pending_background_tasks`] unit test and the worker's stub test, so both read the
/// *same* stream. No line carries a single quote: the worker test prints them through
/// a shell `printf '%s\n' '…'`.
#[cfg(test)]
pub(crate) mod task_fixtures {
    /// The background-task snapshot as a backgrounded Bash call starts.
    pub(crate) const BG_CHANGED_ON: &str = r#"{"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"bs1qkxfxo","task_type":"local_bash","description":"sleep 20; echo done > marker.txt"}]}"#;
    /// The backgrounded Bash call opening its task.
    pub(crate) const BG_STARTED: &str = r#"{"type":"system","subtype":"task_started","task_id":"bs1qkxfxo","tool_use_id":"toolu_014h","description":"sleep 20; echo done > marker.txt","is_backgrounded":true,"task_type":"local_bash"}"#;
    /// The snapshot emptied after the final result, as claude tears the task down.
    pub(crate) const BG_CHANGED_OFF: &str =
        r#"{"type":"system","subtype":"background_tasks_changed","tasks":[]}"#;
    /// The task patched to `killed` — a `task_*` subtype the scan ignores.
    pub(crate) const BG_KILLED: &str = r#"{"type":"system","subtype":"task_updated","task_id":"bs1qkxfxo","patch":{"status":"killed"}}"#;
    /// The killed task's closing notification, after the result that ended the run.
    pub(crate) const BG_STOPPED: &str = r#"{"type":"system","subtype":"task_notification","task_id":"bs1qkxfxo","tool_use_id":"toolu_014h","status":"stopped"}"#;
    /// A Monitor opening its task.
    pub(crate) const MON_STARTED: &str = r#"{"type":"system","subtype":"task_started","task_id":"bmon1","tool_use_id":"toolu_02mo","description":"watch the build log","task_type":"monitor"}"#;
    /// The Monitor's watched command ending, between the first and second results.
    pub(crate) const MON_DONE: &str = r#"{"type":"system","subtype":"task_notification","task_id":"bmon1","tool_use_id":"toolu_02mo","status":"completed"}"#;
    /// The first turn's success result.
    pub(crate) const RESULT_1: &str = r#"{"type":"result","subtype":"success","is_error":false,"terminal_reason":"completed","num_turns":2}"#;
    /// The second turn's success result (the Monitor run's last).
    pub(crate) const RESULT_2: &str = r#"{"type":"result","subtype":"success","is_error":false,"terminal_reason":"completed","num_turns":3}"#;

    /// Join fixture lines into one JSONL stdout.
    pub(crate) fn jsonl(lines: &[&str]) -> String {
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_frame_renders_its_lines() {
        // Parity: `decode_event` and the rendered half of `StreamState::feed` are the two
        // surfaces that render one stream line, so every row is asserted through both.
        let cases: Vec<(&str, Vec<&str>)> = vec![
            (
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"X"}]}}"#,
                vec!["X"],
            ),
            // Each known tool renders its most informative input, not its first string.
            (
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo check"}}]}}"#,
                vec!["tool: Bash(cargo check)"],
            ),
            (
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"p"}}]}}"#,
                vec!["tool: Read(p)"],
            ),
            (
                r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"exit 0"}]}}"#,
                vec!["tool result: exit 0"],
            ),
            // An array-shaped `tool_result` (as `Read`/`Grep` return) renders its text.
            (
                r#"{"type":"user","message":{"content":[{"type":"tool_result","content":[{"type":"text","text":"line one"}]}]}}"#,
                vec!["tool result: line one"],
            ),
            // The noise frames render nothing, with real extra fields so the
            // empty-struct-variant contract holds. The result envelope is summarised by
            // the engine's `[OK] run_agent: …` line instead (reversing ADR-0035).
            (
                r#"{"type":"system","subtype":"thinking_tokens","tokens":42}"#,
                vec![],
            ),
            (
                r#"{"type":"result","subtype":"success","is_error":false,"num_turns":3}"#,
                vec![],
            ),
            (r#"{"type":"rate_limit_event","retry_after":30}"#, vec![]),
            // The 23-per-run leak: an empty `thinking` plus a base64 `signature`.
            (
                r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"","signature":"AAAABBBB"}]}}"#,
                vec![],
            ),
            // Multi-block turns render their text and tool lines, never JSON.
            (
                r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"","signature":"S"},{"type":"text","text":"hello"}]}}"#,
                vec!["hello"],
            ),
            (
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"running"},{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}"#,
                vec!["running", "tool: Bash(ls)"],
            ),
            (
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Grep","input":{"pattern":"x"}}]}}"#,
                vec!["tool: Grep(x)"],
            ),
            (
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Grep","input":{"pattern":"x","path":"src"}}]}}"#,
                vec!["tool: Grep(x src)"],
            ),
            (
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Glob","input":{"path":"crates","pattern":"**/*.rs"}}]}}"#,
                vec!["tool: Glob(**/*.rs)"],
            ),
            (
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Task","input":{"description":"do it"}}]}}"#,
                vec!["tool: Task(do it)"],
            ),
            (
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"WebFetch","input":{"prompt":"summarise it","url":"http://x"}}]}}"#,
                vec!["tool: WebFetch(http://x)"],
            ),
            (
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"TodoWrite","input":{"todos":[{"content":"a"},{"content":"b"}]}}]}}"#,
                vec!["tool: TodoWrite(2 items)"],
            ),
            // An unknown tool: its first string input, else an ellipsis — never a dump.
            (
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__foo__bar","input":{"query":"hi"}}]}}"#,
                vec!["tool: mcp__foo__bar(hi)"],
            ),
            (
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Foo","input":{"n":1}}]}}"#,
                vec!["tool: Foo(…)"],
            ),
            // The one fallback that stays: a line that is not JSON survives raw.
            ("not json at all\n", vec!["not json at all"]),
            // A future frame type is ignored, not dumped.
            (r#"{"type":"some_new_frame","payload":{"a":1}}"#, vec![]),
        ];
        for (line, expected) in cases {
            assert_eq!(decode_event(line), expected, "{line}");
            let (rendered, _) = StreamState::new(None, ids()).feed(line, at(0, 0));
            assert_eq!(rendered, expected, "{line}");
        }
        let (_, events) = StreamState::new(None, ids()).feed("not json at all\n", at(0, 0));
        assert!(events.is_empty(), "junk correlates nothing: {events:?}");
    }

    #[test]
    fn result_envelope_is_the_last_result_line() {
        let init = r#"{"type":"system","subtype":"init"}"#;
        let text = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#;
        let success = r#"{"type":"result","subtype":"success","is_error":false,"num_turns":2}"#;
        let error = r#"{"type":"result","subtype":"error","is_error":true}"#;
        let cases = [
            (vec![init, text, success], Some(success)),
            (vec![init, text], None),
            // Defensive: should two result lines appear, the terminal one wins.
            (vec![error, success], Some(success)),
        ];
        for (lines, expected) in cases {
            let stdout = lines.iter().map(|l| format!("{l}\n")).collect::<String>();
            assert_eq!(result_envelope(&stdout), expected, "{stdout}");
        }
    }

    #[test]
    fn pending_background_tasks_per_stream() {
        use task_fixtures::*;
        let init = r#"{"type":"system","subtype":"init"}"#;
        let quoted = r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"{\"type\":\"system\",\"subtype\":\"task_started\",\"task_id\":\"x\"}"}]}}"#;
        let cases: Vec<(&str, Vec<&str>, usize)> = vec![
            // Started before the only result, notified after it: the task claude
            // killed with the run.
            (
                "a background Bash",
                vec![
                    BG_CHANGED_ON,
                    BG_STARTED,
                    RESULT_1,
                    BG_CHANGED_OFF,
                    BG_KILLED,
                    BG_STOPPED,
                ],
                1,
            ),
            // Notified between the first and the second result.
            (
                "a Monitor",
                vec![MON_STARTED, RESULT_1, MON_DONE, RESULT_2],
                0,
            ),
            (
                "a foreground Bash emits no task event",
                vec![init, RESULT_1],
                0,
            ),
            // No final result to hold the task against: the run never finished.
            ("a task and no result", vec![BG_STARTED], 0),
            ("an empty stream", vec![], 0),
            (
                "each open id once",
                vec![BG_STARTED, MON_STARTED, BG_STARTED, RESULT_1],
                2,
            ),
            (
                "a stray notification is inert",
                vec![MON_DONE, BG_STARTED, RESULT_1],
                1,
            ),
            ("a tool_result quoting the frame", vec![quoted, RESULT_1], 0),
        ];
        for (label, lines, expected) in cases {
            assert_eq!(
                pending_background_tasks(&jsonl(&lines)),
                expected,
                "{label}"
            );
        }
    }

    // ---- StreamState correlator ---------------------------------------------

    /// A stamp on a fixed date, varying only in the intra-minute part (the correlator
    /// only ever reads a *difference*, so the date is immaterial).
    fn at(second: u8, millis: u16) -> StampTime {
        StampTime {
            year: 2026,
            month: 7,
            day: 14,
            hour: 12,
            minute: 0,
            second,
            millis,
        }
    }

    /// A fresh per-service id allocator starting at 1 (the shape the handle hands over).
    fn ids() -> Arc<AtomicU64> {
        Arc::new(AtomicU64::new(1))
    }

    /// An assistant frame carrying one `tool_use` block with `id`/`name`/`input`.
    fn tool_use_line(id: &str, name: &str, input: &str) -> String {
        format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"{id}","name":"{name}","input":{input}}}]}}}}"#
        )
    }

    /// A user frame carrying one `tool_result` block closing `tool_use_id`.
    fn tool_result_line(tool_use_id: &str, is_error: bool, content: &str) -> String {
        format!(
            r#"{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"{tool_use_id}","is_error":{is_error},"content":"{content}"}}]}}}}"#
        )
    }

    #[test]
    fn the_correlator_pairs_nests_and_closes_by_id() {
        let mut state = StreamState::new(Some(42), ids());
        let opened = |id, parent, label: &str, detail: &str| TraceEvent::Opened {
            node: TraceNode {
                id,
                parent: Some(parent),
                kind: NodeKind::Tool,
                label: label.into(),
                detail: detail.into(),
            },
            at: at(0, 0),
        };
        let closed = |id, status, elapsed_ms, lines| TraceEvent::Closed {
            id,
            status,
            elapsed_ms,
            out: Some(OutSize::Lines(lines)),
            cost: None,
            turns: None,
            tokens: None,
        };
        // A `Task` sub-agent's frames carry `parent_tool_use_id` and nest UNDER the Task
        // node, not the agent; its child is never answered, so it stays open (no
        // fabricated close). Two interleaved calls — A open, B open, B close, A close —
        // pair by id, not by arrival order, the case a last-call-wins correlator gets
        // wrong. An unknown id closes nothing.
        let child = r#"{"type":"assistant","parent_tool_use_id":"task1","message":{"content":[{"type":"tool_use","id":"c1","name":"Bash","input":{"command":"inner"}}]}}"#;
        let script = [
            (
                tool_use_line("task1", "Task", r#"{"description":"sub"}"#),
                at(0, 0),
                vec![opened(1, 42, "Task", "sub")],
            ),
            (
                child.to_string(),
                at(0, 0),
                vec![opened(2, 1, "Bash", "inner")],
            ),
            (
                tool_use_line("a", "Bash", r#"{"command":"a"}"#),
                at(0, 0),
                vec![opened(3, 42, "Bash", "a")],
            ),
            (
                tool_use_line("b", "Bash", r#"{"command":"b"}"#),
                at(0, 0),
                vec![opened(4, 42, "Bash", "b")],
            ),
            (
                tool_result_line("b", true, "boom"),
                at(0, 10),
                vec![closed(4, NodeStatus::Failed, 10, 1)],
            ),
            (
                tool_result_line("a", false, "one\\ntwo\\nthree"),
                at(1, 500),
                vec![closed(3, NodeStatus::Ok, 1_500, 3)],
            ),
            (tool_result_line("nope", false, "x"), at(2, 0), vec![]),
        ];
        for (line, now, expected) in script {
            assert_eq!(state.feed(&line, now).1, expected, "{line}");
        }
    }

    #[test]
    fn out_size_per_tool() {
        // Edit/Write carry their strings in the call, so the diff is known at open;
        // Bash/Read size from the RESULT body; any other tool reports no size.
        let cases = [
            (
                "Edit",
                r#"{"file_path":"f","old_string":"a\nb","new_string":"a\nB\nc\nd"}"#,
                Some(OutSize::Diff {
                    added: 4,
                    removed: 2,
                }),
            ),
            (
                "Write",
                r#"{"file_path":"f","content":"x\ny\nz"}"#,
                Some(OutSize::Diff {
                    added: 3,
                    removed: 0,
                }),
            ),
            ("Read", r#"{"file_path":"f"}"#, Some(OutSize::Lines(2))),
            ("Grep", r#"{"pattern":"x"}"#, None),
        ];
        for (name, input, expected) in cases {
            let mut state = StreamState::new(None, ids());
            state.feed(&tool_use_line("t", name, input), at(0, 0));
            match state
                .feed(&tool_result_line("t", false, "l1\\nl2"), at(0, 0))
                .1
                .as_slice()
            {
                [TraceEvent::Closed { out, .. }] => assert_eq!(out, &expected, "{name}"),
                other => panic!("expected one Closed for {name}, got {other:?}"),
            }
        }
    }
}
