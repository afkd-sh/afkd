//! Pure `codex exec --json` event handling for the live service log and the run tree.
//! [`StreamState`] pairs each `item.started` with its `item.completed` by `item.id` into
//! trace events, says on the agent's node a completed `agent_message` and, as
//! `error: <message>`, a completed `error` item such as a model-mismatch warning, and
//! passes a line that is not JSON through raw, the only line of the stream the log keeps
//! outside the tree; [`terminal_event`], [`thread_id`] and [`final_message`] read the
//! stream's terminal turn event, conversation id and last message.
//!
//! Only the documented `thread.started`, `item.started`, `item.completed` and
//! `turn.completed` lines are confirmed; every other field is read only when present and
//! never fabricated, so a field the CLI spells differently degrades to "not shown".

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};

use afkd_engine::logclock::StampTime;
use afkd_engine::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceNode};

/// One `codex exec --json` event, tagged on `type`; `Unknown` swallows a future event.
/// The terminal frames are empty struct variants because an internally tagged map with
/// extra fields fails to deserialize into a unit variant.
#[derive(Deserialize)]
#[serde(tag = "type")]
enum Frame {
    /// The conversation's id, emitted at the head of every run, since afkd always passes
    /// `--json`.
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

/// One item of a turn, such as a command, a file change or the agent's message. `id` is
/// the join key its `item.completed` carries back; the remaining fields land in
/// [`Item::fields`] for the per-type argument projection.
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
    /// An `agent_message`'s text, the one item body rendered verbatim.
    #[serde(default)]
    text: Option<String>,
    /// A command execution's combined output, when reported.
    #[serde(default)]
    aggregated_output: Option<String>,
    #[serde(flatten)]
    fields: Map<String, Value>,
}

/// The item type carrying the agent's own prose, never a tool node.
const AGENT_MESSAGE: &str = "agent_message";

/// The item type carrying a warning or error the CLI reports, such as a model mismatch.
const ERROR_ITEM: &str = "error";

/// The item type carrying the model's private reasoning, rendered nowhere.
const REASONING: &str = "reasoning";

/// Projects an item's argument per item type, each reading its most informative key;
/// anything else falls through to [`default_arg`], so the render is never a JSON dump.
fn tool_arg(item: &Item) -> String {
    let str_field = |key: &str| item.fields.get(key).and_then(Value::as_str);
    match item.kind.as_str() {
        "command_execution" => str_field("command").map(str::to_owned),
        "file_change" => str_field("path").map(str::to_owned),
        "web_search" => str_field("query").map(str::to_owned),
        "mcp_tool_call" => str_field("tool").map(|tool| match str_field("server") {
            Some(server) => format!("{server}/{tool}"),
            None => tool.to_owned(),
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
        .map_or_else(|| "…".to_owned(), str::to_owned)
}

/// A stateful, pure correlator over a `--json` stream: beside each line's rendered lines,
/// it pairs every `item.started` with its `item.completed` by id into [`TraceEvent`]s.
/// Codex has no sub-agent nesting edge, so every node parents onto the agent's own.
pub(crate) struct StreamState {
    /// The agent's own node, the parent of every item node.
    parent: Option<u64>,
    /// The service's shared id allocator, so item ids never collide with the interpreter's.
    ids: Arc<AtomicU64>,
    /// `item.id` → pending close facts; an item with no completion leaves its node open.
    open: HashMap<String, Pending>,
}

/// The facts a started item carries until its completion closes it.
struct Pending {
    node_id: u64,
    started_at: StampTime,
}

impl StreamState {
    /// A fresh correlator parenting onto the agent's node and drawing ids from `ids`.
    pub(crate) fn new(parent: Option<u64>, ids: Arc<AtomicU64>) -> Self {
        Self {
            parent,
            ids,
            open: HashMap::new(),
        }
    }

    /// Feeds one event `line`, stamped `now`, returning the line itself, without its newline,
    /// when it is not JSON, which the log keeps verbatim, and the trace events this line
    /// correlated. A JSON event has no line of its own: what it says, the agent's messages
    /// and the `error: <message>` of an error item, is the tree's to tell.
    pub(crate) fn feed(&mut self, line: &str, now: StampTime) -> (Option<String>, Vec<TraceEvent>) {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        match serde_json::from_str::<Frame>(trimmed) {
            Ok(frame) => (None, self.correlate(&frame, now)),
            Err(_) => (Some(trimmed.to_owned()), Vec::new()),
        }
    }

    /// Opens a node per started tool item, not an error item, and closes it on completion; a
    /// completion never opened here is ignored. A completed `agent_message` is what the agent
    /// said, and a completed `error` item is said as `error: <message>`, both on the agent's
    /// node.
    fn correlate(&mut self, frame: &Frame, now: StampTime) -> Vec<TraceEvent> {
        match frame {
            // The agent's message, its reasoning and an error item are prose, not work, and
            // open nothing: an error item is said whole when it completes.
            Frame::ItemStarted { item }
                if !matches!(item.kind.as_str(), AGENT_MESSAGE | REASONING | ERROR_ITEM) =>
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
            // What the agent said, each message once it is complete, on the agent's own node.
            Frame::ItemCompleted { item } if item.kind == AGENT_MESSAGE => item
                .text
                .iter()
                .filter(|text| !text.trim().is_empty())
                .map(|text| TraceEvent::Said {
                    parent: self.parent,
                    text: text.clone(),
                })
                .collect(),
            // An error item, often only a warning, says why in the log as `error: <message>`.
            // Said, not failed: the turn can still succeed, and a failure would make one up.
            Frame::ItemCompleted { item } if item.kind == ERROR_ITEM => item
                .fields
                .get("message")
                .and_then(Value::as_str)
                .filter(|message| !message.trim().is_empty())
                .map(|message| TraceEvent::Said {
                    parent: self.parent,
                    text: format!("error: {message}"),
                })
                .into_iter()
                .collect(),
            Frame::ItemCompleted { item } => {
                // Pair by id: codex runs several items at once.
                let Some(pending) = self.open.remove(&item.id) else {
                    return Vec::new();
                };
                // A `failed` status or a non-zero exit; absent is `Ok`, never a fabricated failure.
                let failed = item.status.as_deref() == Some("failed")
                    || item.exit_code.is_some_and(|code| code != 0);
                let status = if failed {
                    NodeStatus::Failed
                } else {
                    NodeStatus::Ok
                };
                vec![TraceEvent::Closed {
                    id: pending.node_id,
                    status,
                    elapsed_ms: now.millis_since(pending.started_at),
                    // Sized from the output reported; none reports no size, not zero.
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

/// The terminal event types a run ends on; only `turn.completed` is a success.
const TERMINAL_TYPES: [&str; 3] = ["turn.completed", "turn.failed", "error"];

/// The terminal event in a `--json` stdout: the last line with a [`TERMINAL_TYPES`]
/// `type`, or `None` when the run never finished.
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

/// The conversation id in a `--json` stdout, from the first `thread.started` line. `None`
/// when no conversation started, which tells a resume miss from an empty reply.
pub(crate) fn thread_id(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .find_map(|line| match serde_json::from_str::<Frame>(line.trim()) {
            Ok(Frame::ThreadStarted { thread_id }) if !thread_id.is_empty() => Some(thread_id),
            _ => None,
        })
}

/// The agent's final message: the text of the last completed `agent_message` item.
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
    use std::fmt::Write as _;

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
    fn a_json_event_has_no_line_of_its_own_and_one_that_is_not_json_passes_verbatim() {
        // Every shape of event the CLI writes: the documented stream, the agent's message,
        // reasoning at both ends of its life, the turn frames, each item type. None leaves a
        // line for the log; what they say is the tree's.
        let events = [
            THREAD_STARTED,
            ITEM_STARTED,
            ITEM_COMPLETED,
            TURN_COMPLETED,
            r#"{"type":"item.completed","item":{"id":"item_9","type":"agent_message","text":"デプロイ done\n  - touched `src/{a,b}.rs`\n  - 2 tests added"}}"#,
            r#"{"type":"item.started","item":{"id":"r1","type":"reasoning","status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"r1","type":"reasoning","text":"long private chain of thought"}}"#,
            r#"{"type":"turn.started","turn_id":"t1"}"#,
            r#"{"type":"turn.failed","error":{"message":"boom"}}"#,
            r#"{"type":"item.started","item":{"id":"i","type":"file_change","kind":"update","path":"crates/codex/src/args.rs"}}"#,
            r#"{"type":"item.started","item":{"id":"i","type":"some_future_item","n":3}}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","status":"completed","exit_code":0,"aggregated_output":"Cargo.toml\nsrc\n"}}"#,
        ];
        for line in events {
            let (raw, _) = StreamState::new(Some(7), ids()).feed(line, at(0, 0));
            assert_eq!(raw, None, "{line}");
        }
        // The one fallback: a line that is not JSON is never lost, its newline off, and it
        // correlates nothing.
        for (line, kept) in [
            ("thinking...\n", "thinking..."),
            ("not json at all\r\n", "not json at all"),
            ("  ✗ 日本 retrying", "  ✗ 日本 retrying"),
        ] {
            let (raw, events) = StreamState::new(None, ids()).feed(line, at(0, 0));
            assert_eq!(raw.as_deref(), Some(kept), "{line:?}");
            assert!(events.is_empty(), "junk correlates nothing: {events:?}");
        }
    }

    #[test]
    fn an_item_node_shows_its_most_informative_field_never_a_dump() {
        // Each item type projects its own argument, not the first string it holds; a type
        // this provider has never heard of shows its first string, else an ellipsis.
        for (item, shown) in [
            (
                r#"{"id":"i","type":"command_execution","command":"bash -lc ls"}"#,
                "bash -lc ls",
            ),
            (
                r#"{"id":"i","type":"file_change","kind":"update","path":"crates/codex/src/args.rs"}"#,
                "crates/codex/src/args.rs",
            ),
            (
                r#"{"id":"i","type":"web_search","action":"search","query":"codex exec --json"}"#,
                "codex exec --json",
            ),
            (
                r#"{"id":"i","type":"mcp_tool_call","server":"kanban","tool":"post_comment"}"#,
                "kanban/post_comment",
            ),
            (
                r#"{"id":"i","type":"todo_list","items":[{"text":"a"},{"text":"b"}]}"#,
                "2 items",
            ),
            (
                r#"{"id":"i","type":"some_future_item","detail":"whatever"}"#,
                "whatever",
            ),
            (r#"{"id":"i","type":"some_future_item","n":3}"#, "…"),
        ] {
            let item: Item = serde_json::from_str(item).unwrap();
            assert_eq!(tool_arg(&item), shown, "{}", item.kind);
        }
    }

    #[test]
    fn the_locators_read_the_stream() {
        // (stdout lines, `final_message`, `terminal_event`, `thread_id`).
        type Case<'a> = (
            Vec<&'a str>,
            Option<&'a str>,
            Option<&'a str>,
            Option<&'a str>,
        );
        let thread = Some("0199a213-81c0-7800-8aa1-bbab2a035a53");
        let first = r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"looking…"}}"#;
        let last = r#"{"type":"item.completed","item":{"id":"item_5","type":"agent_message","text":"yes\n\nThe diff renames `ünï` — \"safe\" ✓"}}"#;
        let command = r#"{"type":"item.completed","item":{"id":"item_4","type":"command_execution","command":"bash -lc ls","aggregated_output":"a.rs\n","exit_code":0,"status":"completed"}}"#;
        let error = r#"{"type":"error","message":"boom"}"#;
        let no_thread = r#"{"type":"thread.started","thread_id":""}"#;
        let cases: Vec<Case<'_>> = vec![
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
            let stdout = lines.iter().fold(String::new(), |mut out, l| {
                let _ = writeln!(out, "{l}");
                out
            });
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
            (message_start.to_owned(), at(0, 1), vec![]),
            (reasoning_start.to_owned(), at(0, 1), vec![]),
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
            // The completed message is what the agent said, and no node.
            (
                ITEM_COMPLETED.to_owned(),
                at(1, 600),
                vec![TraceEvent::Said {
                    parent: Some(7),
                    text: "…".into(),
                }],
            ),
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
    fn each_completed_agent_message_is_said_on_the_agents_node() {
        let mut state = StreamState::new(Some(7), ids());
        let said = |text: &str| TraceEvent::Said {
            parent: Some(7),
            text: text.into(),
        };
        // Whole, wide and multi-line, with what a JSON string escapes.
        let message = r#"{"type":"item.completed","item":{"id":"item_5","type":"agent_message","text":"yes\n\nThe diff renames `ünï` — \"safe\" ✓ 日本"}}"#;
        assert_eq!(
            state.feed(message, at(0, 0)).1,
            [said("yes\n\nThe diff renames `ünï` — \"safe\" ✓ 日本")]
        );
        // A started message is not yet said, so nothing is said twice; reasoning is private;
        // a message with no text, or blank, says nothing.
        let started = r#"{"type":"item.started","item":{"id":"item_6","type":"agent_message","status":"in_progress"}}"#;
        let reasoning =
            r#"{"type":"item.completed","item":{"id":"r1","type":"reasoning","text":"thinking"}}"#;
        let bare = r#"{"type":"item.completed","item":{"id":"item_7","type":"agent_message"}}"#;
        let blank = r#"{"type":"item.completed","item":{"id":"item_8","type":"agent_message","text":" \n"}}"#;
        for line in [started, reasoning, bare, blank] {
            assert_eq!(state.feed(line, at(0, 1)).1, [], "{line}");
        }
        // The message leaves no line for the log, and an agent with no node says it under none.
        let (raw, events) = StreamState::new(None, ids()).feed(message, at(0, 2));
        assert_eq!(raw, None);
        assert!(
            matches!(&events[..], [TraceEvent::Said { parent: None, .. }]),
            "{events:?}"
        );
    }

    const MISMATCH: &str = "Model metadata for `gpt-x` not found. Defaulting to fallback metadata.";

    /// A 0.154 run without credentials, rebuilt from codex's documented item shape: the
    /// model-mismatch warning arrives as a completed error item, then the turn fails.
    fn warned_run() -> [String; 4] {
        [
            THREAD_STARTED.to_owned(),
            r#"{"type":"turn.started"}"#.to_owned(),
            format!(
                r#"{{"type":"item.completed","item":{{"id":"item_0","type":"error","message":"{MISMATCH}"}}}}"#
            ),
            r#"{"type":"turn.failed","error":{"message":"stream disconnected before completion"}}"#
                .to_owned(),
        ]
    }

    #[test]
    fn an_error_item_is_said_on_the_agents_node() {
        let run = warned_run();
        let mut state = StreamState::new(Some(7), ids());
        for line in [&run[0], &run[1], &run[3]] {
            assert_eq!(state.feed(line, at(0, 0)), (None, vec![]), "{line}");
        }
        // The warning alone is said, with `error:` and no raw line for the log.
        assert_eq!(
            state.feed(&run[2], at(0, 1)),
            (
                None,
                vec![TraceEvent::Said {
                    parent: Some(7),
                    text: format!("error: {MISMATCH}"),
                }]
            )
        );
        // No message, a message that is not a string and a blank one say nothing, and no
        // line is left for the log.
        for line in [
            r#"{"type":"item.completed","item":{"id":"e","type":"error"}}"#,
            r#"{"type":"item.completed","item":{"id":"e","type":"error","message":7}}"#,
            r#"{"type":"item.completed","item":{"id":"e","type":"error","message":" \n"}}"#,
        ] {
            assert_eq!(state.feed(line, at(0, 2)), (None, vec![]), "{line}");
        }
        // A started error item opens no node, so its completion leaves none open and is
        // still said once.
        let start = r#"{"type":"item.started","item":{"id":"e","type":"error","message":"x"}}"#;
        let done = r#"{"type":"item.completed","item":{"id":"e","type":"error","message":"x"}}"#;
        assert_eq!(state.feed(start, at(0, 3)), (None, vec![]));
        assert_eq!(
            state.feed(done, at(0, 4)),
            (
                None,
                vec![TraceEvent::Said {
                    parent: Some(7),
                    text: "error: x".to_owned(),
                }]
            )
        );
        assert!(state.open.is_empty());
    }

    #[test]
    fn an_error_item_shows_in_the_log() {
        use afkd_engine::narrate::{Level, Tree};

        let mut state = StreamState::new(None, ids());
        let mut tree = Tree::new("run", Level::Every, 200);
        let rendered: Vec<String> = warned_run()
            .iter()
            .flat_map(|line| state.feed(line, at(0, 0)).1)
            .flat_map(|event| tree.render(&event))
            .map(|line| line.text)
            .collect();
        assert_eq!(rendered, ["run", format!("  error: {MISMATCH}").as_str()]);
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
            (bare.to_owned(), NodeStatus::Ok, None),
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
