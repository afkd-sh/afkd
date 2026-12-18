//! End-to-end tests for the **codex** worker provider, through the real binary.
//!
//! The hermetic suite must never invoke a real vendor agent — so, exactly as `e2e_pipeline.rs` does
//! for `claude`, a fake `codex` leads the child's `PATH`. That stub is the contract: it answers
//! `--version` (the readiness probe), asserts the run staged the agent's skill into **this run's**
//! `$CODEX_HOME`, runs the `@afkd/telegram` plugin's `send_message.py` from that staged path, and
//! replays the vendor's documented `--json` event stream verbatim, so `classify` → `Finished` and
//! the sequence proceeds.
//!
//! One leg: an interval trigger sends to a `codex.agent(…)` that reaches a staged skill,
//! whose message lands on the loopback bot — and the run's `run.log` / `trace.jsonl` carry
//! the agent's message under its line in the tree, its token-only end line, and a tool node.
//!
//! Hermetic + gated like the other e2e suites: every bot interaction goes through
//! `common::loopback`, the skill leg gates on `python3`, and the config uses the
//! sentinel-guard idiom so only the first run does work. The plugin is the stand-in
//! [`plant_telegram_plugin`] installs.

use std::time::Duration;

use crate::common::loopback::Loopback;
use crate::common::*;

/// The four documented `codex exec --json` event lines, copied character-for-character
/// from the vendor's sample — the same literals the provider crate's tests decode and
/// classify. The stub replays exactly these.
const THREAD_STARTED: &str =
    r#"{"type":"thread.started","thread_id":"0199a213-81c0-7800-8aa1-bbab2a035a53"}"#;
const ITEM_STARTED: &str = r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","status":"in_progress"}}"#;
const TURN_COMPLETED: &str = r#"{"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122,"reasoning_output_tokens":0}}"#;

/// The sample's `item.completed`, with its `"…"` body replaced by a realistic reply:
/// multi-line and wide/unicode, so the log assertion proves the prose reaches `run.log`
/// under the agent's line, one physical line each, rather than as one raw frame.
const ITEM_COMPLETED: &str = r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"デプロイ done\n  - commented on the issue\n  - nothing else touched"}}"#;

/// The message the stubbed agent's staged skill sends to the bot — the observable side
/// effect the pipeline test asserts. Spelled with no character the JSON body would
/// escape, so the loopback's body needle reads it verbatim.
const MESSAGE: &str = "codex-pipeline-reply-from-the-stub-agent";

/// Writes an executable `codex` stub into a fresh tempdir and returns the dir (kept
/// alive by the caller). `body` is appended after the `--version` answer, which every
/// stub owes the readiness probe.
fn stub_codex_dir(body: &str) -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().expect("tempdir for a stub codex");
    let codex = dir.path().join("codex");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-codex 0.0.0\"; exit 0; fi\n\
         {body}\n",
    );
    write_executable(&codex, script);
    dir
}

/// A loopback Telegram Bot API for the token `T`, accepting the `sendMessage` the
/// agent's staged skill makes.
fn bot() -> Loopback {
    Loopback::builder()
        .post(
            "/botT/sendMessage",
            r#"{"ok":true,"result":{"message_id":7}}"#,
        )
        .start()
}

/// A controlled `$HOME`/root tempdir seeded with an interval-triggered service whose
/// sentinel-guarded body sends to a **codex** agent naming the `@afkd/telegram` plugin's
/// skill, then touches the completion marker — so only the first run does work and the marker
/// means "the agent returned". The stand-in plugin is installed.
fn dir_for_pipeline() -> tempfile::TempDir {
    let dir = dir_with_config("");
    plant_telegram_plugin(dir.path());
    let config = format!(
        r#"import "afkd"; import "svc:interval"; import "ai:codex"

codexer :: agent(codex) {{
  timeout 5m
  model   "gpt-5.1-codex"
  effort  High
  skills  "@afkd/telegram/telegram"
}}

worker :: service(interval) {{
  every     100ms
  work_dir  "{root}"
  keep_runs Always
  jail      unconfined

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f done.marker") {{
      Ok(_) => {{
        _ = ask codexer("post the reply")
        $ touch done.marker
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#,
        root = dir.path().display(),
    );
    std::fs::write(daemon_afk(dir.path()), config).expect("write config");
    dir
}

#[test]
fn a_codex_agent_reaches_a_staged_skill_and_narrates_its_run() {
    // The whole chain through the real binary: the interval runs, the body sends to a
    // `codex.agent(…)`, the provider stages the agent's `@afkd/telegram/telegram` skill
    // into THIS run's codex home and names it on the spawn, and the stub — which refuses to
    // run unless `$CODEX_HOME/skills/afkd-telegram-telegram/SKILL.md` is really there —
    // invokes the staged `send_message.py`, which POSTs to the loopback bot. Then it
    // replays the documented event stream, so the run's `run.log` and `trace.jsonl`
    // show what an attached `afk top` would.
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let bot = bot();
    // (a) prove the staged skill is present in the run's own codex home — not merely
    // that the stub knew where a skill lived; (b) run it FROM that staged path;
    // (c) replay the documented stream.
    let stub = stub_codex_dir(&format!(
        "test -f \"$CODEX_HOME/skills/afkd-telegram-telegram/SKILL.md\" || {{ echo \"no staged skill under $CODEX_HOME\" 1>&2; exit 3; }}\n\
         \"{py}\" \"$CODEX_HOME/skills/afkd-telegram-telegram/send_message.py\" \"{MESSAGE}\" || exit 1\n\
         printf '%s\\n' '{THREAD_STARTED}' '{ITEM_STARTED}' '{ITEM_COMPLETED}' '{TURN_COMPLETED}'",
        py = python3_path().display(),
    ));
    let dir = dir_for_pipeline();

    let host_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{host_path}", stub.path().display());
    let child = spawn_headless_with_env(
        dir.path(),
        &[],
        &[
            ("PATH", &path),
            ("TELEGRAM_API_URL", bot.base_url()),
            ("TELEGRAM_BOT_TOKEN", "T"),
            ("TELEGRAM_CHAT_ID", "42"),
        ],
    );
    let appeared = wait_for(&dir.path().join(DONE), Duration::from_secs(20));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        appeared,
        "the codex run never completed; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    // The skill really ran, from the staged copy in the run's codex home.
    assert!(
        bot.saw_body("POST", "/sendMessage", &format!("\"text\": \"{MESSAGE}\"")),
        "the codex agent reached its staged skill, which POSTed the message"
    );

    // The log surface: the run's tree reaches `run.log` after its stamp and service label,
    // the decoded agent message one physical line each under the agent, the item as a tool
    // line, never a raw `{"type":` frame; and the agent's end line carries the token total
    // and the exec's one turn, with NO `$` cost — codex reports none, and the line must
    // still read cleanly.
    let logs: Vec<String> = run_logs(dir.path(), "worker")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    let log = logs.concat();
    let tree: Vec<&str> = log
        .lines()
        .filter_map(|line| line.split_once("[worker] ").map(|(_, rest)| rest))
        .collect();
    let at = |line: &str| {
        tree.iter()
            .position(|l| *l == line)
            .unwrap_or_else(|| panic!("no `{line}` in the tree:\n{log}"))
    };
    let (send, tool, said, last_said) = (
        at("  codexer  post the reply"),
        at("    command_execution  bash -lc ls"),
        at("    デプロイ done"),
        at("      - nothing else touched"),
    );
    assert!(
        send < tool && tool < said && said < last_said,
        "in the order it ran:\n{log}"
    );
    assert_eq!(
        tree[said + 1],
        "      - commented on the issue",
        "every physical line of a multi-line message is its own line:\n{log}"
    );
    assert_eq!(
        tree[at("on_run")..=at("on_run") + 1],
        ["on_run", "  $ test ! -f done.marker"]
    );
    assert!(
        !log.contains(r#"{"type":"turn.completed""#),
        "no raw event frame reaches the log:\n{log}"
    );
    let ok_line = tree
        .iter()
        .find(|l| l.starts_with("  codexer  done in "))
        .unwrap_or_else(|| panic!("no end line for the agent in:\n{log}"));
    // One `codex exec` is one turn; codex reports no cost, so none is shown.
    assert!(
        ok_line.ends_with("s, 1 turns, 24.9k tokens"),
        "the end line carries the turn and the token total, and no cost: {ok_line}"
    );
    for old in ["[OK]", "tool: ", "tool result", "run_agent", "tok "] {
        assert!(!log.contains(old), "{old} in:\n{log}");
    }

    // The tree surface: the started/completed item pair became a `Tool` node in the
    // run's trace, the same bytes an attached client folds.
    let traces: Vec<String> = run_traces(dir.path(), "worker")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    let trace = traces.concat();
    assert!(
        trace.contains("command_execution"),
        "the tool item is projected into the run tree:\n{trace}"
    );
}
