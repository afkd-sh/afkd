//! End-to-end test for the settings a call to an agent sets for itself (lang-v2 §9.3),
//! through the real binary.
//!
//! A service calls a claude session and a codex agent and session, each once with `model`
//! and `effort` of its own and then once without. Fake `claude` and `codex` lead the child's
//! `PATH` and record the argv of each launch; the test reads them back: the call that sets
//! them launches with them, and the next launches with the agent's own. The claude stub
//! remembers the conversations it minted, as the real CLI does, and the codex stub replays
//! the documented `--json` stream, so a later call on a session resumes the conversation the
//! first one started, and both replies name it.
//!
//! Hermetic like the other vendor e2e suites: no real agent CLI runs, and the config's
//! sentinel guard makes only the first run do work.

use std::path::Path;
use std::time::Duration;

use common::*;

mod common;

/// What the run writes once its sends are done.
const DONE: &str = "done.marker";

/// Where the run writes its replies' `session`s, one pair to a line.
const SESSIONS: &str = "sessions.txt";

/// The thread id the codex stub reports, from the vendor's documented sample.
const THREAD: &str = "0199a213-81c0-7800-8aa1-bbab2a035a53";

/// A config whose one run, in `work`, calls each agent with settings of its own, then
/// without, and writes the replies' `session`s.
fn config(work: &Path) -> String {
    format!(
        r#"import "core"; import "service:interval"; import "agent:claude"; import "agent:codex"

coder :: claude.agent(model="sonnet", effort=.medium, timeout=5m)
reviewer :: codex.agent(model="gpt-5.1-codex", effort=.low, timeout=5m)

worker :: service(interval) {{
  every     100ms
  work_dir  "{work}"
  keep_runs always

  on_run proc(run: core.Run) {{
    if sh("test ! -f {DONE}").error == nil {{
      chat := claude.session(coder)
      a := chat("first — 一 ✓", model="opus", effort=.high)
      if a.error != nil {{ fail(a.error.message) }}
      b := chat("second")
      if b.error != nil {{ fail(b.error.message) }}
      c := reviewer("third", model="gpt-5.1-codex-mini", effort=.xhigh)
      if c.error != nil {{ fail(c.error.message) }}
      d := reviewer("fourth")
      if d.error != nil {{ fail(d.error.message) }}
      notes := codex.session(reviewer, key="notes — メモ")
      e := notes("fifth", effort=.high)
      if e.error != nil {{ fail(e.error.message) }}
      f := notes("sixth")
      if f.error != nil {{ fail(f.error.message) }}
      $ echo #{{a.session}} #{{b.session}} >> {SESSIONS}
      $ echo #{{e.session}} #{{f.session}} >> {SESSIONS}
      $ touch {DONE}
    }}
  }}
}}
"#,
        work = work.display(),
    )
}

/// A fake `claude` that answers `--version` for the readiness probe, then records its argv
/// into `log`. It mints the conversation a `--session-id` names, resumes only one it
/// minted, and misses any other with the CLI's own marker.
fn claude_stub(dir: &Path, log: &Path) {
    let minted = dir.join("minted");
    let envelope = r#"{"type":"result","subtype":"success","is_error":false,"result":"one line","num_turns":1}"#;
    write_executable(
        &dir.join("claude"),
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "afkd-stub-claude 0.0.0"; exit 0; fi
printf '%s\n' "$*" >> '{log}'
known=$(cat '{minted}' 2>/dev/null)
prev=''
for a in "$@"; do
  case "$prev" in
    --resume)
      case "
$known
" in
        *"
$a
"*) printf '%s\n' '{envelope}'; exit 0 ;;
      esac
      echo 'No conversation found with session ID: x' >&2; exit 1 ;;
    --session-id) echo "$a" >> '{minted}' ;;
  esac
  prev="$a"
done
printf '%s\n' '{envelope}'
"#,
            log = log.display(),
            minted = minted.display(),
        ),
    );
}

/// A fake `codex` that answers `--version`, then records its argv into `log` and replays
/// the documented event stream of a finished turn.
fn codex_stub(dir: &Path, log: &Path) {
    let started = format!(r#"{{"type":"thread.started","thread_id":"{THREAD}"}}"#);
    let message = r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"looks right — 良い"}}"#;
    let completed = r#"{"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122,"reasoning_output_tokens":0}}"#;
    write_executable(
        &dir.join("codex"),
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-codex 0.0.0\"; exit 0; fi\n\
             printf '%s\\n' \"$*\" >> '{log}'\n\
             printf '%s\\n' '{started}' '{message}' '{completed}'\n",
            log = log.display(),
        ),
    );
}

/// The value after flag `flag` in the argv line `line`.
fn value_after<'a>(line: &'a str, flag: &str) -> Option<&'a str> {
    let mut words = line.split(' ');
    words.find(|word| *word == flag)?;
    words.next()
}

/// The model and the effort a claude launch's argv `line` names.
fn claude_flags(line: &str) -> (Option<&str>, Option<&str>) {
    (value_after(line, "--model"), value_after(line, "--effort"))
}

/// The model and the effort a codex launch's argv `line` names.
fn codex_flags(line: &str) -> (Option<&str>, Option<&str>) {
    let effort = line
        .split(' ')
        .find_map(|word| word.strip_prefix("model_reasoning_effort="));
    (value_after(line, "--model"), effort)
}

#[test]
fn a_call_launches_with_its_own_model_and_effort_and_the_next_with_the_agents() {
    let dir = dir_with_config("");
    let work = dir.path().join("作業 ✓");
    std::fs::create_dir_all(&work).expect("mk the work dir");
    let stubs = tempfile::TempDir::new().expect("tempdir for the fake CLIs");
    let (claude_log, codex_log) = (dir.path().join("claude.log"), dir.path().join("codex.log"));
    claude_stub(stubs.path(), &claude_log);
    codex_stub(stubs.path(), &codex_log);
    std::fs::write(daemon_afkd(dir.path()), config(&work)).expect("write config");

    let host_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{host_path}", stubs.path().display());
    let child = spawn_headless_with_env(dir.path(), &[], &[("PATH", &path)]);
    let appeared = wait_for(&work.join(DONE), Duration::from_secs(30));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        appeared,
        "the run never finished; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    // claude: the first call resumes, misses and mints the conversation, with its own model
    // and effort; the second resumes it with the agent's.
    let claude = std::fs::read_to_string(&claude_log).expect("the fake claude was launched");
    let launches: Vec<&str> = claude.lines().collect();
    assert_eq!(launches.len(), 3, "a miss, a mint, a resume: {launches:?}");
    let flags = claude_flags;
    assert_eq!(
        flags(launches[0]),
        (Some("opus"), Some("high")),
        "{launches:?}"
    );
    assert_eq!(
        flags(launches[1]),
        (Some("opus"), Some("high")),
        "{launches:?}"
    );
    assert_eq!(
        flags(launches[2]),
        (Some("sonnet"), Some("medium")),
        "{launches:?}"
    );
    assert!(launches[1].ends_with("-- first — 一 ✓"), "{}", launches[1]);
    let minted = value_after(launches[1], "--session-id").expect("the mint names its id");
    assert_eq!(
        value_after(launches[2], "--resume"),
        Some(minted),
        "{launches:?}"
    );

    // codex: each call that sets them launches with them, the next with the agent's own,
    // and the session's second call resumes the thread its first started.
    let codex = std::fs::read_to_string(&codex_log).expect("the fake codex was launched");
    let launches: Vec<&str> = codex.lines().collect();
    assert_eq!(launches.len(), 4, "{launches:?}");
    let flags = codex_flags;
    assert_eq!(
        flags(launches[0]),
        (Some("gpt-5.1-codex-mini"), Some("xhigh"))
    );
    assert_eq!(flags(launches[1]), (Some("gpt-5.1-codex"), Some("low")));
    assert_eq!(flags(launches[2]), (Some("gpt-5.1-codex"), Some("high")));
    assert_eq!(flags(launches[3]), (Some("gpt-5.1-codex"), Some("low")));
    assert!(!launches[2].contains("resume"), "{}", launches[2]);
    assert!(
        launches[3].starts_with(&format!("exec resume {THREAD} ")),
        "{}",
        launches[3]
    );

    // Each pair of replies names one conversation.
    let sessions = std::fs::read_to_string(work.join(SESSIONS)).expect("the run wrote them");
    let pairs: Vec<Vec<&str>> = sessions.lines().map(|l| l.split(' ').collect()).collect();
    assert_eq!(pairs.len(), 2, "{sessions}");
    assert_eq!(pairs[0], [minted, minted], "{sessions}");
    assert_eq!(pairs[1], [THREAD, THREAD], "{sessions}");
}
