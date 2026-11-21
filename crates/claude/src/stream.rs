//! Pure `claude --output-format stream-json` event handling for the live service log
//! (ADR-0035). [`decode_event`] renders one event line to readable lines, noise frames to
//! none and an unparseable line raw; [`result_envelope`] locates the terminal `result`
//! line for [`crate::worker::classify`]; [`StreamState`], the one stateful part, also
//! pairs each `tool_use` with its `tool_result` into trace events. All sink-free.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceNode};

/// One `stream-json` envelope, tagged on `type`; `Unknown` swallows a future frame type.
/// The noise frames are empty struct variants because an internally tagged map with extra
/// fields fails to deserialize into a unit variant.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Frame {
    Assistant {
        message: Message,
        /// The id of the `Task` tool call whose sub-agent produced this frame, or `None` for
        /// the top-level agent: the nesting edge the correlator parents a child call on.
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

/// One content block, self-describing on its own `type`; thinking and unknown blocks
/// render nothing.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        text: String,
    },
    Thinking {},
    RedactedThinking {},
    ToolUse {
        /// The tool call's id: the join key its `tool_result` carries back, and the key a
        /// child frame's `parent_tool_use_id` points at.
        #[serde(default)]
        id: String,
        name: String,
        #[serde(default)]
        input: Value,
    },
    ToolResult {
        /// The id of the `tool_use` this result closes.
        #[serde(default)]
        tool_use_id: String,
        /// Whether the tool call faulted.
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

/// Renders one `stream-json` event `line` to zero, one or many readable lines, without
/// trailing newlines. Noise frames render nothing, since they only burn the TUI ring;
/// only a line that is not JSON survives raw.
pub(crate) fn decode_event(line: &str) -> Vec<String> {
    let trimmed = line.trim_end_matches(['\n', '\r']);
    match serde_json::from_str::<Frame>(trimmed) {
        Ok(frame) => render_frame(&frame),
        Err(_) => vec![trimmed.to_owned()],
    }
}

/// Renders one parsed [`Frame`] to its readable lines, shared by [`decode_event`] and
/// [`StreamState::feed`] so both walk a frame alike.
fn render_frame(frame: &Frame) -> Vec<String> {
    match frame {
        Frame::Assistant { message, .. } | Frame::User { message, .. } => {
            message.content.iter().filter_map(render_block).collect()
        }
        _ => Vec::new(),
    }
}

/// Renders one content block, or `None` for a block that should stay silent.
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

/// Projects a `tool_use` argument per tool, each reading its most informative input key;
/// anything else falls through to [`default_arg`], so the render is never a JSON dump.
fn tool_arg(name: &str, input: &Value) -> String {
    let str_field = |key: &str| input.get(key).and_then(Value::as_str);
    match name {
        "Bash" => str_field("command").map(str::to_owned),
        "Read" | "Write" | "Edit" | "NotebookEdit" => str_field("file_path").map(str::to_owned),
        "Grep" => str_field("pattern").map(|pattern| match str_field("path") {
            Some(path) => format!("{pattern} {path}"),
            None => pattern.to_owned(),
        }),
        "Glob" => str_field("pattern").map(str::to_owned),
        "Task" => str_field("description").map(str::to_owned),
        "WebFetch" => str_field("url").map(str::to_owned),
        "WebSearch" => str_field("query").map(str::to_owned),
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
        .map_or_else(|| "…".to_owned(), str::to_owned)
}

/// Flattens a `tool_result` content into its rendered text: the string itself, or
/// the `text` of each array piece concatenated.
fn flatten_result(content: &ToolResultContent) -> String {
    match content {
        ToolResultContent::Text(text) => text.clone(),
        ToolResultContent::Blocks(pieces) => {
            pieces.iter().filter_map(|p| p.text.as_deref()).collect()
        }
    }
}

/// A stateful, pure correlator over a `stream-json` stream: beside each line's rendered
/// lines, it pairs every `tool_use` with its `tool_result` by id into the [`TraceEvent`]s
/// a run tree rebuilds the agent's tool subtree from. The drain owns the sink, the clock
/// and the id allocator; all the vendor projection knowledge stays here.
pub(crate) struct StreamState {
    /// The agent's own node, the default parent, and the fallback for an unknown
    /// `parent_tool_use_id`.
    parent: Option<u64>,
    /// The service's shared id allocator, so tool node ids never collide with the
    /// interpreter's.
    ids: Arc<AtomicU64>,
    /// `tool_use.id` → node id, kept for the whole stream so a later child frame resolves its
    /// `Task` parent even after it closed.
    node_of: HashMap<String, u64>,
    /// `tool_use.id` → pending close facts; a call with no result leaves its node open.
    open: HashMap<String, Pending>,
    /// The ids of the `StructuredOutput` calls seen and not yet answered: no node was opened
    /// for them, so their results close none.
    silent: HashSet<String>,
}

/// The tool the CLI's structured reply is made through: not a step of the agent's work.
const STRUCTURED_OUTPUT: &str = "StructuredOutput";

/// The facts a `tool_use` carries until its `tool_result` closes it: the node to close,
/// when it opened (for the elapsed span), and how to size its output.
struct Pending {
    node_id: u64,
    started_at: StampTime,
    out: PendingOut,
}

/// How a pending tool call's `OUT` is measured: `Edit`/`Write` from the call's input,
/// `Bash`/`Read` from the result's line count, anything else not at all.
enum PendingOut {
    /// An edit's line delta, computed at open from the tool's input strings.
    Diff { added: u64, removed: u64 },
    /// The result body's line count, computed at close.
    ResultLines,
    /// No output size to report.
    None,
}

impl StreamState {
    /// A fresh correlator parenting onto the agent's node and drawing ids from `ids`.
    pub(crate) fn new(parent: Option<u64>, ids: Arc<AtomicU64>) -> Self {
        Self {
            parent,
            ids,
            node_of: HashMap::new(),
            open: HashMap::new(),
            silent: HashSet::new(),
        }
    }

    /// Feeds one `line`, stamped `now`, returning the same rendered lines [`decode_event`]
    /// would and the trace events this line correlated.
    pub(crate) fn feed(&mut self, line: &str, now: StampTime) -> (Vec<String>, Vec<TraceEvent>) {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        match serde_json::from_str::<Frame>(trimmed) {
            Ok(frame) => (render_frame(&frame), self.correlate(&frame, now)),
            Err(_) => (vec![trimmed.to_owned()], Vec::new()),
        }
    }

    /// Walks a frame's blocks, opening a node per `tool_use`, parented on its `Task` or the
    /// agent, and closing the matching one per `tool_result`; an unknown id is ignored. Each
    /// text block is what the agent said, under the same parent; the `StructuredOutput` call
    /// and its result are neither.
    fn correlate(&mut self, frame: &Frame, now: StampTime) -> Vec<TraceEvent> {
        let (Frame::Assistant {
            message,
            parent_tool_use_id,
        }
        | Frame::User {
            message,
            parent_tool_use_id,
        }) = frame
        else {
            return Vec::new();
        };
        let agent_speaks = matches!(frame, Frame::Assistant { .. });
        let mut events = Vec::new();
        for block in &message.content {
            // The `Task` node this frame descends from, else the agent's own node.
            let parent = parent_tool_use_id
                .as_deref()
                .and_then(|pid| self.node_of.get(pid).copied())
                .or(self.parent);
            match block {
                // What the agent says is the node's, as a tool call is; the text of a `user`
                // frame is what it was told, not what it said.
                Block::Text { text } if agent_speaks && !text.trim().is_empty() => {
                    events.push(TraceEvent::Said {
                        parent,
                        text: text.clone(),
                    });
                }
                // The call a structured reply is made through is no step: it opens no node,
                // and its result has none to close.
                Block::ToolUse { id, name, .. } if name == STRUCTURED_OUTPUT => {
                    self.silent.insert(id.clone());
                }
                Block::ToolResult { tool_use_id, .. } if self.silent.remove(tool_use_id) => {}
                Block::ToolUse { id, name, input } => {
                    let node_id = self.ids.fetch_add(1, Ordering::Relaxed);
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
                    // Pair by id, not by arrival, so interleaved calls close their own nodes.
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

/// How a tool call's `OUT` will be sized at close, decided from its name and input.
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

/// The terminal `result` envelope in a `stream-json` stdout: the last line that parses
/// with `type == "result"`. `None` when the run never finished, which `classify` maps to
/// `NoReply` as it does empty input.
pub(crate) fn result_envelope(stdout: &str) -> Option<&str> {
    stdout.lines().rev().find(|line| is_result_line(line))
}

/// Whether one line is a `result` envelope, applied per line by the live drain. Under a
/// streamed prompt a result ends a turn, not the run: the agent has gone quiet and can be
/// spoken to again or released by closing its stdin.
pub(crate) fn is_result_line(line: &str) -> bool {
    // The prefilter matters: without it every line, a whole file read included, would be
    // parsed as a full JSON DOM, rather than about once per turn.
    if !line.contains(RESULT_TYPE_KEY) {
        return false;
    }
    serde_json::from_str::<Value>(line.trim())
        .ok()
        .and_then(|v| v.get("type").and_then(Value::as_str).map(|t| t == "result"))
        .unwrap_or(false)
}

/// The needle [`is_result_line`] prefilters on; the CLI writes no space around the colon.
/// A miss would cost a turn boundary, never the run's outcome.
const RESULT_TYPE_KEY: &str = "\"type\":\"result\"";

/// How many background tasks the run started and had not seen end at its last `result`
/// line, the work claude kills when a headless run writes its final result; `0` with no
/// result line. Keyed off `task_started`/`task_notification` (claude 2.1.280): a
/// backgrounded Bash call is started before the only result and ended after it, so it
/// counts; a Monitor is ended before a second result, so it does not.
pub(crate) fn pending_background_tasks(stdout: &str) -> usize {
    let mut pending = std::collections::BTreeSet::new();
    let mut at_last_result = 0;
    for line in stdout.lines() {
        if is_result_line(line) {
            at_last_result = pending.len();
            continue;
        }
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

/// The needle [`pending_background_tasks`] prefilters on.
const TASK_SUBTYPE_KEY: &str = "\"subtype\":\"task_";

/// Encodes one user message in the CLI's `stream-json` input framing, one JSON line read
/// off stdin. Built through `serde_json`, so arbitrary human text is escaped; the trailing
/// newline is part of the value.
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

/// The `stream-json` lines claude 2.1.280 printed in the background-task probes, shared
/// by the unit test and the worker's stub test. No line carries a single quote, since the
/// stub prints them through a shell `printf '%s\n' '…'`.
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

    /// Joins fixture lines into one JSONL stdout.
    pub(crate) fn jsonl(lines: &[&str]) -> String {
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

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
            let stdout = lines.iter().fold(String::new(), |mut out, l| {
                let _ = writeln!(out, "{l}");
                out
            });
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
                child.to_owned(),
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

    /// An assistant frame of the sub-agent behind the `Task` call `task`, or the top-level
    /// agent's when `task` is `None`, carrying one text block.
    fn text_line(task: Option<&str>, text: &str) -> String {
        let parent = task.map_or(String::new(), |id| {
            format!(r#""parent_tool_use_id":"{id}","#)
        });
        let text = serde_json::to_string(text).expect("text encodes");
        format!(
            r#"{{"type":"assistant",{parent}"message":{{"content":[{{"type":"text","text":{text}}}]}}}}"#
        )
    }

    #[test]
    fn each_text_block_is_said_under_the_agent_or_the_task_it_came_from() {
        let mut state = StreamState::new(Some(42), ids());
        let said = |parent, text: &str| TraceEvent::Said {
            parent,
            text: text.into(),
        };
        // The agent's own text, wide and multi-line, whole.
        let first = "Reviewing — 確認します ✓\nsecond \"line\"";
        assert_eq!(
            state.feed(&text_line(None, first), at(0, 0)).1,
            [said(Some(42), first)]
        );
        // A `Task` sub-agent's text goes under the Task's node, as its tool calls do.
        let task = tool_use_line("task1", "Task", r#"{"description":"sub"}"#);
        assert_eq!(state.feed(&task, at(0, 0)).1.len(), 1);
        assert_eq!(
            state
                .feed(&text_line(Some("task1"), "from the sub-agent"), at(0, 0))
                .1,
            [said(Some(1), "from the sub-agent")]
        );
        // A parent no call opened falls back to the agent's node, as a tool call's does.
        assert_eq!(
            state
                .feed(&text_line(Some("unknown"), "orphan"), at(0, 0))
                .1,
            [said(Some(42), "orphan")]
        );
        // Blank text says nothing, and the rendered lines are what they were.
        let (rendered, events) = state.feed(&text_line(None, "  \n"), at(0, 0));
        assert_eq!((rendered.len(), events), (1, vec![]));
        let (rendered, events) = state.feed(&text_line(None, "hi"), at(0, 0));
        assert_eq!(
            (rendered, events),
            (vec!["hi".to_owned()], vec![said(Some(42), "hi")])
        );
        // What a `user` frame carries is what the agent was told, not what it said.
        let told = r#"{"type":"user","message":{"content":[{"type":"text","text":"keep going"}]}}"#;
        assert_eq!(state.feed(told, at(0, 0)).1, []);
    }

    #[test]
    fn a_structured_output_call_and_its_result_open_and_close_no_node() {
        let mut state = StreamState::new(Some(42), ids());
        let call = tool_use_line("so1", "StructuredOutput", r#"{"verdict":"pass — 合格"}"#);
        let (rendered, events) = state.feed(&call, at(0, 0));
        assert_eq!(events, []);
        assert_eq!(rendered.len(), 1, "the log line still reads as a tool call");
        assert_eq!(
            state
                .feed(&tool_result_line("so1", false, "ok"), at(1, 0))
                .1,
            []
        );
        // A node opened for another call beside it takes the next id: none was spent on it.
        let (_, events) = state.feed(&tool_use_line("b", "Bash", r#"{"command":"b"}"#), at(2, 0));
        assert!(
            matches!(&events[..], [TraceEvent::Opened { node, .. }] if node.id == 1),
            "{events:?}"
        );
        // Answered once: the remembered id is spent.
        assert!(state.silent.is_empty());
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
