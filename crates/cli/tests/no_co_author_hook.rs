//! The co-author contract: **a Claude Code session started in the repo commits and writes
//! pull requests with no co-author trailer**, in afkd's worktree and in the plugins' alike.
//!
//! The project's `.claude/settings.json` holds every such session to it. It turns off the
//! attribution Claude Code adds by default, and it runs `tools/no-co-author` before every tool
//! call, since a session that reads `git log` copies the trailer from older commits whatever
//! the setting says. The file is tracked, so every worktree cut from `origin/master` carries
//! it, and a session reads it from its working directory, the worktree. Each hook case runs
//! the real script on a payload shaped as Claude Code hands it one.
//!
//! No line here spells the trailer: the hook it tests, and the user's own beside it, refuse a
//! tool call that writes one, so the key is put together at run time.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};

/// The trailer's key, in the case Claude Code writes it.
const KEY: &str = concat!("Co-Authored", "-By");

/// The repo root, reached from this crate the way the `llms.txt` contract reaches it.
fn root() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
}

/// The project settings every session started in the repo reads.
fn settings() -> Value {
    let path = root().join(".claude/settings.json");
    let text = std::fs::read_to_string(&path).expect("read .claude/settings.json");
    serde_json::from_str(&text).expect(".claude/settings.json is JSON")
}

/// Runs the hook with `stdin` as its input, as Claude Code runs a `PreToolUse` hook.
fn run_hook(stdin: &[u8]) -> Output {
    let mut child = Command::new(root().join("tools/no-co-author"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run tools/no-co-author");
    child
        .stdin
        .take()
        .expect("hook stdin")
        .write_all(stdin)
        .expect("write the hook input");
    child
        .wait_with_output()
        .expect("wait for tools/no-co-author")
}

/// Runs the hook on a pending call to `tool` with `input`.
fn judge(tool: &str, input: &Value) -> Output {
    let call = json!({
        "session_id": "22222222-2222-2222-2222-222222222222",
        "hook_event_name": "PreToolUse",
        "tool_name": tool,
        "tool_input": input,
    });
    run_hook(call.to_string().as_bytes())
}

fn assert_passes(tool: &str, input: &Value) {
    let out = judge(tool, input);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{tool} {input} was refused: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn assert_refused(tool: &str, input: &Value) {
    let out = judge(tool, input);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "{tool} {input} passed: {stderr}"
    );
    assert!(
        stderr.contains("co-author trailer") && stderr.contains("leave the line out"),
        "{tool} {input} was refused without its reason: {stderr}"
    );
}

/// A commit message with a body, ending on the trailer, as a session writes one.
fn message_with_trailer() -> String {
    format!(
        "feat(linear): a comment names the run that posted it\n\n\
         The thread reads which attempt spoke.\n\n{KEY}: Claude Opus 5.5\n"
    )
}

#[test]
fn the_project_settings_turn_off_attribution() {
    let settings = settings();
    assert_eq!(
        settings["attribution"],
        json!({ "commit": "", "pr": "" }),
        "{settings}"
    );
}

#[test]
fn every_tool_call_runs_the_hook() {
    let settings = settings();
    let command = "\"$CLAUDE_PROJECT_DIR\"/tools/no-co-author";
    let entries = settings["hooks"]["PreToolUse"]
        .as_array()
        .expect("hooks.PreToolUse is a list");
    let wired = entries.iter().any(|entry| {
        entry["matcher"] == "*"
            && entry["hooks"].as_array().is_some_and(|hooks| {
                hooks
                    .iter()
                    .any(|hook| hook["type"] == "command" && hook["command"] == command)
            })
    });
    assert!(
        wired,
        "no PreToolUse entry runs {command} on every tool: {settings}"
    );
    assert!(
        root().join("tools/no-co-author").is_file(),
        "the hook the settings run is missing"
    );
}

#[test]
fn a_call_that_writes_the_trailer_is_refused() {
    let heredoc = format!(
        "cd \"$AFKD_PLUGINS\" && git commit -F - <<'EOF'\n{}EOF",
        message_with_trailer()
    );
    let flag = format!(
        "git commit -m 'fix: a lane is freed' --trailer \"{}=Claude\"",
        KEY.to_lowercase()
    );
    for (tool, input) in [
        ("Bash", json!({ "command": heredoc })),
        // A trailer flag, in any case.
        ("Bash", json!({ "command": flag })),
        // A message file, or an edit of one.
        (
            "Write",
            json!({ "file_path": "/tmp/afkd/msg.txt", "content": message_with_trailer() }),
        ),
        (
            "Edit",
            json!({
                "file_path": "/tmp/afkd/msg.txt",
                "old_string": "The thread reads which attempt spoke.\n",
                "new_string": message_with_trailer(),
            }),
        ),
        // Nested in a later edit.
        (
            "MultiEdit",
            json!({
                "file_path": "/tmp/afkd/msg.txt",
                "edits": [
                    { "old_string": "a", "new_string": "b" },
                    { "old_string": "c", "new_string": message_with_trailer() },
                ],
            }),
        ),
    ] {
        assert_refused(tool, &input);
    }
}

#[test]
fn a_call_that_writes_no_trailer_passes() {
    let mention = format!("echo 'leave out the co-author trailer, the {KEY} line'");
    for (tool, input) in [
        // An edit that takes the trailer out.
        (
            "Edit",
            json!({
                "file_path": "/tmp/afkd/msg.txt",
                "old_string": message_with_trailer(),
                "new_string": "feat(linear): a comment names the run that posted it\n",
            }),
        ),
        // A call that names the trailer, and one that reads history.
        ("Bash", json!({ "command": mention })),
        (
            "Bash",
            json!({ "command": "git -C \"$AFKD_PLUGINS\" log -3 --format='%B---'" }),
        ),
    ] {
        assert_passes(tool, &input);
    }
}

#[test]
fn input_that_is_not_json_is_a_fault_not_a_refusal() {
    let out = run_hook(b"not json");
    assert_eq!(out.status.code(), Some(1), "not JSON was not a fault");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not JSON"),
        "the fault says nothing: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
