//! End-to-end test for a local agent (reference §7.1), through the real binary.
//!
//! A service reads the model from a file in its work dir and makes
//! `writer := claude.agent(model=…)` with it, so the model is known only when the run gets
//! there. A fake `claude` on the child's `PATH` records the argv it was launched with; the
//! test reads it back, and reads the run's trace, which labels the send's agent node with the
//! local's identity, `worker::on_run::writer`.
//!
//! Hermetic like the other vendor e2e suites: no real agent CLI runs, and the config's
//! sentinel guard makes only the first run do work.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::common::*;

/// What the run writes once its send is done.
const DONE: &str = "done.marker";

/// Where the fake CLI records its argv, one launch per line.
const ARGV: &str = "argv.log";

/// The model the work dir's file holds, with the newline an editor leaves.
const MODEL: &str = "claude-sonnet-5\n";

/// A config whose one run, in `work`, makes its agent with the model `model.txt` holds and
/// sends it one prompt.
fn config(work: &Path) -> String {
    format!(
        r#"import "afkd"; import "svc:interval"; import "ai:claude"
import "std:fs"; import "std:str"

worker :: service(interval) {{
  every     100ms
  work_dir  "{work}"
  keep_runs Always
  jail      unconfined

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f {DONE}") {{
      Ok(_) => {{
        m := ok(fs.read_file("model.txt")) ?? fail("cannot read model.txt")
        writer := claude.agent(model=str.trim(m), timeout=5m)
        match ask writer("write one line about the repo — 一行 ✓") {{
          Ok(_) => {{ }}
          Err(e) => fail(e.message)
        }}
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

/// A fake `claude` that answers `--version` for the readiness probe, then records its
/// argv into `log` and finishes.
fn claude_stub(log: &Path) -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().expect("tempdir for the fake CLI");
    let envelope = r#"{"type":"result","subtype":"success","is_error":false,"result":"one line","num_turns":1}"#;
    write_executable(
        &dir.path().join("claude"),
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
             printf '%s\\n' \"$*\" >> '{log}'\n\
             printf '%s\\n' '{envelope}'\n",
            log = log.display(),
        ),
    );
    dir
}

#[test]
fn a_local_agent_launches_with_the_model_its_run_read() {
    let dir = dir_with_config("");
    // The work dir's name holds wide text, so the file read goes through it.
    let work = dir.path().join("作業 ✓");
    std::fs::create_dir_all(&work).expect("mk the work dir");
    std::fs::write(work.join("model.txt"), MODEL).expect("write the model file");
    let log = dir.path().join(ARGV);
    let stub = claude_stub(&log);
    std::fs::write(daemon_afk(dir.path()), config(&work)).expect("write config");

    let host_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{host_path}", stub.path().display());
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

    let argv = std::fs::read_to_string(&log).expect("the fake CLI was launched");
    let launches: Vec<&str> = argv.lines().collect();
    assert_eq!(launches.len(), 1, "one send: {launches:?}");
    assert!(
        launches[0].contains("--model claude-sonnet-5 "),
        "the model the run read, trimmed: {}",
        launches[0]
    );
    assert!(
        launches[0].ends_with("-- write one line about the repo — 一行 ✓"),
        "{}",
        launches[0]
    );

    // The send's node in the run tree is labelled with the local's owner and slot.
    let agents: Vec<String> = run_traces(dir.path(), "worker")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .flat_map(|trace| {
            trace
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|event| event["ev"] == "opened" && event["kind"] == "agent")
                .filter_map(|event| event["label"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        !agents.is_empty() && agents.iter().all(|label| label == "worker::on_run::writer"),
        "{agents:?}"
    );
}
