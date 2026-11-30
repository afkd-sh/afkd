//! End-to-end test for an agent's own tools (reference §7.2), through the real binary.
//!
//! A service calls five claude agents: one allowed tool names, one a rule, one two rules on
//! one tool, one denied rules beside allowed names under `Bypass_Permissions`, and one with
//! no `~allow`. A fake `claude` leads the child's `PATH` and records each launch's argv as one
//! line of `[word]` cells, since a rule holds spaces; the test reads back the tool flags each
//! launch carried, and the ones it did not.
//!
//! Hermetic like the other vendor e2e suites: no real agent CLI runs, and the config's
//! sentinel guard makes only the first run do work.

use std::path::Path;
use std::time::Duration;

use crate::common::*;

/// What the run writes once its sends are done.
const DONE: &str = "done.marker";

/// A config whose one run, in `work`, calls each agent once with a prompt of its own, and
/// fails on any call's `Err`.
fn config(work: &Path) -> String {
    format!(
        r#"import "afkd"; import "svc:interval"; import "ai:claude"

named :: agent(claude) {{ allow "Read", "Grep", "Edit"; timeout 5m }}
ruled :: agent(claude) {{ allow "Read", "Bash(make — 日本 *)"; timeout 5m }}
two_rules :: agent(claude) {{ allow "Bash(git diff *)", "Read", "Bash(git log *)"; timeout 5m }}
denied :: agent(claude) {{
  permission_mode Bypass_Permissions
  allow           "Read", "Bash"
  deny            "Bash(glab *)", "WebFetch"
  timeout         5m
}}
unbounded :: agent(claude) {{ timeout 5m }}

worker :: service(interval) {{
  every     100ms
  work_dir  "{work}"
  keep_runs Always
  jail      unconfined

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f {DONE}") {{
      Ok(_) => {{
        match ask named("names") {{ Ok(_) => {{ }}; Err(e) => fail(e.message) }}
        match ask ruled("a rule") {{ Ok(_) => {{ }}; Err(e) => fail(e.message) }}
        match ask two_rules("two rules") {{ Ok(_) => {{ }}; Err(e) => fail(e.message) }}
        match ask denied("denied") {{ Ok(_) => {{ }}; Err(e) => fail(e.message) }}
        match ask unbounded("no allow") {{ Ok(_) => {{ }}; Err(e) => fail(e.message) }}
        $ touch {DONE}
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#,
        work = work.display(),
    )
}

/// A fake `claude` that answers `--version` for the readiness probe, then records its argv
/// into `log` as one line of `[word]` cells and answers with a finished turn.
fn claude_stub(dir: &Path, log: &Path) {
    let envelope = r#"{"type":"result","subtype":"success","is_error":false,"result":"one line","num_turns":1}"#;
    write_executable(
        &dir.join("claude"),
        format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "afkd-stub-claude 0.0.0"; exit 0; fi
line=''
for a in "$@"; do line="$line[$a]"; done
printf '%s\n' "$line" >> '{log}'
printf '%s\n' '{envelope}'
"#,
            log = log.display(),
        ),
    );
}

/// The tool flags of launch `line`, each with its words, from the first of them up to the
/// `--add-dir` every launch carries after them; empty when it carries none.
fn tool_cells(line: &str) -> &str {
    let start = ["[--tools]", "[--allowed-tools]", "[--disallowed-tools]"]
        .iter()
        .filter_map(|flag| line.find(flag))
        .min();
    let end = line.find("[--add-dir]").expect("every launch grants a dir");
    start.map_or("", |start| &line[start..end])
}

#[test]
fn an_agent_launches_with_the_tools_allow_gives_and_deny_takes_away() {
    let dir = dir_with_config("");
    let work = dir.path().join("作業 ✓");
    std::fs::create_dir_all(&work).expect("mk the work dir");
    let stubs = tempfile::TempDir::new().expect("tempdir for the fake CLI");
    let log = dir.path().join("claude.log");
    claude_stub(stubs.path(), &log);
    std::fs::write(daemon_afk(dir.path()), config(&work)).expect("write config");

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

    let claude = std::fs::read_to_string(&log).expect("the fake claude was launched");
    let launches: Vec<&str> = claude.lines().collect();
    assert_eq!(launches.len(), 5, "one launch a call: {launches:?}");
    let launch = |prompt: &str| {
        let end = format!("[--][{prompt}]");
        let found: Vec<&str> = launches
            .iter()
            .copied()
            .filter(|line| line.ends_with(&end))
            .collect();
        let [line] = found.as_slice() else {
            panic!("one launch for {prompt:?}: {launches:?}")
        };
        *line
    };
    for (prompt, cells) in [
        // A name is loaded and runs without asking.
        (
            "names",
            "[--tools][Read][Grep][Edit][--allowed-tools][Read][Grep][Edit]",
        ),
        // A rule loads its tool and runs only what it matches.
        (
            "a rule",
            "[--tools][Read][Bash][--allowed-tools][Read][Bash(make — 日本 *)]",
        ),
        // Two rules on one tool load it once.
        (
            "two rules",
            "[--tools][Bash][Read][--allowed-tools][Bash(git diff *)][Read][Bash(git log *)]",
        ),
        // `~deny` beside `~allow`, under `Bypass_Permissions`.
        (
            "denied",
            "[--tools][Read][Bash][--allowed-tools][Read][Bash][--disallowed-tools][Bash(glab *)][WebFetch]",
        ),
        // No `~allow`: every tool, and no tool flag at all.
        ("no allow", ""),
    ] {
        let line = launch(prompt);
        assert_eq!(tool_cells(line), cells, "{prompt}: {line}");
    }
    assert!(
        launch("denied").contains("[--permission-mode][bypassPermissions]"),
        "{}",
        launch("denied")
    );
}
