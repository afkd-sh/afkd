//! The wait contract: **inside a run of afkd's pipeline, no Bash call waits on a process by
//! `pgrep -f` or `pkill -f`**. The Bash tool runs such a loop in a shell whose own command line
//! holds the pattern, so the match never goes away and the call holds until its hour runs out.
//!
//! The project's `.claude/settings.json` runs `tools/no-pgrep-wait` before every Bash call of a
//! session started in the repo. Inside a run, where `AFKD_SCRATCH_DIR` is set, it refuses a
//! command that runs `pgrep` or `pkill` with `-f` in any flag group or `--full`, and points at
//! the rule in `docs/agents/00-conventions.md`; in any other session it lets every call through.
//! Only the command itself counts: quoted text and heredoc bodies are not commands, so a grep for
//! the pattern or a commit message that names the rule passes, while a substitution inside double
//! quotes runs and counts. Each hook case runs the real script on a payload shaped as Claude Code
//! hands it one.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};

/// The stand-in scratch dir a run's agent environment holds.
const SCRATCH: &str = "/tmp/afkd/runs/afkd.develop/261108-153745-unit-1";

/// Waits that run until something kills them, each in a shape an agent writes.
const WAITS_THAT_NEVER_ENDED: [&str; 3] = [
    "while kill -0 $(pgrep -f 'tools/gate' | head -1) 2>/dev/null; do sleep 30; done; …",
    "for i in $(seq 1 110); do pgrep -f \"tools/bcx --warm\" >/dev/null || break; sleep 30; done",
    "for i in $(seq 1 55); do if ! pgrep -f \"tools/gate\" … || grep -qE '^gate: (green|ok)' …; \
     then break; fi; sleep 60; done",
];

/// Other commands that match by the full command line, in every spelling the hook reads.
const FULL_MATCHES: [&str; 9] = [
    "pgrep -af x",
    "pkill -f x",
    "pgrep --full x",
    "pgrep -fl x",
    "timeout 5 pgrep -f x",
    "nohup sh -c 'while pgrep -f x; do sleep 1; done' &",
    "# wait for the gate\n/usr/bin/pgrep -f tools/gate",
    // A substitution inside double quotes runs as one outside them does.
    "kill -0 \"$(pgrep -f tools/gate)\"",
    "echo \"`pgrep -f x`\"",
];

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

/// Runs the hook with `stdin` as its input, as Claude Code runs a `PreToolUse` hook, with
/// `AFKD_SCRATCH_DIR` set to `scratch` or, for `None`, unset: this suite itself may run inside
/// a run of afkd's pipeline.
fn run_hook(stdin: &[u8], scratch: Option<&str>) -> Output {
    let mut command = Command::new(root().join("tools/no-pgrep-wait"));
    match scratch {
        Some(dir) => command.env("AFKD_SCRATCH_DIR", dir),
        None => command.env_remove("AFKD_SCRATCH_DIR"),
    };
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run tools/no-pgrep-wait");
    child
        .stdin
        .take()
        .expect("hook stdin")
        .write_all(stdin)
        .expect("write the hook input");
    child
        .wait_with_output()
        .expect("wait for tools/no-pgrep-wait")
}

/// Runs the hook on a pending call to `tool` with `input`.
fn judge(tool: &str, input: &Value, scratch: Option<&str>) -> Output {
    let call = json!({
        "session_id": "33333333-3333-3333-3333-333333333333",
        "hook_event_name": "PreToolUse",
        "tool_name": tool,
        "tool_input": input,
    });
    run_hook(call.to_string().as_bytes(), scratch)
}

fn assert_passes(command: &str, scratch: Option<&str>) {
    let out = judge("Bash", &json!({ "command": command }), scratch);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{command:?} was refused: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn assert_refused(command: &str) {
    let out = judge("Bash", &json!({ "command": command }), Some(SCRATCH));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{command:?} passed: {stderr}");
    assert!(
        stderr.contains("never ends") && stderr.contains("docs/agents/00-conventions.md"),
        "{command:?} was refused without its reason: {stderr}"
    );
}

#[test]
fn every_bash_call_runs_the_hook() {
    let settings = settings();
    let command = "\"$CLAUDE_PROJECT_DIR\"/tools/no-pgrep-wait";
    let entries = settings["hooks"]["PreToolUse"]
        .as_array()
        .expect("hooks.PreToolUse is a list");
    let wired = entries.iter().any(|entry| {
        (entry["matcher"] == "Bash" || entry["matcher"] == "*")
            && entry["hooks"].as_array().is_some_and(|hooks| {
                hooks
                    .iter()
                    .any(|hook| hook["type"] == "command" && hook["command"] == command)
            })
    });
    assert!(
        wired,
        "no PreToolUse entry runs {command} on every Bash call: {settings}"
    );
    assert!(
        root().join("tools/no-pgrep-wait").is_file(),
        "the hook the settings run is missing"
    );
}

#[test]
fn the_hook_reaches_every_worktree() {
    // Exit 1 is git's "none of these is ignored": the hook rides every commit, so a worktree
    // cut from `origin/master` carries it.
    let out = Command::new("git")
        .args(["check-ignore", "tools/no-pgrep-wait"])
        .current_dir(root())
        .output()
        .expect("run git check-ignore");
    assert_eq!(
        out.status.code(),
        Some(1),
        "the hook is ignored: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_waits_that_never_ended_are_refused() {
    for command in WAITS_THAT_NEVER_ENDED {
        assert_refused(command);
    }
}

#[test]
fn every_full_flag_group_is_refused() {
    for command in FULL_MATCHES {
        assert_refused(command);
    }
}

#[test]
fn other_pgrep_calls_and_plain_commands_pass() {
    for command in [
        "pgrep -x afkd",
        "kill -0 \"$(cat PIDFILE)\"",
        "cargo test -p afkd --test cli_tests no_pgrep_wait_hook",
        "pgrep --list-full x",
        "pkill -HUP x",
        "pgrep -ufoo x",
        // The rule's own example, start, wait and stop.
        "setsid nohup sh -c 'CMD; echo \"EXIT=$?\"' > LOG 2>&1 & echo $! > PIDFILE",
        "for i in $(seq 1 120); do grep -q '^EXIT=' LOG && break; sleep 5; done; tail -n 5 LOG",
        "kill -- -\"$(cat PIDFILE)\"",
    ] {
        assert_passes(command, Some(SCRATCH));
    }
}

#[test]
fn a_mention_of_the_wait_passes() {
    assert_passes("grep -rn 'pgrep -f' docs/agents", Some(SCRATCH));
    assert_passes("git commit -m \"never wait by pgrep -f\"", Some(SCRATCH));
    assert_passes("echo \"pgrep -f is refused\"", Some(SCRATCH));
    assert_passes(
        "git commit -F - <<'EOF'\ndocs(agents): checks run in the foreground\n\n\
         An agent waits on a detached process by its pid file, never by:\n\
         pgrep -f tools/gate\nEOF",
        Some(SCRATCH),
    );
}

#[test]
fn outside_a_run_every_call_passes() {
    for command in WAITS_THAT_NEVER_ENDED.into_iter().chain(FULL_MATCHES) {
        assert_passes(command, None);
        assert_passes(command, Some(""));
    }
}

#[test]
fn another_tool_passes() {
    let out = judge(
        "Write",
        &json!({ "file_path": "/tmp/afkd/wait.sh", "content": "pgrep -f x\n" }),
        Some(SCRATCH),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "a Write was refused: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn input_that_is_not_json_is_a_fault_not_a_refusal() {
    let out = run_hook(b"not json", Some(SCRATCH));
    assert_eq!(out.status.code(), Some(1), "not JSON was not a fault");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not JSON"),
        "the fault says nothing: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
