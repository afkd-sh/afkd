//! Pure `claude --output-format stream-json` rendering (the service-log overhaul).
//!
//! Under `stream-json` the CLI emits one JSON object per line — assistant turns,
//! tool calls, tool results, and the terminal `result` envelope — instead of the
//! single buffered envelope `--output-format json` produced. This module is the
//! vendor-specific, **pure** half of streaming those events into the readable log:
//!
//! - [`decode_event`] renders one event line to one human-readable line, falling
//!   back to the **raw JSON verbatim** for anything it does not recognize — so
//!   nothing is ever dropped or filtered (ADR-0035).
//! - [`result_envelope`] locates the terminal `{"type":"result"}` line in the JSONL
//!   stdout so the unchanged [`crate::worker::classify`] keeps its single-envelope
//!   contract.
//!
//! Both are total functions over `&str`, unit-tested with no sink and no process;
//! the effectful drain that calls them lives in [`crate::worker`].

use serde_json::Value;

/// Best-effort render of one `stream-json` event `line` to one readable line.
///
/// Recognized shapes (single-block `.message.content` only) decode to a terse line;
/// everything else — `system`/`init`, the `result` envelope, unknown types,
/// multi-block content, or an unparseable line — returns the trimmed input
/// **verbatim**, so the log never loses an event (ADR-0035). The returned string
/// carries no trailing newline; the drain frames each physical line itself.
pub fn decode_event(line: &str) -> String {
    let trimmed = line.trim_end_matches(['\n', '\r']);
    match serde_json::from_str::<Value>(trimmed) {
        Ok(value) => decode_value(&value).unwrap_or_else(|| trimmed.to_string()),
        // Unparseable (not JSON): dump the line raw.
        Err(_) => trimmed.to_string(),
    }
}

/// Try to render a parsed event, returning `None` for any shape that should fall
/// back to raw passthrough. Only single-element `.message.content` arrays with a
/// recognized block shape decode; this keeps the decoder small and honest.
fn decode_value(value: &Value) -> Option<String> {
    let kind = value.get("type")?.as_str()?;
    let block = single_content_block(value)?;
    let block_type = block.get("type")?.as_str()?;
    match (kind, block_type) {
        ("assistant", "text") => block.get("text")?.as_str().map(ToString::to_string),
        ("assistant", "tool_use") => {
            let name = block.get("name")?.as_str()?;
            // Key the rendered argument on field presence — `command` (Bash) then
            // `file_path` (Read) — so it generalizes beyond the two named tools while
            // matching them exactly; an unknown input shape falls through to raw.
            let input = block.get("input")?;
            let arg = input
                .get("command")
                .and_then(Value::as_str)
                .or_else(|| input.get("file_path").and_then(Value::as_str))?;
            Some(format!("tool: {name}({arg})"))
        }
        ("user", "tool_result") => block
            .get("content")?
            .as_str()
            .map(|c| format!("tool result: {c}")),
        _ => None,
    }
}

/// The lone block of a `.message.content` array, or `None` when the field is
/// absent, not an array, or not exactly one element long (multi-block content
/// falls back to raw passthrough).
fn single_content_block(value: &Value) -> Option<&Value> {
    let content = value.get("message")?.get("content")?.as_array()?;
    match content.as_slice() {
        [block] => Some(block),
        _ => None,
    }
}

/// Locate the terminal `{"type":"result"}` envelope in a `stream-json` `stdout`:
/// the **last** line that parses as JSON with `type == "result"`, returned for the
/// unchanged [`crate::worker::classify`] to read. `None` when the stream produced
/// no result line (a run that never finished), which the caller maps to the same
/// empty-input arm `classify` already treats as `NoReply`.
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
        assert_eq!(decode_event(line), "X");
    }

    #[test]
    fn decodes_a_bash_tool_use_keyed_on_command() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo check"}}]}}"#;
        assert_eq!(decode_event(line), "tool: Bash(cargo check)");
    }

    #[test]
    fn decodes_a_read_tool_use_keyed_on_file_path() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"p"}}]}}"#;
        assert_eq!(decode_event(line), "tool: Read(p)");
    }

    #[test]
    fn decodes_a_string_tool_result() {
        let line =
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"exit 0"}]}}"#;
        assert_eq!(decode_event(line), "tool result: exit 0");
    }

    #[test]
    fn system_init_line_falls_back_to_raw() {
        let line = r#"{"type":"system","subtype":"init","model":"opus"}"#;
        assert_eq!(decode_event(line), line);
    }

    #[test]
    fn result_envelope_line_falls_back_to_raw() {
        // The terminal envelope now appears raw in the log (ADR-0035 supersedes
        // ADR-0027's suppression of it).
        let line = r#"{"type":"result","subtype":"success","is_error":false}"#;
        assert_eq!(decode_event(line), line);
    }

    #[test]
    fn unknown_type_falls_back_to_raw() {
        let line = r#"{"type":"thinking","message":{"content":[{"type":"text","text":"hm"}]}}"#;
        assert_eq!(decode_event(line), line);
    }

    #[test]
    fn unparseable_junk_falls_back_to_raw_trimmed() {
        assert_eq!(decode_event("not json at all\n"), "not json at all");
    }

    #[test]
    fn multi_block_content_falls_back_to_raw() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]}}"#;
        assert_eq!(decode_event(line), line);
    }

    #[test]
    fn tool_use_with_no_known_input_field_falls_back_to_raw() {
        let line = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Grep","input":{"pattern":"x"}}]}}"#;
        assert_eq!(decode_event(line), line);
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
