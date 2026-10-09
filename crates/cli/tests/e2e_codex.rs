//! End-to-end tests for the **codex** worker provider, through the real binary.
//!
//! That stub is the contract: it answers `--version` (the readiness probe), asserts the
//! run staged the agent's skill into **this run's** `$CODEX_HOME`, runs the bundled
//! `telegram/send_message.py` from that staged path, and replays the vendor's
//! documented `--json` event stream verbatim, so `classify` → `Finished` and the
//! sequence proceeds.
//!
//! Four legs:
//!
//! 1. a codex agent's documented settings load and `afkd validate` accepts them;
//! 2. an unknown key is rejected with its source line and a did-you-mean hint;
//! 3. `afkd doctor` reports the `codex` CLI as a host need — failing when it is
//!    absent, passing when the stub is on `PATH`;
//! 4. an interval trigger sends to an `agent(codex)` that reaches a staged skill, whose
//!    message lands on the loopback bot — and the run's `run.log` / `trace.jsonl`
//!    carry the decoded agent message, the token-only `[OK]` line, and a tool node.
//!
//! Hermetic + gated like the other e2e suites: every bot interaction goes through
//! `common::loopback`, the skill leg gates on `python3`, and the config uses the
//! sentinel-guard idiom so only the first run does work.

mod common;

use std::path::Path;
use std::time::Duration;

use common::loopback::Loopback;
use common::*;

/// The four documented `codex exec --json` event lines, copied character-for-character
/// from the vendor's sample — the same literals the provider crate's tests decode and
/// classify. The stub replays exactly these.
const THREAD_STARTED: &str =
    r#"{"type":"thread.started","thread_id":"0199a213-81c0-7800-8aa1-bbab2a035a53"}"#;
const ITEM_STARTED: &str = r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","status":"in_progress"}}"#;
const TURN_COMPLETED: &str = r#"{"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122,"reasoning_output_tokens":0}}"#;

/// The sample's `item.completed`, with its `"…"` body replaced by a realistic reply:
/// multi-line and wide/unicode, so the log assertion proves the decoded prose reaches
/// `run.log` framed per physical line rather than as one raw frame.
const ITEM_COMPLETED: &str = r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"デプロイ done\n  - commented on the issue\n  - nothing else touched"}}"#;

/// The message the stubbed agent's staged skill sends to the bot — the observable side
/// effect the pipeline test asserts. Spelled with no character the urlencoded form body
/// would escape, so the loopback's body needle reads it verbatim.
const MESSAGE: &str = "codex-pipeline-reply-from-the-stub-agent";

/// The card's proposed agent shape, with every documented codex setting. A constant session
/// key is one conversation the service keeps, which v2 spells `session shared` (lang-v2 §9.4).
const CODEXER: &str = r#"codexer :: agent(codex) {
  timeout 20m
  model   "gpt-5.1-codex"
  effort  high
  session shared
}
"#;

/// A complete config wrapping `agent` beside an interval-triggered service that sends to it
/// — enough for `validate`/`doctor`, which never run. `agent` opens on line 3.
fn config_with(agent: &str) -> String {
    format!(
        "import \"core\"; import \"core:interval\"; import \"vendor:codex\"\n\n{agent}\ntick :: service(interval) {{\n  every 1h\n\n  \
         on_run(run: core.Run) {{\n    codexer <- \"go\"\n  }}\n}}\n"
    )
}

#[test]
fn a_codex_config_validates() {
    // The card's proposed shape loads and validates clean: `agent(codex)` routes to a
    // registered provider (it used to fault as an unknown kind), and each documented
    // setting is recognized.
    let dir = dir_with_config(&config_with(CODEXER));
    let out = run_subcommand(dir.path(), "validate");
    assert_eq!(
        out.status.code(),
        Some(0),
        "a codex agent must validate:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn an_unknown_codex_key_fails_validate_with_a_line_and_a_hint() {
    // A misspelling is rejected at load with the source line and a did-you-mean hint —
    // the codex kind's settings schema, reached through the real binary.
    let agent = "codexer :: agent(codex) {\n  modle \"gpt-5.1-codex\"\n}\n";
    let dir = dir_with_config(&config_with(agent));
    let out = run_subcommand(dir.path(), "validate");
    assert_ne!(out.status.code(), Some(0), "an unknown key must fault");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("unknown setting \"modle\" for agent(codex)"),
        "the bad key is named: {text}"
    );
    assert!(
        text.contains("hint: did you mean \"model\"?"),
        "the hint points at the real key: {text}"
    );
    assert!(
        text.contains("daemon.afkd:4:3: error:"),
        "the source line is reported: {text}"
    );
}

#[test]
fn a_claude_only_key_is_not_a_codex_setting() {
    // Codex has no per-tool rule grammar, so a key that is perfectly legal on a claude
    // agent is an unknown setting here — the card's "naming one is already an
    // unknown-setting error", proven against the binary rather than the unit table.
    let agent = "codexer :: agent(codex) {\n  deny [ \"Bash(git push *)\" ]\n}\n";
    let dir = dir_with_config(&config_with(agent));
    let out = run_subcommand(dir.path(), "validate");
    assert_ne!(out.status.code(), Some(0), "a claude-only key must fault");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("unknown setting \"deny\" for agent(codex)"),
        "the rejected key is named: {text}"
    );
    assert!(
        text.contains("note: deny is a setting of claude"),
        "the note says whose setting it is: {text}"
    );
}

/// Write an executable `codex` stub into a fresh tempdir and return the dir (kept
/// alive by the caller). `body` is appended after the `--version` answer, which every
/// stub owes the readiness probe.
fn stub_codex_dir(body: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().expect("tempdir for a stub codex");
    let codex = dir.path().join("codex");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-codex 0.0.0\"; exit 0; fi\n\
         {body}\n",
    );
    std::fs::write(&codex, script).expect("write stub codex");
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).expect("mark +x");
    dir
}

/// A `PATH` holding only `dir` plus the shell essentials, so a probe for `codex`
/// resolves exactly when the stub is there. `/usr/bin:/bin` keeps `sh`/`test` alive
/// for the guarded bodies without dragging in a host-installed vendor CLI.
fn controlled_path(dir: &Path) -> String {
    format!("{}:/usr/bin:/bin", dir.display())
}

#[test]
fn doctor_fails_when_codex_is_absent_and_passes_with_a_stub() {
    // The provider's host-readiness declaration, observed through the real `doctor`:
    // the same config twice, under two different `PATH`s. With a controlled `PATH`
    // holding no `codex`, doctor reports the CLI as a need and exits non-zero; add the
    // stub — which answers `--version` — and the same check passes.
    let dir = dir_with_config(&config_with(CODEXER));
    let empty = tempfile::TempDir::new().expect("an empty PATH dir");

    let absent = run_subcommand_with_env(
        dir.path(),
        "doctor",
        &[("PATH", &controlled_path(empty.path()))],
    );
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&absent.stdout),
        String::from_utf8_lossy(&absent.stderr)
    );
    assert!(
        text.contains("codex"),
        "doctor names the codex CLI as a host need: {text}"
    );
    assert_ne!(
        absent.status.code(),
        Some(0),
        "a missing codex CLI fails the gate: {text}"
    );

    let stub = stub_codex_dir("exit 0");
    let present = run_subcommand_with_env(
        dir.path(),
        "doctor",
        &[("PATH", &controlled_path(stub.path()))],
    );
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&present.stdout),
        String::from_utf8_lossy(&present.stderr)
    );
    assert_eq!(
        present.status.code(),
        Some(0),
        "a resolvable, runnable codex CLI passes the gate: {text}"
    );
}

/// A loopback Telegram Bot API for the token `T`, accepting the `sendMessage` the
/// agent's staged skill makes.
fn bot() -> Loopback {
    Loopback::builder()
        .post("/botT/sendMessage", r#"{"ok":true}"#)
        .start()
}

/// A controlled `$HOME`/root tempdir seeded with an interval-triggered service whose
/// sentinel-guarded body sends to a **codex** agent naming the bundled `telegram` skill, then
/// touches the completion marker — so only the first run does work and the marker means "the
/// agent returned".
fn dir_for_pipeline() -> tempfile::TempDir {
    let dir = dir_with_config("");
    let config = format!(
        r#"import "core"; import "core:interval"; import "vendor:codex"

codexer :: agent(codex) {{
  timeout 5m
  model   "gpt-5.1-codex"
  effort  high
  skills  [ "telegram" ]
}}

worker :: service(interval) {{
  every    100ms
  work_dir "{root}"

  on_run(run: core.Run) {{
    if sh("test ! -f done.marker").ok {{
      codexer <- "post the reply"
      $ touch done.marker
    }}
  }}
}}
"#,
        root = dir.path().display(),
    );
    std::fs::write(daemon_afkd(dir.path()), config).expect("write config");
    dir
}

#[test]
fn a_codex_agent_reaches_a_staged_skill_and_narrates_its_run() {
    // The whole chain through the real binary: the interval runs, the body sends to an
    // `agent(codex)`, the provider stages the agent's `telegram` skill into THIS
    // run's codex home and names it on the spawn, and the stub — which refuses to run
    // unless `$CODEX_HOME/skills/telegram/SKILL.md` is really there — invokes the staged
    // `send_message.py`, which POSTs to the loopback bot. Then it
    // replays the documented event stream, so the run's `run.log` and `trace.jsonl`
    // show what an attached `afkd top` would.
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let bot = bot();
    // (a) prove the staged skill is present in the run's own codex home — not merely
    // that the stub knew where a skill lived; (b) run it FROM that staged path;
    // (c) replay the documented stream.
    let stub = stub_codex_dir(&format!(
        "test -f \"$CODEX_HOME/skills/telegram/SKILL.md\" || {{ echo \"no staged skill under $CODEX_HOME\" 1>&2; exit 3; }}\n\
         \"{py}\" \"$CODEX_HOME/skills/telegram/send_message.py\" \"{MESSAGE}\" || exit 1\n\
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
            ("TELEGRAM_API_BASE", bot.base_url()),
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
        bot.saw_body("POST", "/sendMessage", &format!("text={MESSAGE}")),
        "the codex agent reached its staged skill, which POSTed the message"
    );

    let logs: Vec<String> = run_logs(dir.path(), "worker")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    let log = logs.concat();
    assert!(
        log.contains("デプロイ done"),
        "the decoded agent message reaches the service log:\n{log}"
    );
    assert!(
        log.contains("  - commented on the issue"),
        "every physical line of a multi-line message is framed:\n{log}"
    );
    assert!(
        log.contains("tool: command_execution(bash -lc ls)"),
        "the started item is narrated as a tool line:\n{log}"
    );
    assert!(
        !log.contains(r#"{"type":"turn.completed""#),
        "no raw event frame reaches the log:\n{log}"
    );
    let ok_line = log
        .lines()
        .find(|l| l.contains("[OK]") && l.contains("run_agent: codexer"))
        .unwrap_or_else(|| panic!("no [OK] run_agent line in:\n{log}"))
        .to_string();
    assert!(
        ok_line.contains("24885 tok"),
        "the [OK] line carries the token total: {ok_line}"
    );
    // One `codex exec` is one turn; codex reports no cost, so none is narrated.
    assert!(
        ok_line.contains("(1 turns, "),
        "the [OK] line counts the exec's one turn: {ok_line}"
    );
    assert!(
        !ok_line.contains('$'),
        "codex reports no cost, so none is narrated: {ok_line}"
    );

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
