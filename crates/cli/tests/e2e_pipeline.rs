//! End-to-end **trigger → agent → skill** pipeline tests: the one seam the rest of
//! the suite proves only in halves. `e2e_skills.rs` drives a bundled skill
//! *standalone*; the engine's fake-`Worker` unit tests (`interp-seam`) exercise
//! agent sends in-process. Nothing else spawns the real binary and watches a trigger
//! **run an agent that runs to completion and, through that agent, reaches a skill** —
//! because every runtime-registered worker provider spawns a real vendor binary (here
//! `claude`) the hermetic suite must never invoke.
//!
//! ## The stub-worker mechanism (a PATH stub, no source change)
//!
//! The default worker program is the literal `"claude"`, resolved by `PATH` through
//! the shared spawn chokepoint (`crates/claude/src/worker.rs`); there is no DSL/config
//! knob to change it, and a `#[cfg(test)]` worker kind is not compiled into the spawned
//! binary. So the only hermetic way to redirect an agent send through the real binary is
//! to place a fake `claude` first on the child's `PATH`. The stub answers `--version`
//! (the readiness-probe contract), runs the bundled `telegram/send_message.py` skill
//! against the loopback bot with the env the daemon's own environment carries, then
//! prints the terminal `stream-json` success envelope so `classify` → `Finished` → the
//! sequence proceeds. This reuses the real `ClaudeWorker` unchanged and touches no
//! source crate.
//!
//! ## Hermetic + gated
//!
//! Every bot interaction goes through `common::loopback` (the skill pointed at
//! `127.0.0.1:PORT` via its `TELEGRAM_API_BASE` seam); the agent side is the PATH stub —
//! no real `claude`, model, or network. Each test **gates on `python3`** (skips loudly
//! via [`python3_available`], the `e2e_skills` idiom) so a python-less CI image stays
//! green. As in the other e2e suites, the config uses the **sentinel-guard** idiom so
//! only the first run does work, invariant to how many times the interval runs.

mod common;

use std::path::Path;
use std::time::Duration;

use common::loopback::Loopback;
use common::*;

/// The terminal `claude` result envelope the stub prints on stdout — the same
/// literal `classify` maps to `Finished`, so the send proceeds to the next step.
const SUCCESS_ENVELOPE: &str =
    r#"{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":1}"#;

/// The message the stubbed agent's skill sends to the bot — the observable side effect
/// each test asserts. Spelled with no character the urlencoded form body would escape,
/// so the loopback's body needle reads it verbatim.
const MESSAGE: &str = "pipeline-reply-from-the-stub-agent";

/// A loopback Telegram Bot API for the token `T`, accepting the `sendMessage` the
/// agent's skill makes.
fn bot() -> Loopback {
    Loopback::builder()
        .post("/botT/sendMessage", r#"{"ok":true}"#)
        .start()
}

/// The config for an interval-triggered service rooted at `dir` whose `on_run` body is
/// `body` (already indented for the slot), beside a `poster :: agent(claude)` the PATH stub
/// stands in for.
fn pipeline_config(dir: &Path, body: &str) -> String {
    format!(
        r#"import "core"; import "core:interval"; import "vendor:claude"

poster :: agent(claude) {{
  timeout 5m
}}

worker :: service(interval) {{
  every    100ms
  work_dir "{root}"

  on_run(run: core.Run) {{
{body}  }}
}}
"#,
        root = dir.display(),
    )
}

/// A controlled `$HOME`/root tempdir seeded with a pipeline config built from its own
/// path (so markers/artifacts land in the service root).
fn dir_for_pipeline(body: &str) -> tempfile::TempDir {
    let dir = dir_with_config("");
    std::fs::write(daemon_afkd(dir.path()), pipeline_config(dir.path(), body))
        .expect("write pipeline config");
    dir
}

/// Write an executable `claude` shell stub into a fresh tempdir and return the dir
/// (kept alive by the caller). The stub answers `--version` cheaply (the readiness
/// probe's contract — only `doctor` exercises it, but it keeps the stub honest), then
/// runs the bundled `telegram/send_message.py` against the loopback bot using the
/// `TELEGRAM_*` env it inherits from the daemon, and finally prints the terminal
/// `stream-json` success envelope so `classify` → `Finished`. The interpreter and skill
/// are absolute paths interpolated by Rust; `message` is the fixed text.
/// It is not skills-aware (no `--plugin-dir`) — the agent declares no skill, so the
/// stub owns the skill invocation directly, which is enough to reach the bot.
fn stub_claude_dir(message: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().expect("tempdir for a stub claude");
    let claude = dir.path().join("claude");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         \"{py}\" \"{skill}\" \"{message}\" || exit 1\n\
         printf '%s\\n' '{envelope}'\n",
        py = python3_path().display(),
        skill = skill_path("telegram/send_message.py").display(),
        envelope = SUCCESS_ENVELOPE,
    );
    std::fs::write(&claude, script).expect("write stub claude");
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).expect("mark +x");
    dir
}

/// The run/observe/drain cycle with the stub `claude` leading the child's `PATH`:
/// spawn a bare `afkd`, wait for `sentinel`, drain on `SIGINT`, and assert the sentinel
/// appeared. `PATH` leads with `stub_dir` so `claude` resolves to the stub, and keeps
/// the inherited tail so the guarded body's `sh`/`test`/`touch`/`echo` still resolve;
/// the `TELEGRAM_*` trio points the skill at `bot`. No `common` signature change:
/// `spawn_headless_with_env` already overlays `extra_env` on the inherited env.
fn run_pipeline(
    dir: &Path,
    stub_dir: &Path,
    bot: &Loopback,
    sentinel: &str,
) -> std::process::Output {
    let host_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{host_path}", stub_dir.display());
    let child = spawn_headless_with_env(
        dir,
        &[],
        &[
            ("PATH", &path),
            ("TELEGRAM_API_BASE", bot.base_url()),
            ("TELEGRAM_BOT_TOKEN", "T"),
            ("TELEGRAM_CHAT_ID", "42"),
        ],
    );
    let appeared = wait_for(&dir.join(sentinel), Duration::from_secs(10));
    // `SIGINT` begins the graceful drain (ADR-0026); the supervisor drains → exit 0.
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        appeared,
        "sentinel `{sentinel}` never appeared; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The sentinel-guarded body that sends to the agent then touches the completion marker.
/// The marker is touched **after** the send returns, so once it exists the agent
/// (and thus the skill's message POST) has completed. Only the first run does work.
const SEND_BODY: &str = r#"    if sh("test ! -f done.marker").ok {
      poster <- "post the reply"
      $ touch done.marker
    }
"#;

/// Run → agent send → skill → bot write, end to end. The interval runs, the
/// `on_run` body sends to `poster`, and the stubbed agent reaches `send_message.py`,
/// which POSTs the message. Asserts the message landed (the POST body) — proving the
/// whole chain through the real binary.
#[test]
fn trigger_run_sends_to_an_agent_that_reaches_a_skill() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let bot = bot();
    let stub = stub_claude_dir(MESSAGE);
    let dir = dir_for_pipeline(SEND_BODY);

    let out = run_pipeline(dir.path(), stub.path(), &bot, DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        bot.saw_body("POST", "/sendMessage", &format!("text={MESSAGE}")),
        "the agent reached the skill, which POSTed the message to the bot"
    );
}

/// `Finished → Proceed` flows through the whole binary: the step **after**
/// the send runs. The body writes `after.txt` between the send and the marker;
/// its content only appears if the send proceeded (a fault would abort the body
/// before it). The runtime counterpart to the engine's finished-send-proceeds tests.
#[test]
fn an_agent_send_runs_to_completion_and_the_sequence_proceeds() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let bot = bot();
    let stub = stub_claude_dir(MESSAGE);
    let body = r#"    if sh("test ! -f done.marker").ok {
      poster <- "post the reply"
      $ echo proceeded > after.txt
      $ touch done.marker
    }
"#;
    let dir = dir_for_pipeline(body);

    let out = run_pipeline(dir.path(), stub.path(), &bot, DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "after.txt"),
        "proceeded",
        "the step after the send ran (Finished → Proceed through the binary)"
    );
    assert!(
        bot.saw_body("POST", "/sendMessage", &format!("text={MESSAGE}")),
        "the run genuinely reached the skill before proceeding"
    );
}
