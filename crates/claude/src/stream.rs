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
//!
//! Both are total functions over `&str`, unit-tested with no sink and no process;
//! the effectful drain that calls them lives in [`crate::worker`].

use serde::Deserialize;
use serde_json::Value;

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
    },
    User {
        message: Message,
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
        name: String,
        #[serde(default)]
        input: Value,
    },
    ToolResult {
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
pub fn decode_event(line: &str) -> Vec<String> {
    let trimmed = line.trim_end_matches(['\n', '\r']);
    match serde_json::from_str::<Frame>(trimmed) {
        Ok(Frame::Assistant { message } | Frame::User { message }) => {
            message.content.iter().filter_map(render_block).collect()
        }
        Ok(_) => Vec::new(),
        // Unparseable (not JSON): keep the line raw so the event is never lost.
        Err(_) => vec![trimmed.to_string()],
    }
}

/// Render one content block, or `None` for a block that should stay silent.
fn render_block(block: &Block) -> Option<String> {
    match block {
        Block::Text { text } => Some(text.clone()),
        Block::ToolUse { name, input } => Some(format!("tool: {name}({})", tool_arg(name, input))),
        Block::ToolResult { content } => Some(format!("tool result: {}", flatten_result(content))),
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

/// Locate the terminal `{"type":"result"}` envelope in a `stream-json` `stdout`:
/// the **last** line that parses as JSON with `type == "result"`, returned for the
/// unchanged [`crate::worker::classify`] to read. `None` when the stream produced
/// no result line (a run that never finished), which the caller maps to the same
/// empty-input arm `classify` already treats as `NoReply`. The result line no
/// longer prints to the log (ADR-0035 amendment), but the raw bytes it is scanned
/// from are still accumulated, so this keeps working unchanged.
pub fn result_envelope(stdout: &str) -> Option<&str> {
    stdout.lines().rev().find(|line| {
        serde_json::from_str::<Value>(line.trim())
            .ok()
            .and_then(|v| v.get("type").and_then(Value::as_str).map(|t| t == "result"))
            .unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_assistant_text_block() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"X"}]}}"#;
        assert_eq!(decode_event(line), vec!["X".to_string()]);
    }

    #[test]
    fn decodes_a_bash_tool_use_keyed_on_command() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo check"}}]}}"#;
        assert_eq!(
            decode_event(line),
            vec!["tool: Bash(cargo check)".to_string()]
        );
    }

    #[test]
    fn decodes_a_read_tool_use_keyed_on_file_path() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"p"}}]}}"#;
        assert_eq!(decode_event(line), vec!["tool: Read(p)".to_string()]);
    }

    #[test]
    fn decodes_a_string_tool_result() {
        let line =
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"exit 0"}]}}"#;
        assert_eq!(decode_event(line), vec!["tool result: exit 0".to_string()]);
    }

    // An array-shaped `tool_result` (as `Read`/`Grep` return) renders its text.
    #[test]
    fn decodes_an_array_shaped_tool_result() {
        let line = r#"{"type":"user","message":{"content":[{"type":"tool_result","content":[{"type":"text","text":"line one"}]}]}}"#;
        assert_eq!(
            decode_event(line),
            vec!["tool result: line one".to_string()]
        );
    }

    // The four noise frames each render zero lines — pinned with real extra
    // fields (`subtype`, a `signature`) so the empty-struct-variant contract holds.
    #[test]
    fn system_frame_renders_nothing() {
        let line = r#"{"type":"system","subtype":"thinking_tokens","tokens":42}"#;
        assert_eq!(decode_event(line), Vec::<String>::new());
    }

    #[test]
    fn result_frame_renders_nothing() {
        // Reverses ADR-0035: the terminal envelope no longer prints (it is summarised
        // by the engine's `[OK] run_agent: …` line).
        let line = r#"{"type":"result","subtype":"success","is_error":false,"num_turns":3}"#;
        assert_eq!(decode_event(line), Vec::<String>::new());
    }

    #[test]
    fn rate_limit_event_frame_renders_nothing() {
        let line = r#"{"type":"rate_limit_event","retry_after":30}"#;
        assert_eq!(decode_event(line), Vec::<String>::new());
    }

    #[test]
    fn thinking_block_renders_nothing() {
        // The 23-per-run leak: an empty `thinking` field plus a base64 `signature`.
        let line = r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"","signature":"AAAABBBB"}]}}"#;
        assert_eq!(decode_event(line), Vec::<String>::new());
    }

    // Multi-block turns render the text/tool lines and never any JSON.
    #[test]
    fn multi_block_thinking_then_text_renders_only_the_text() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"","signature":"S"},{"type":"text","text":"hello"}]}}"#;
        let out = decode_event(line);
        assert_eq!(out, vec!["hello".to_string()]);
        assert!(out.iter().all(|l| !l.contains('{')));
    }

    #[test]
    fn multi_block_text_then_tool_use_renders_both() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"running"},{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}"#;
        let out = decode_event(line);
        assert_eq!(
            out,
            vec!["running".to_string(), "tool: Bash(ls)".to_string()]
        );
        assert!(out.iter().all(|l| !l.contains('{')));
    }

    // The tools that used to leak now each render a `tool: …` line, no JSON.
    // This inverts the former `tool_use_with_no_known_input_field_falls_back_to_raw`.
    #[test]
    fn grep_tool_use_renders_its_pattern() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Grep","input":{"pattern":"x"}}]}}"#;
        let out = decode_event(line);
        assert_eq!(out, vec!["tool: Grep(x)".to_string()]);
        assert!(out.iter().all(|l| !l.contains('{')));
    }

    #[test]
    fn grep_tool_use_joins_pattern_and_path() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Grep","input":{"pattern":"x","path":"src"}}]}}"#;
        assert_eq!(decode_event(line), vec!["tool: Grep(x src)".to_string()]);
    }

    #[test]
    fn glob_task_webfetch_render_their_arg() {
        let glob = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Glob","input":{"pattern":"**/*.rs"}}]}}"#;
        assert_eq!(decode_event(glob), vec!["tool: Glob(**/*.rs)".to_string()]);
        let task = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Task","input":{"description":"do it"}}]}}"#;
        assert_eq!(decode_event(task), vec!["tool: Task(do it)".to_string()]);
        let fetch = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"WebFetch","input":{"url":"http://x"}}]}}"#;
        assert_eq!(
            decode_event(fetch),
            vec!["tool: WebFetch(http://x)".to_string()]
        );
    }

    #[test]
    fn todo_write_renders_the_item_count() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"TodoWrite","input":{"todos":[{"content":"a"},{"content":"b"}]}}]}}"#;
        assert_eq!(
            decode_event(line),
            vec!["tool: TodoWrite(2 items)".to_string()]
        );
    }

    #[test]
    fn unknown_tool_renders_its_first_string_input() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__foo__bar","input":{"query":"hi"}}]}}"#;
        let out = decode_event(line);
        assert_eq!(out, vec!["tool: mcp__foo__bar(hi)".to_string()]);
        assert!(out.iter().all(|l| !l.contains('{')));
    }

    #[test]
    fn unknown_tool_with_no_string_input_renders_an_ellipsis() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Foo","input":{"n":1}}]}}"#;
        let out = decode_event(line);
        assert_eq!(out, vec!["tool: Foo(…)".to_string()]);
        assert!(out.iter().all(|l| !l.contains('{')));
    }

    // A line that is not JSON still survives raw — the one fallback that stays.
    #[test]
    fn unparseable_junk_falls_back_to_raw_trimmed() {
        assert_eq!(
            decode_event("not json at all\n"),
            vec!["not json at all".to_string()]
        );
    }

    // A future/unknown frame type is ignored, not dumped.
    #[test]
    fn unknown_frame_type_renders_nothing() {
        let line = r#"{"type":"some_new_frame","payload":{"a":1}}"#;
        assert_eq!(decode_event(line), Vec::<String>::new());
    }

    #[test]
    fn result_envelope_finds_the_last_result_line() {
        let stdout = concat!(
            r#"{"type":"system","subtype":"init"}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#,
            "\n",
            r#"{"type":"result","subtype":"success","is_error":false,"num_turns":2}"#,
            "\n",
        );
        let envelope = result_envelope(stdout).expect("a result line is present");
        assert!(envelope.contains(r#""type":"result""#));
        assert!(envelope.contains(r#""num_turns":2"#));
    }

    #[test]
    fn result_envelope_is_none_without_a_result_line() {
        let stdout = concat!(
            r#"{"type":"system","subtype":"init"}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#,
            "\n",
        );
        assert_eq!(result_envelope(stdout), None);
    }

    #[test]
    fn result_envelope_returns_the_last_of_several() {
        // A defensive case: should two result lines appear, the terminal one wins.
        let stdout = concat!(
            r#"{"type":"result","subtype":"error","is_error":true}"#,
            "\n",
            r#"{"type":"result","subtype":"success","is_error":false}"#,
            "\n",
        );
        assert_eq!(
            result_envelope(stdout),
            Some(r#"{"type":"result","subtype":"success","is_error":false}"#)
        );
    }
}
