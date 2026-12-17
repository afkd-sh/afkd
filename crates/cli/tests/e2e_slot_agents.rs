//! End-to-end local agents named by their slot (reference §5.4), through the real binary: a
//! service `ship` declares `critic :: agent(claude) { session Shared; timeout 5m }` in its
//! `on_run` and again in its post-run `on_done`, and each asks it a prompt of its own.
//!
//! The plugin, `@test/kanban`, hands over one unit for each daemon start. A fake `claude` on
//! the child's `PATH` appends each launch's argv to a log. The two critics are
//! `ship::on_run::critic` and `ship::on_done::critic`: the run's `run.log`, its trace and
//! `afk trace` show the first as an Agent node (the post-run hook keeps no run record of its
//! own), and each keeps a conversation of its own. A second daemon over the config rewritten
//! with `on_done` above `on_run` and a new `on_start` above both resumes both conversations,
//! and the new slot's critic starts one of its own. A config that declares `critic` twice in
//! one slot does not load.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::common::*;

/// `@test/kanban`'s proto 2 manifest: the handle type `Card`, and a claiming main trigger
/// kind `card` whose `on_run` is passed one, and whose post-run `on_done` is passed it and
/// the outcome too.
const MANIFEST: &str = r#"name = "@test/kanban"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-kanban"
exec = "afkd-kanban"

[[handle]]
name = "Card"
field = [ { name = "title", type = "str" } ]

[[kind]]
name = "card"
role = "trigger"
main = true
claims = true

  [[kind.setting]]
  name = "board"
  type = "str"
  required = true

  [[kind.slot]]
  name = "on_run"
  param = [ { name = "run", type = "afkd.Run" }, { name = "card", type = "Card" } ]

  [[kind.slot]]
  name = "on_done"
  when = "post"
  param = [
    { name = "run", type = "afkd.Run" },
    { name = "card", type = "Card" },
    { name = "outcome", type = "afkd.Outcome" },
  ]
"#;

/// The plugin's executable. Each start of it, which `hello` marks, is the daemon's own: it
/// counts the starts in `starts`, hands over one unit on its first `poll`, keyed by that
/// count, and is idle after. Everything else is ok.
fn exec(home: &Path) -> String {
    format!(
        r#"#!/bin/sh
dir='{dir}'
reply() {{ printf '%s\n' "$1"; }}
handed=0
while IFS= read -r request; do
  call=$(printf '%s\n' "$request" | sed -n 's/^{{"call":"\([a-z_]*\)".*/\1/p')
  case "$call" in
    hello)
      n=$(( $(cat "$dir/starts" 2>/dev/null || echo 0) + 1 ))
      echo "$n" > "$dir/starts"
      reply '{{"ok":true,"proto":2}}' ;;
    poll)
      if [ "$handed" = 0 ]; then
        handed=1
        n=$(cat "$dir/starts")
        reply "{{\"fire\":true,\"unit\":{{\"id\":\"u$n\",\"key\":\"kanban:u$n\"}}}}"
      else
        reply '{{"fire":false}}'
      fi ;;
    *) reply '{{"ok":true}}' ;;
  esac
done
"#,
        dir = home.display(),
    )
}

/// The prompt each slot's critic is asked, wide text each, and the first line of each.
const ASK_START: &str = "開始を確認 — start ✓";
const ASK_RUN: &str = "実行を審査 — run ✓";
const ASK_DONE: &str = "完了を審査 — done ✓";

/// A slot that declares `critic` and asks it `ask`.
fn slot(head: &str, ask: &str) -> String {
    format!(
        "  {head} {{\n    critic :: agent(claude) {{ session Shared; timeout 5m }}\n    _ = ask critic(\"{ask}\")\n  }}\n"
    )
}

fn on_start() -> String {
    slot("on_start proc()", ASK_START)
}

fn on_run() -> String {
    slot("on_run proc(run: afkd.Run, card: kanban.Card)", ASK_RUN)
}

fn on_done() -> String {
    slot(
        "on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome)",
        ASK_DONE,
    )
}

/// The config: `ship` of the plugin's kind with `slots`, in that order, as its slots.
fn config(slots: &[String]) -> String {
    format!(
        r#"import "afkd"; import "ai:claude"

import "@test/kanban"

ship :: service(kanban) {{
  board        "https://kanban.example/b/42/看板"
  every        100ms
  max_attempts 1
  keep_runs    Always
  jail         unconfined

{}}}
"#,
        slots.concat()
    )
}

/// A fake `claude` that answers `--version` for the readiness probe, then appends each
/// launch's argv to `log`, one line each, and finishes.
fn claude_stub(dir: &Path, log: &Path) {
    let envelope =
        r#"{"type":"result","subtype":"success","is_error":false,"result":"fine","num_turns":1}"#;
    write_executable(
        &dir.join("claude"),
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
             printf '%s\\n' \"$*\" >> '{log}'\n\
             printf '%s\\n' '{envelope}'\n",
            log = log.display(),
        ),
    );
}

/// The lines the fake `claude` logged, one per launch, in order.
fn launches(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The session id of the launch that asked `prompt`: what `--resume` or `--session-id`
/// names.
fn session_of(launches: &[String], prompt: &str) -> String {
    let line = launches
        .iter()
        .find(|line| line.ends_with(&format!("-- {prompt}")))
        .unwrap_or_else(|| panic!("no launch asked `{prompt}`: {launches:#?}"));
    let words: Vec<&str> = line.split(' ').collect();
    let at = words
        .iter()
        .position(|word| matches!(*word, "--resume" | "--session-id"))
        .unwrap_or_else(|| panic!("no session on `{line}`"));
    words[at + 1].to_owned()
}

/// Runs a daemon over `dir` until the fake `claude` has been launched `count` times in all,
/// then drains it. Returns the launches.
fn run_daemon(dir: &Path, path: &str, log: &Path, count: usize) -> Vec<String> {
    let daemon = spawn_headless_with_env(dir, &[], &[("PATH", path)]);
    let deadline = Instant::now() + Duration::from_secs(60);
    while launches(log).len() < count && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(20));
    let said = String::from_utf8_lossy(&out.stderr);
    let logged = launches(log);
    assert_eq!(
        out.status.code(),
        Some(0),
        "graceful drain exits 0:\n{said}"
    );
    assert_eq!(logged.len(), count, "stderr=\n{said}\nlaunches={logged:#?}");
    logged
}

/// The labels of the `agent` nodes the trace at `trace` opened, in order.
fn agent_labels(trace: &Path) -> Vec<String> {
    std::fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["ev"] == "opened" && event["kind"] == "agent")
        .filter_map(|event| event["label"].as_str().map(str::to_owned))
        .collect()
}

/// A temp home with a config dir and the kanban plugin installed.
fn kanban_home() -> tempfile::TempDir {
    let home = tempfile::TempDir::new().expect("tempdir");
    let dir = home.path();
    std::fs::create_dir_all(config_dir(dir)).expect("mk the config dir");
    let plugin = plugins_root(dir).join("@test").join("kanban");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), MANIFEST).expect("write the manifest");
    write_executable(&plugin.join("afkd-kanban"), exec(dir));
    home
}

#[test]
fn a_services_local_agents_are_named_by_their_slots_in_every_record() {
    let home = kanban_home();
    let dir = home.path();
    let stubs = tempfile::TempDir::new().expect("tempdir for the fake claude");
    let log = dir.join("claude.log");
    claude_stub(stubs.path(), &log);
    let host_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{host_path}", stubs.path().display());

    // The first daemon runs one unit: both slots' critics are asked.
    std::fs::write(daemon_afk(dir), config(&[on_run(), on_done()])).expect("write config");
    let first = run_daemon(dir, &path, &log, 2);

    let on_run_head = format!("ship::on_run::critic  {ASK_RUN}");
    let logs: Vec<String> = run_logs(dir, "ship")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    assert!(
        logs.iter().any(|text| text.contains(on_run_head.as_str())),
        "no run.log has `{on_run_head}`:\n{logs:#?}"
    );

    // The run's trace opened the one Agent node, labelled with the critic's slot. The
    // post-run hook runs apart from the run and keeps no `run.log` or trace of its own.
    let traces = run_traces(dir, "ship");
    let labels: Vec<String> = traces.iter().flat_map(|t| agent_labels(t)).collect();
    assert_eq!(labels, ["ship::on_run::critic"], "{traces:?}");
    let trace = traces
        .iter()
        .find(|trace| !agent_labels(trace).is_empty())
        .expect("a trace opened the agent");
    let run = trace
        .parent()
        .and_then(Path::file_name)
        .expect("a trace sits in its run's dir")
        .to_string_lossy()
        .into_owned();
    let out = run_subcommand_args(dir, &["trace", &format!("ship/{run}")]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tree = String::from_utf8_lossy(&out.stdout);
    assert!(
        tree.lines().any(|line| line.trim_start() == on_run_head),
        "`{on_run_head}` in:\n{tree}"
    );

    // Each critic has a conversation of its own.
    let (run_session, done_session) = (session_of(&first, ASK_RUN), session_of(&first, ASK_DONE));
    assert_ne!(run_session, done_session, "{first:#?}");

    // The slots in another order, and one more above them: the conversations carry on, and
    // the new slot's critic starts its own.
    let reordered = config(&[on_start(), on_done(), on_run()]);
    std::fs::write(daemon_afk(dir), reordered).expect("rewrite config");
    let second = run_daemon(dir, &path, &log, 5);
    assert_eq!(
        session_of(&second[2..], ASK_RUN),
        run_session,
        "{second:#?}"
    );
    assert_eq!(
        session_of(&second[2..], ASK_DONE),
        done_session,
        "{second:#?}"
    );
    let started = session_of(&second[2..], ASK_START);
    assert_ne!(started, run_session, "{second:#?}");
    assert_ne!(started, done_session, "{second:#?}");
}

#[test]
fn two_critics_in_one_slot_do_not_load() {
    let home = kanban_home();
    let dir = home.path();
    let twice = slot_with_arms();
    let text = config(&[twice]);
    std::fs::write(daemon_afk(dir), &text).expect("write config");

    let line_of = |nth: usize| {
        let lines = text.lines().enumerate();
        let found = lines
            .filter(|(_, line)| line.contains("critic ::"))
            .nth(nth);
        found.expect("a critic is declared").0 + 1
    };
    let (first, second) = (line_of(0), line_of(1));
    let out = run_subcommand_args(dir, &["validate"]);
    let said = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{said}");
    let headline = "error: \"critic\" is declared twice in ship::on_run";
    assert!(
        said.lines()
            .any(|line| line.starts_with(&format!("daemon.afk:{second}:"))
                && line.contains(headline)),
        "{said}"
    );
    let note = format!("note: first declared here (daemon.afk:{first})");
    assert!(said.contains(&note), "{said}");
}

/// An `on_run` that declares `critic` in each arm of an `if`.
fn slot_with_arms() -> String {
    let arm = |model: &str| {
        format!("      critic :: agent(claude) {{ model \"{model}\" }}\n      _ = ask critic(\"{ASK_RUN}\")\n")
    };
    format!(
        "  on_run proc(run: afkd.Run, card: kanban.Card) {{\n    if card.title == \"x\" {{\n{}    }} else {{\n{}    }}\n  }}\n",
        arm("opus"),
        arm("haiku")
    )
}
