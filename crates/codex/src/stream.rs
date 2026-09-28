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

/// Whether a completed item reports a failure: an explicit `failed` status, or a
/// non-zero exit code. Both are defensive reads — absent ⇒ `Ok`, never a fabricated
/// failure.
fn item_failed(item: &Item) -> bool {
    item.status.as_deref() == Some("failed") || item.exit_code.is_some_and(|code| code != 0)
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
            Frame::ItemStarted { item } if is_tool_item(item) => {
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
                let status = match item_failed(item) {
                    true => NodeStatus::Failed,
                    false => NodeStatus::Ok,
                };
                vec![TraceEvent::Closed {
                    id: pending.node_id,
                    status,
                    elapsed_ms: elapsed_ms(pending.started_at, now),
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

/// Whether an item is a **tool call** — anything but the agent's own message and its
/// reasoning, which are prose rather than work and get no node of their own.
fn is_tool_item(item: &Item) -> bool {
    !matches!(item.kind.as_str(), AGENT_MESSAGE | REASONING)
}

/// The best-effort elapsed milliseconds between two civil stamps, saturating at `0`.
/// A civil-time difference (not a monotonic one) — a DST discontinuity could skew it
/// ±1h, which is irrelevant to best-effort trace durations.
fn elapsed_ms(from: StampTime, to: StampTime) -> u64 {
    (civil_ms(to) - civil_ms(from)).max(0) as u64
}

/// A civil [`StampTime`] as milliseconds since an arbitrary fixed epoch — only
/// **differences** are meaningful. Days come from the proleptic-Gregorian
/// days-from-civil algorithm (Hinnant); the intra-day part is the obvious fold.
fn civil_ms(t: StampTime) -> i64 {
    let days = days_from_civil(t.year, t.month, t.day);
    ((((days * 24 + t.hour as i64) * 60 + t.minute as i64) * 60 + t.second as i64) * 1000)
        + t.millis as i64
}

/// Days since 1970-01-01 for a proleptic-Gregorian civil date (Howard Hinnant's
/// `days_from_civil`). Only used inside a difference, so the epoch choice is immaterial.
fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(if month <= 2 { year - 1 } else { year });
    let m = i64::from(month);
    let d = i64::from(day);
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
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
    fn final_message_is_the_last_agent_message_verbatim() {
        // Two messages in one turn: the reply is the last one, its text exactly as the
        // agent wrote it (multi-line, unicode, quotes). Every other item and frame is
        // passed over, a completed command included.
        let first = r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"looking…"}}"#;
        let command = r#"{"type":"item.completed","item":{"id":"item_4","type":"command_execution","command":"bash -lc ls","aggregated_output":"a.rs\n","exit_code":0,"status":"completed"}}"#;
        let last = r#"{"type":"item.completed","item":{"id":"item_5","type":"agent_message","text":"yes\n\nThe diff renames `ünï` — \"safe\" ✓"}}"#;
        let stdout = [
            THREAD_STARTED,
            ITEM_STARTED,
            first,
            last,
            command,
            TURN_COMPLETED,
        ]
        .join("\n");
        assert_eq!(
            final_message(&stdout).as_deref(),
            Some("yes\n\nThe diff renames `ünï` — \"safe\" ✓")
        );
        // The documented stream's own message, verbatim.
        let documented = [THREAD_STARTED, ITEM_STARTED, ITEM_COMPLETED, TURN_COMPLETED].join("\n");
        assert_eq!(final_message(&documented).as_deref(), Some("…"));
        // A run that sent no message, and an empty stream, have none.
        let silent = [THREAD_STARTED, ITEM_STARTED, TURN_COMPLETED].join("\n");
        assert_eq!(final_message(&silent), None);
        assert_eq!(final_message(""), None);
    }

    #[test]
    fn the_documented_stream_renders_only_the_work() {
        // The four documented lines, in order: the thread and turn frames are
        // housekeeping and render nothing, the started command narrates itself, and
        // the agent's message renders verbatim.
        assert_eq!(decode_event(THREAD_STARTED), Vec::<String>::new());
        assert_eq!(
            decode_event(ITEM_STARTED),
            vec!["tool: command_execution(bash -lc ls)".to_string()]
        );
        assert_eq!(decode_event(ITEM_COMPLETED), vec!["…".to_string()]);
        assert_eq!(decode_event(TURN_COMPLETED), Vec::<String>::new());
    }

    #[test]
    fn an_agent_message_renders_multi_line_unicode_text_verbatim() {
        // The realistic body: several lines, wide characters, and a `{` that must not
        // be mistaken for a JSON dump. serde un-escapes the `\n`s, so the decoded line
        // spans several physical lines — which the drain frames individually.
        let line = r#"{"type":"item.completed","item":{"id":"item_9","type":"agent_message","text":"デプロイ done\n  - touched `src/{a,b}.rs`\n  - 2 tests added"}}"#;
        assert_eq!(
            decode_event(line),
            vec!["デプロイ done\n  - touched `src/{a,b}.rs`\n  - 2 tests added".to_string()]
        );
    }

    #[test]
    fn reasoning_and_unknown_frames_render_nothing() {
        // Reasoning is codex's `thinking` analogue — the frame that leaks a wall of
        // private text into the ring if it is not suppressed, at both ends of its life.
        let started = r#"{"type":"item.started","item":{"id":"r1","type":"reasoning","status":"in_progress"}}"#;
        let completed = r#"{"type":"item.completed","item":{"id":"r1","type":"reasoning","text":"long private chain of thought"}}"#;
        assert_eq!(decode_event(started), Vec::<String>::new());
        assert_eq!(decode_event(completed), Vec::<String>::new());
        // A future event type is swallowed, not dumped.
        assert_eq!(
            decode_event(r#"{"type":"turn.started","turn_id":"t1"}"#),
            Vec::<String>::new()
        );
        assert_eq!(
            decode_event(r#"{"type":"turn.failed","error":{"message":"boom"}}"#),
            Vec::<String>::new()
        );
    }

    #[test]
    fn each_item_type_renders_its_own_argument() {
        // Per-type projection, with the fallback for a type this provider has never
        // heard of — the render is always a line, never a JSON dump.
        let cases = [
            (
                r#"{"type":"item.started","item":{"id":"i","type":"file_change","path":"crates/codex/src/args.rs"}}"#,
                "tool: file_change(crates/codex/src/args.rs)",
            ),
            (
                r#"{"type":"item.started","item":{"id":"i","type":"web_search","query":"codex exec --json"}}"#,
                "tool: web_search(codex exec --json)",
            ),
            (
                r#"{"type":"item.started","item":{"id":"i","type":"mcp_tool_call","server":"kanban","tool":"post_comment"}}"#,
                "tool: mcp_tool_call(kanban/post_comment)",
            ),
            (
                r#"{"type":"item.started","item":{"id":"i","type":"todo_list","items":[{"text":"a"},{"text":"b"}]}}"#,
                "tool: todo_list(2 items)",
            ),
            (
                // An unheard-of type with a string field: the first string wins.
                r#"{"type":"item.started","item":{"id":"i","type":"some_future_item","detail":"whatever"}}"#,
                "tool: some_future_item(whatever)",
            ),
            (
                // ...and with none: an ellipsis, never a dump.
                r#"{"type":"item.started","item":{"id":"i","type":"some_future_item","n":3}}"#,
                "tool: some_future_item(…)",
            ),
        ];
        for (line, expected) in cases {
            let out = decode_event(line);
            assert_eq!(out, vec![expected.to_string()], "{line}");
            assert!(!out[0].contains('{'), "no JSON dump: {out:?}");
        }
    }

    #[test]
    fn a_completion_renders_output_only_when_it_carries_one() {
        // D6: an `aggregated_output` is a defensive read — present, it renders as a
        // result body; absent, the completion renders NOTHING (its start already
        // narrated the call), never an empty `tool result:` line.
        let with_output = r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","status":"completed","exit_code":0,"aggregated_output":"Cargo.toml\nsrc\n"}}"#;
        assert_eq!(
            decode_event(with_output),
            vec!["tool result: Cargo.toml\nsrc\n".to_string()]
        );
        let without = r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","status":"completed"}}"#;
        assert_eq!(decode_event(without), Vec::<String>::new());
    }

    #[test]
    fn unparseable_junk_falls_back_to_raw_trimmed() {
        // The one fallback that stays: a line that is not JSON is never lost.
        assert_eq!(
            decode_event("thinking...\n"),
            vec!["thinking...".to_string()]
        );
    }

    // ---- the locators --------------------------------------------------------

    #[test]
    fn terminal_event_finds_the_last_terminal_line() {
        let stdout =
            format!("{THREAD_STARTED}\n{ITEM_STARTED}\n{ITEM_COMPLETED}\n{TURN_COMPLETED}\n");
        let terminal = terminal_event(&stdout).expect("a terminal line is present");
        assert!(terminal.contains(r#""type":"turn.completed""#));
        assert!(terminal.contains(r#""input_tokens":24763"#));
        // A failure terminal is found too, and the LAST one wins.
        let failed = format!(
            "{THREAD_STARTED}\n{TURN_COMPLETED}\n{{\"type\":\"error\",\"message\":\"boom\"}}\n"
        );
        assert_eq!(
            terminal_event(&failed),
            Some(r#"{"type":"error","message":"boom"}"#)
        );
    }

    #[test]
    fn terminal_event_is_none_without_one() {
        // A run killed by the deadline mid-turn: items but no terminal frame.
        let stdout = format!("{THREAD_STARTED}\n{ITEM_STARTED}\n");
        assert_eq!(terminal_event(&stdout), None);
        assert_eq!(terminal_event(""), None);
        assert_eq!(terminal_event("not json at all\n"), None);
    }

    #[test]
    fn thread_id_reads_the_first_started_conversation() {
        let stdout = format!("{THREAD_STARTED}\n{ITEM_STARTED}\n{TURN_COMPLETED}\n");
        assert_eq!(
            thread_id(&stdout).as_deref(),
            Some("0199a213-81c0-7800-8aa1-bbab2a035a53")
        );
        // No conversation started (the pruned-rollout resume shape) ⇒ `None`, which is
        // what the worker's miss detector keys off.
        assert_eq!(thread_id(&format!("{TURN_COMPLETED}\n")), None);
        assert_eq!(thread_id("garbage\n"), None);
        // A `thread.started` with an empty id is no id at all.
        assert_eq!(
            thread_id(r#"{"type":"thread.started","thread_id":""}"#),
            None
        );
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

    /// The `Opened` nodes among `events`, in order.
    fn opens(events: &[TraceEvent]) -> Vec<&TraceNode> {
        events
            .iter()
            .filter_map(|e| match e {
                TraceEvent::Opened { node, .. } => Some(node),
                _ => None,
            })
            .collect()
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
    fn feed_rendered_half_matches_decode_event() {
        // Widening the frame model with correlation moved not one rendered line.
        let mut state = StreamState::new(Some(7), ids());
        for line in [THREAD_STARTED, ITEM_STARTED, ITEM_COMPLETED, TURN_COMPLETED] {
            let (rendered, _events) = state.feed(line, at(0, 0));
            assert_eq!(rendered, decode_event(line), "{line}");
        }
    }

    #[test]
    fn pairs_one_item_with_its_completion() {
        let mut state = StreamState::new(Some(7), ids());
        let (_r, open_ev) = state.feed(&started("item_1", "bash -lc ls"), at(0, 0));
        let (_r, close_ev) = state.feed(
            &completed("item_1", "completed", 0, "one\\ntwo\\nthree"),
            at(1, 500),
        );

        let opened = opens(&open_ev);
        assert_eq!(opened.len(), 1);
        let node = opened[0];
        assert_eq!(node.kind, NodeKind::Tool);
        assert_eq!(node.label, "command_execution");
        assert_eq!(node.detail, "bash -lc ls");
        assert_eq!(node.parent, Some(7));

        assert_eq!(close_ev.len(), 1);
        match &close_ev[0] {
            TraceEvent::Closed {
                id,
                status,
                elapsed_ms,
                out,
                ..
            } => {
                assert_eq!(*id, node.id, "the close carries the opener's node id");
                assert_eq!(*status, NodeStatus::Ok);
                assert_eq!(*elapsed_ms, 1_500);
                assert_eq!(*out, Some(OutSize::Lines(3)));
            }
            other => panic!("expected a Closed, got {other:?}"),
        }
    }

    #[test]
    fn interleaved_items_pair_by_id_not_order() {
        // A opens, B opens, B closes, A closes — the case a last-item-wins correlator
        // gets wrong. Codex runs several items per turn, so this is the normal shape.
        let mut state = StreamState::new(Some(1), ids());
        let (_r, a_open) = state.feed(&started("item_a", "cargo build"), at(0, 0));
        let (_r, b_open) = state.feed(&started("item_b", "cargo test"), at(0, 0));
        let a_node = opens(&a_open)[0].id;
        let b_node = opens(&b_open)[0].id;
        assert_ne!(a_node, b_node);

        let (_r, b_close) = state.feed(&completed("item_b", "completed", 0, "ok"), at(0, 10));
        let (_r, a_close) = state.feed(&completed("item_a", "completed", 0, "ok"), at(0, 20));
        assert!(matches!(&b_close[0], TraceEvent::Closed { id, .. } if *id == b_node));
        assert!(matches!(&a_close[0], TraceEvent::Closed { id, .. } if *id == a_node));
    }

    #[test]
    fn an_item_with_no_completion_stays_open() {
        // A run cut short by the deadline leaves its last item open — no fabricated
        // close — and an unknown completion id closes nothing.
        let mut state = StreamState::new(None, ids());
        let (_r, open_ev) = state.feed(&started("item_1", "sleep 600"), at(0, 0));
        assert_eq!(opens(&open_ev).len(), 1);
        let (_r, stray) = state.feed(&completed("item_9", "completed", 0, "x"), at(0, 1));
        assert!(stray.is_empty(), "an unknown id closes nothing");
    }

    #[test]
    fn a_failed_item_closes_failed() {
        // Both defensive failure reads: an explicit `failed` status, and a non-zero
        // exit code under a status that does not say so.
        for line in [
            completed("item_1", "failed", 0, "boom"),
            completed("item_1", "completed", 2, "boom"),
        ] {
            let mut state = StreamState::new(None, ids());
            state.feed(&started("item_1", "false"), at(0, 0));
            let (_r, close_ev) = state.feed(&line, at(0, 5));
            match &close_ev[0] {
                TraceEvent::Closed { status, .. } => assert_eq!(*status, NodeStatus::Failed),
                other => panic!("expected a Closed, got {other:?}"),
            }
        }
    }

    #[test]
    fn out_size_is_none_when_no_output_is_reported() {
        // D6 at the trace surface: a completion with no `aggregated_output` closes
        // `out: None` — "unknown", never a fabricated `Lines(0)`.
        let mut state = StreamState::new(None, ids());
        state.feed(&started("item_1", "bash -lc ls"), at(0, 0));
        let bare = r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","status":"completed"}}"#;
        let (_r, close_ev) = state.feed(bare, at(0, 5));
        assert!(matches!(
            &close_ev[0],
            TraceEvent::Closed {
                out: None,
                status: NodeStatus::Ok,
                ..
            }
        ));
    }

    #[test]
    fn prose_items_open_no_node() {
        // The agent's own message and its reasoning are prose, not work: they render
        // (or not) but never appear in the run tree as tool calls.
        let mut state = StreamState::new(Some(3), ids());
        let message_start = r#"{"type":"item.started","item":{"id":"item_3","type":"agent_message","status":"in_progress"}}"#;
        let reasoning_start = r#"{"type":"item.started","item":{"id":"r1","type":"reasoning","status":"in_progress"}}"#;
        for line in [message_start, reasoning_start, ITEM_COMPLETED] {
            let (_r, events) = state.feed(line, at(0, 0));
            assert!(events.is_empty(), "{line} correlated {events:?}");
        }
    }

    #[test]
    fn unparseable_line_renders_raw_and_correlates_nothing() {
        let mut state = StreamState::new(None, ids());
        let (rendered, events) = state.feed("not json at all\n", at(0, 0));
        assert_eq!(rendered, vec!["not json at all".to_string()]);
        assert!(events.is_empty());
    }
}
