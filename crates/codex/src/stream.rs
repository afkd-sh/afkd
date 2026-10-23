//!
//! Under `--json` the CLI turns stdout into JSONL — one event object per line — while
//! progress narration would otherwise land on stderr and only the final message on
//! stdout. The documented stream is:
//!
//! ```jsonl
//! {"type":"thread.started","thread_id":"0199a213-81c0-7800-8aa1-bbab2a035a53"}
//! {"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","status":"in_progress"}}
//! {"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"…"}}
//! {"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122,"reasoning_output_tokens":0}}
//! ```
//!
//! This module is the vendor-specific, **pure** half of consuming it:
//!
//! - [`decode_event`] renders one event line to zero, one, or many readable lines.
//!   Housekeeping frames render **nothing**; a genuinely unparseable line survives as
//!   raw text.
//! - [`terminal_event`] locates the terminal `turn.completed`/`turn.failed`/`error`
//!   line so [`crate::worker::classify`] reads exactly one envelope,
//!   [`thread_id`] reads the conversation id the session store remembers, and
//!   [`final_message`] reads the agent's last message.
//! - [`StreamState`] pairs each `item.started` with its `item.completed` **by
//!   `item.id`** — the same join key claude's correlator uses for
//!   `tool_use`/`tool_result` — and emits the resulting [`TraceEvent`]s.
//!
//! All of them are total over `&str` and unit-tested with no sink and no process; the
//! effectful drain that calls them lives in [`crate::worker`].
//!
//! **Defensive reads.** Only the four documented lines above are confirmed. Every
//! other field this module touches — an item's `status`, `exit_code`, and
//! `aggregated_output` — is optional and read only when present: absence is never
//! fabricated into a value (a completed item with no output closes `out: None`, not
//! `Lines(0)`), so a field the real CLI spells differently degrades to "not shown"
//! rather than to a wrong render.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};

use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceNode};

/// One `codex exec --json` event. Internally tagged on `type`, with the vendor's
/// dotted names spelled out; the `#[serde(other)]` `Unknown` arm swallows a future
/// event type instead of dumping it. The terminal frames are empty **struct**
/// variants, not unit variants: an internally-tagged map with extra fields (`usage`,
/// `message`, …) fails to deserialize into a unit variant but ignores them cleanly
/// here.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum Frame {
    /// The conversation's id, emitted once at the head of every run (cold or resumed)
    /// because afkd always passes `--json`.
    #[serde(rename = "thread.started")]
    ThreadStarted {
        #[serde(default)]
        thread_id: String,
    },
    #[serde(rename = "item.started")]
    ItemStarted { item: Item },
    #[serde(rename = "item.completed")]
    ItemCompleted { item: Item },
    #[serde(rename = "turn.completed")]
    TurnCompleted {},
    #[serde(rename = "turn.failed")]
    TurnFailed {},
    #[serde(rename = "error")]
    Error {},
    #[serde(other)]
    Unknown,
}

/// One item of a turn — a command execution, a file change, a web search, the agent's
/// own message, its reasoning. `id` is the join key its `item.completed` carries back.
///
/// The three optional fields are the defensive reads named in the module doc; every
/// remaining field lands in [`Item::fields`], which the per-type argument projection
/// reads its own key out of (the analogue of claude's `tool_use.input`).
#[derive(Deserialize)]
struct Item {
    #[serde(default)]
    id: String,
    #[serde(rename = "type", default)]
    kind: String,
    /// The item's own status (`in_progress`, `completed`, `failed`), when reported.
    #[serde(default)]
    status: Option<String>,
    /// A command execution's exit code, when reported.
    #[serde(default)]
    exit_code: Option<i64>,
    /// An `agent_message`'s text — the one item body that is rendered verbatim.
    #[serde(default)]
    text: Option<String>,
    /// A command execution's combined output, when reported.
    #[serde(default)]
    aggregated_output: Option<String>,
    #[serde(flatten)]
    fields: Map<String, Value>,
}

/// The item type carrying the agent's own prose — rendered verbatim on completion,
/// and never a tool node.
const AGENT_MESSAGE: &str = "agent_message";

/// The item type carrying the model's private reasoning — claude's `thinking`
/// analogue, and rendered nowhere.
const REASONING: &str = "reasoning";

/// Render one `--json` event `line` to zero, one, or many readable lines.
///
/// A started item narrates itself (`tool: command_execution(bash -lc ls)`); a
/// completed one adds `tool result: …` **only** when it actually carries
/// `aggregated_output` — its start already narrated it, so absence renders nothing
/// rather than an empty line. The agent's own message renders verbatim on completion,
/// its reasoning renders nothing, and the thread/turn/error frames are housekeeping
/// the engine's own `[OK]`/`[FAIL]` narration already covers. Only a line that does
/// not parse as JSON survives raw. Returned strings carry no trailing newline; the
/// drain frames each physical line itself.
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
/// both walk the frame identically off a single parse.
fn render_frame(frame: &Frame) -> Vec<String> {
    match frame {
        Frame::ItemStarted { item } => match item.kind.as_str() {
            AGENT_MESSAGE | REASONING => Vec::new(),
            kind => vec![format!("tool: {kind}({})", tool_arg(item))],
        },
        Frame::ItemCompleted { item } => match item.kind.as_str() {
            AGENT_MESSAGE => item.text.clone().into_iter().collect(),
            REASONING => Vec::new(),
            _ => item
                .aggregated_output
                .as_deref()
                .map(|out| format!("tool result: {out}"))
                .into_iter()
                .collect(),
        },
        Frame::ThreadStarted { .. }
        | Frame::TurnCompleted {}
        | Frame::TurnFailed {}
        | Frame::Error {}
        | Frame::Unknown => Vec::new(),
    }
}

/// Project an item's argument **per item type**, not per field: each known type reads
/// its own most-informative key. An unrecognized type — or a known one whose key is
/// absent — falls through to [`default_arg`], which always yields a string, so a
/// render is always a line and never a JSON dump.
fn tool_arg(item: &Item) -> String {
    let str_field = |key: &str| item.fields.get(key).and_then(Value::as_str);
    match item.kind.as_str() {
        "command_execution" => str_field("command").map(ToString::to_string),
        "file_change" => str_field("path").map(ToString::to_string),
        "web_search" => str_field("query").map(ToString::to_string),
        "mcp_tool_call" => str_field("tool").map(|tool| match str_field("server") {
            Some(server) => format!("{server}/{tool}"),
            None => tool.to_string(),
        }),
        "todo_list" => item
            .fields
            .get("items")
            .and_then(Value::as_array)
            .map(|items| format!("{} items", items.len())),
        _ => None,
    }
    .unwrap_or_else(|| default_arg(&item.fields))
}

/// The fallback item argument: the first string-valued entry, or a literal `…` when
/// there is none. Never a dump.
fn default_arg(fields: &Map<String, Value>) -> String {
    fields
        .values()
        .find_map(Value::as_str)
        .map_or_else(|| "…".to_string(), ToString::to_string)
}

/// A stateful, pure correlator over a `--json` stream: alongside each line's rendered
/// lines (byte-identical to [`decode_event`]), it pairs every `item.started` with its
/// `item.completed` **by `item.id`** and emits the [`TraceEvent`]s an attached run
/// tree (ADR-0068) reconstructs the agent's tool subtree from.
///
/// It stays **pure and sink-free** — no I/O, no process, no clock of its own — so it
/// unit-tests with a hand-built [`StampTime`] and a fresh id allocator. The effectful
/// drain in [`crate::worker`] owns the sink, the clock, and the shared id allocator.
///
/// Codex has no `parent_tool_use_id` analogue (no sub-agent nesting edge in the
/// documented stream), so every item node parents onto the agent's own node.
pub(crate) struct StreamState {
    /// The agent's own node — the parent for every item node this stream opens.
    parent: Option<u64>,
    /// The **service's shared** id allocator, cloned from the run's `TraceHandle`, so
    /// an item node's id is drawn from the same sequence the interpreter's own nodes
    /// are — otherwise ids would collide and break the client fold (ADR-0068).
    ids: Arc<AtomicU64>,
    /// `item.id` → the pending close facts, removed when the completion arrives. An
    /// item with no completion stays here, leaving its node open.
    open: HashMap<String, Pending>,
}

/// The facts a started item carries until its completion closes it.
struct Pending {
    node_id: u64,
    started_at: StampTime,
}

impl StreamState {
    /// A fresh correlator whose item nodes parent onto `parent` (the agent's node) and
    /// draw ids from `ids` (the service's shared allocator, cloned from the handle).
    pub(crate) fn new(parent: Option<u64>, ids: Arc<AtomicU64>) -> Self {
        Self {
            parent,
            ids,
            open: HashMap::new(),
        }
    }

    /// Feed one event `line`, stamped `now`, and return both halves: the same rendered
    /// lines [`decode_event`] would yield, and the trace events this line correlated. A
    /// line that does not parse mirrors `decode_event`'s raw-line fallback and
    /// correlates nothing.
    pub(crate) fn feed(&mut self, line: &str, now: StampTime) -> (Vec<String>, Vec<TraceEvent>) {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        match serde_json::from_str::<Frame>(trimmed) {
            Ok(frame) => (render_frame(&frame), self.correlate(&frame, now)),
            Err(_) => (vec![trimmed.to_string()], Vec::new()),
        }
    }

    /// Open a node per started item and close the matching one per completion. The
    /// agent's own message and its reasoning are not tool calls and open nothing; a
    /// completion whose id was never opened here is ignored (no fabricated node).
    fn correlate(&mut self, frame: &Frame, now: StampTime) -> Vec<TraceEvent> {
        match frame {
            // Only a **tool call** opens a node — anything but the agent's own message
            // and its reasoning, which are prose rather than work.
            Frame::ItemStarted { item }
                if !matches!(item.kind.as_str(), AGENT_MESSAGE | REASONING) =>
            {
                let node_id = self.ids.fetch_add(1, Ordering::Relaxed);
                self.open.insert(
                    item.id.clone(),
                    Pending {
                        node_id,
                        started_at: now,
                    },
                );
                vec![TraceEvent::Opened {
                    node: TraceNode {
                        id: node_id,
                        parent: self.parent,
                        kind: NodeKind::Tool,
                        label: item.kind.clone(),
                        detail: tool_arg(item),
                    },
                    at: now,
                }]
            }
            Frame::ItemCompleted { item } => {
                // Pair by id, not by arrival order: interleaved items (codex runs
                // several at once) each close their own node.
                let Some(pending) = self.open.remove(&item.id) else {
                    return Vec::new();
                };
                // A failure is an explicit `failed` status or a non-zero exit code. Both
                // are defensive reads — absent ⇒ `Ok`, never a fabricated failure.
                let failed = item.status.as_deref() == Some("failed")
                    || item.exit_code.is_some_and(|code| code != 0);
                let status = match failed {
                    true => NodeStatus::Failed,
                    false => NodeStatus::Ok,
                };
                vec![TraceEvent::Closed {
                    id: pending.node_id,
                    status,
                    elapsed_ms: now.millis_since(pending.started_at),
                    // Sized from the output the item actually reported; a completion
                    // with none reports no size rather than a fabricated zero.
                    out: item
                        .aggregated_output
                        .as_deref()
                        .map(|out| OutSize::Lines(out.lines().count() as u64)),
                    cost: None,
                    turns: None,
                    tokens: None,
                }]
            }
            _ => Vec::new(),
        }
    }
}

/// The terminal event types a run ends on. `turn.completed` is the success; the other
/// two are the failures [`crate::worker::classify`] maps to `NoReply`.
const TERMINAL_TYPES: [&str; 3] = ["turn.completed", "turn.failed", "error"];

/// Locate the terminal event in a `--json` `stdout`: the **last** line that parses as
/// JSON with a [`TERMINAL_TYPES`] `type`, returned for [`crate::worker::classify`] to
/// read. `None` when the stream produced none (a run that never finished), which the
/// caller maps to the same empty-input arm `classify` already treats as `NoReply`.
pub(crate) fn terminal_event(stdout: &str) -> Option<&str> {
    stdout.lines().rev().find(|line| {
        serde_json::from_str::<Value>(line.trim())
            .ok()
            .and_then(|v| {
                v.get("type")
                    .and_then(Value::as_str)
                    .map(|t| TERMINAL_TYPES.contains(&t))
            })
            .unwrap_or(false)
    })
}

/// The conversation id in a `--json` `stdout`: the **first** `thread.started` line's
/// `thread_id`. `None` when the run never started a conversation — which, since afkd
/// passes `--json` on every launch, is what tells a pruned-rollout resume miss from a
/// genuine empty reply (see [`crate::worker`]).
pub(crate) fn thread_id(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .find_map(|line| match serde_json::from_str::<Frame>(line.trim()) {
            Ok(Frame::ThreadStarted { thread_id }) if !thread_id.is_empty() => Some(thread_id),
            _ => None,
        })
}

/// The agent's final message in a `--json` `stdout`: the text of the **last**
/// completed `agent_message` item, verbatim. `None` when the run sent no message.
pub(crate) fn final_message(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .rev()
        .find_map(|line| match serde_json::from_str::<Frame>(line.trim()) {
            Ok(Frame::ItemCompleted { item }) if item.kind == AGENT_MESSAGE => item.text,
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The four documented event lines, copied character-for-character from the
    /// vendor's `codex exec --json` sample. Every other fixture in this module is an
    /// *optional*-field probe, commented as such, so this claim stays undiluted.
    const THREAD_STARTED: &str =
        r#"{"type":"thread.started","thread_id":"0199a213-81c0-7800-8aa1-bbab2a035a53"}"#;
    const ITEM_STARTED: &str = r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","status":"in_progress"}}"#;
    const ITEM_COMPLETED: &str =
        r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"…"}}"#;
    const TURN_COMPLETED: &str = r#"{"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122,"reasoning_output_tokens":0}}"#;

    #[test]
    fn each_event_renders_its_lines() {
        // Parity: `decode_event` and the rendered half of `StreamState::feed` are the two
        // surfaces that render one event line, so every row is asserted through both.
        let cases: Vec<(&str, Vec<&str>)> = vec![
            // The documented stream: the thread and turn frames are housekeeping, the
            // started command narrates itself, the agent's message renders verbatim.
            (THREAD_STARTED, vec![]),
            (ITEM_STARTED, vec!["tool: command_execution(bash -lc ls)"]),
            (ITEM_COMPLETED, vec!["…"]),
            (TURN_COMPLETED, vec![]),
            // serde un-escapes the `\n`s, so one decoded line spans several physical
            // lines (the drain frames each), and a `{` is not a JSON dump.
            (
                r#"{"type":"item.completed","item":{"id":"item_9","type":"agent_message","text":"デプロイ done\n  - touched `src/{a,b}.rs`\n  - 2 tests added"}}"#,
                vec!["デプロイ done\n  - touched `src/{a,b}.rs`\n  - 2 tests added"],
            ),
            // Reasoning is codex's `thinking`: a wall of private text if not suppressed,
            // at both ends of its life.
            (
                r#"{"type":"item.started","item":{"id":"r1","type":"reasoning","status":"in_progress"}}"#,
                vec![],
            ),
            (
                r#"{"type":"item.completed","item":{"id":"r1","type":"reasoning","text":"long private chain of thought"}}"#,
                vec![],
            ),
            (r#"{"type":"turn.started","turn_id":"t1"}"#, vec![]),
            (
                r#"{"type":"turn.failed","error":{"message":"boom"}}"#,
                vec![],
            ),
            // Each item type projects its own argument, not the first string it holds.
            (
                r#"{"type":"item.started","item":{"id":"i","type":"file_change","kind":"update","path":"crates/codex/src/args.rs"}}"#,
                vec!["tool: file_change(crates/codex/src/args.rs)"],
            ),
            (
                r#"{"type":"item.started","item":{"id":"i","type":"web_search","action":"search","query":"codex exec --json"}}"#,
                vec!["tool: web_search(codex exec --json)"],
            ),
            (
                r#"{"type":"item.started","item":{"id":"i","type":"mcp_tool_call","server":"kanban","tool":"post_comment"}}"#,
                vec!["tool: mcp_tool_call(kanban/post_comment)"],
            ),
            (
                r#"{"type":"item.started","item":{"id":"i","type":"todo_list","items":[{"text":"a"},{"text":"b"}]}}"#,
                vec!["tool: todo_list(2 items)"],
            ),
            // A type this provider has never heard of: its first string, else an
            // ellipsis — never a dump.
            (
                r#"{"type":"item.started","item":{"id":"i","type":"some_future_item","detail":"whatever"}}"#,
                vec!["tool: some_future_item(whatever)"],
            ),
            (
                r#"{"type":"item.started","item":{"id":"i","type":"some_future_item","n":3}}"#,
                vec!["tool: some_future_item(…)"],
            ),
            // `aggregated_output` is a defensive read: absent, the completion renders
            // nothing (its start narrated the call), never an empty `tool result:`.
            (
                r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","status":"completed","exit_code":0,"aggregated_output":"Cargo.toml\nsrc\n"}}"#,
                vec!["tool result: Cargo.toml\nsrc\n"],
            ),
            (
                r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","status":"completed"}}"#,
                vec![],
            ),
            // The one fallback: a line that is not JSON is never lost.
            ("thinking...\n", vec!["thinking..."]),
        ];
        for (line, expected) in cases {
            assert_eq!(decode_event(line), expected, "{line}");
            let (rendered, _) = StreamState::new(Some(7), ids()).feed(line, at(0, 0));
            assert_eq!(rendered, expected, "{line}");
        }
        let (_, events) = StreamState::new(None, ids()).feed("not json at all\n", at(0, 0));
        assert!(events.is_empty(), "junk correlates nothing: {events:?}");
    }

    #[test]
    fn the_locators_read_the_stream() {
        let thread = Some("0199a213-81c0-7800-8aa1-bbab2a035a53");
        let first = r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"looking…"}}"#;
        let last = r#"{"type":"item.completed","item":{"id":"item_5","type":"agent_message","text":"yes\n\nThe diff renames `ünï` — \"safe\" ✓"}}"#;
        let command = r#"{"type":"item.completed","item":{"id":"item_4","type":"command_execution","command":"bash -lc ls","aggregated_output":"a.rs\n","exit_code":0,"status":"completed"}}"#;
        let error = r#"{"type":"error","message":"boom"}"#;
        let no_thread = r#"{"type":"thread.started","thread_id":""}"#;
        // (stdout lines, `final_message`, `terminal_event`, `thread_id`).
        type Case<'a> = (
            Vec<&'a str>,
            Option<&'a str>,
            Option<&'a str>,
            Option<&'a str>,
        );
        let cases: Vec<Case> = vec![
            (
                vec![THREAD_STARTED, ITEM_STARTED, ITEM_COMPLETED, TURN_COMPLETED],
                Some("…"),
                Some(TURN_COMPLETED),
                thread,
            ),
            // The reply is the last message, verbatim; a later command is passed over.
            (
                vec![
                    THREAD_STARTED,
                    ITEM_STARTED,
                    first,
                    last,
                    command,
                    TURN_COMPLETED,
                ],
                Some("yes\n\nThe diff renames `ünï` — \"safe\" ✓"),
                Some(TURN_COMPLETED),
                thread,
            ),
            (
                vec![THREAD_STARTED, ITEM_STARTED, TURN_COMPLETED],
                None,
                Some(TURN_COMPLETED),
                thread,
            ),
            (vec![], None, None, None),
            // A failure terminal is found too, and the last one wins.
            (
                vec![THREAD_STARTED, TURN_COMPLETED, error],
                None,
                Some(error),
                thread,
            ),
            // A run killed by the deadline mid-turn: items but no terminal frame.
            (vec![THREAD_STARTED, ITEM_STARTED], None, None, thread),
            (vec!["not json at all"], None, None, None),
            // No conversation id (the pruned-rollout resume shape) is what the worker's
            // miss detector keys off, and an empty id is no id at all.
            (
                vec![no_thread, TURN_COMPLETED],
                None,
                Some(TURN_COMPLETED),
                None,
            ),
        ];
        for (lines, message, terminal, id) in cases {
            let stdout = lines.iter().map(|l| format!("{l}\n")).collect::<String>();
            assert_eq!(final_message(&stdout).as_deref(), message, "{stdout}");
            assert_eq!(terminal_event(&stdout), terminal, "{stdout}");
            assert_eq!(thread_id(&stdout).as_deref(), id, "{stdout}");
        }
    }

    // ---- StreamState correlator ---------------------------------------------

    /// A stamp on a fixed date, varying only in the intra-minute part (the correlator
    /// only ever reads a *difference*, so the date is immaterial).
    fn at(second: u8, millis: u16) -> StampTime {
        StampTime {
            year: 2026,
            month: 8,
            day: 13,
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

    /// An `item.started` frame for a command execution.
    fn started(id: &str, command: &str) -> String {
        format!(
            r#"{{"type":"item.started","item":{{"id":"{id}","type":"command_execution","command":"{command}","status":"in_progress"}}}}"#
        )
    }

    /// An `item.completed` frame for a command execution, carrying the optional
    /// fields (a defensive-read probe, not part of the documented sample).
    fn completed(id: &str, status: &str, exit_code: i64, output: &str) -> String {
        format!(
            r#"{{"type":"item.completed","item":{{"id":"{id}","type":"command_execution","status":"{status}","exit_code":{exit_code},"aggregated_output":"{output}"}}}}"#
        )
    }

    #[test]
    fn the_correlator_pairs_items_by_id() {
        let mut state = StreamState::new(Some(7), ids());
        let opened = |id, detail: &str, at| TraceEvent::Opened {
            node: TraceNode {
                id,
                parent: Some(7),
                kind: NodeKind::Tool,
                label: "command_execution".into(),
                detail: detail.into(),
            },
            at,
        };
        let closed = |id, elapsed_ms, lines| TraceEvent::Closed {
            id,
            status: NodeStatus::Ok,
            elapsed_ms,
            out: Some(OutSize::Lines(lines)),
            cost: None,
            turns: None,
            tokens: None,
        };
        let message_start = r#"{"type":"item.started","item":{"id":"item_3","type":"agent_message","status":"in_progress"}}"#;
        let reasoning_start = r#"{"type":"item.started","item":{"id":"r1","type":"reasoning","status":"in_progress"}}"#;
        // A opens, B opens, B closes, A closes — the case a last-item-wins correlator
        // gets wrong, and codex's normal shape: it runs several items per turn. Prose
        // is not work and opens nothing; an unknown completion id closes nothing; an
        // item cut short by the deadline stays open (no fabricated close).
        let script = [
            (
                started("item_a", "cargo build"),
                at(0, 0),
                vec![opened(1, "cargo build", at(0, 0))],
            ),
            (
                started("item_b", "cargo test"),
                at(0, 0),
                vec![opened(2, "cargo test", at(0, 0))],
            ),
            (message_start.to_string(), at(0, 1), vec![]),
            (reasoning_start.to_string(), at(0, 1), vec![]),
            (
                completed("item_b", "completed", 0, "ok"),
                at(0, 10),
                vec![closed(2, 10, 1)],
            ),
            (
                completed("item_a", "completed", 0, "one\\ntwo\\nthree"),
                at(1, 500),
                vec![closed(1, 1_500, 3)],
            ),
            (ITEM_COMPLETED.to_string(), at(1, 600), vec![]),
            (completed("item_9", "completed", 0, "x"), at(1, 700), vec![]),
            (
                started("item_c", "sleep 600"),
                at(2, 0),
                vec![opened(3, "sleep 600", at(2, 0))],
            ),
        ];
        for (line, now, expected) in script {
            assert_eq!(state.feed(&line, now).1, expected, "{line}");
        }
    }

    #[test]
    fn a_completion_closes_with_its_status_and_size() {
        // Both failure reads are defensive — an explicit `failed` status, or a non-zero
        // exit under a status that does not say so — and a completion with no
        // `aggregated_output` reports no size, never a fabricated `Lines(0)`.
        let bare = r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","status":"completed"}}"#;
        let cases = [
            (
                completed("item_1", "completed", 0, "ok"),
                NodeStatus::Ok,
                Some(OutSize::Lines(1)),
            ),
            (
                completed("item_1", "failed", 0, "boom"),
                NodeStatus::Failed,
                Some(OutSize::Lines(1)),
            ),
            (
                completed("item_1", "completed", 2, "boom"),
                NodeStatus::Failed,
                Some(OutSize::Lines(1)),
            ),
            (bare.to_string(), NodeStatus::Ok, None),
        ];
        for (line, expected_status, expected_out) in cases {
            let mut state = StreamState::new(None, ids());
            state.feed(&started("item_1", "false"), at(0, 0));
            match state.feed(&line, at(0, 5)).1.as_slice() {
                [TraceEvent::Closed { status, out, .. }] => {
                    assert_eq!((*status, out), (expected_status, &expected_out), "{line}");
                }
                other => panic!("expected one Closed for {line}, got {other:?}"),
            }
        }
    }
}
