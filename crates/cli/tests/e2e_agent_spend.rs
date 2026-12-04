//! End-to-end test for what an agent has spent this run (reference §7.4), through the real
//! binary.
//!
//! A service runs a proc twice that asks its agent for an `int` and reads it with `ok(…) ??`,
//! then prints the agent's `cost` and `turns`. A fake `claude` on the child's `PATH` answers
//! each prompt with a reply of the type and its envelope's usage; the test reads the run's log
//! back: the second print holds the sums of both sends, and the run goes on with both values.
//!
//! Hermetic like the other vendor e2e suites: no real agent CLI runs, and the config's
//! sentinel guard makes only the first run do work.

use std::path::Path;
use std::time::Duration;

use crate::common::*;

/// What the run writes once its sends are done.
const DONE: &str = "done.marker";

/// A config whose one run, in `work`, doubles two numbers through `adder` and prints what
/// the agent has spent after each.
fn config(work: &Path) -> String {
    format!(
        r#"import "afkd"; import "std:float"; import "std:int"; import "std:io"; import "svc:interval"; import "ai:claude"

adder :: agent(claude) {{ timeout 5m }}

double :: proc(x: int) -> int {{
  sum := ok(ask adder[int]("add #{{int.to_str(x)}} and #{{int.to_str(x)}}")) ?? fail("no sum")
  io.println("adder has cost $#{{float.to_str(adder.cost)}} in #{{int.to_str(adder.turns)}} turns this run")
  return sum
}}

worker :: service(interval) {{
  every     100ms
  work_dir  "{work}"
  keep_runs Always
  jail      unconfined

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f {DONE}") {{
      Ok(_) => {{
        a := double(2)
        b := double(3)
        io.println("doubled to #{{int.to_str(a)}} and #{{int.to_str(b)}} — 二倍 ✓")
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

/// A fake `claude` that answers `--version` for the readiness probe, then, by the prompt
/// after `--`, a typed reply holding the doubled number, each send reporting 3 turns and
/// $0.25.
fn claude_stub() -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().expect("tempdir for the fake CLI");
    let envelope = |n: i64| {
        serde_json::json!({
            "type": "result", "subtype": "success", "is_error": false,
            "result": "Done.", "structured_output": {"value": n}, "num_turns": 3,
            "total_cost_usd": 0.25,
        })
    };
    write_executable(
        &dir.path().join("claude"),
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
             for a; do prompt=\"$a\"; done\n\
             case \"$prompt\" in\n  \
               'add 2 and 2') printf '%s\\n' '{four}' ;;\n  \
               *) printf '%s\\n' '{six}' ;;\n\
             esac\n",
            four = envelope(4),
            six = envelope(6),
        ),
    );
    dir
}

#[test]
fn an_agents_cost_and_turns_are_the_sums_of_its_sends_this_run() {
    let dir = dir_with_config("");
    let work = dir.path().join("作業 ✓");
    std::fs::create_dir_all(&work).expect("mk the work dir");
    let stub = claude_stub();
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

    // The attempt that did the work: a later poll mints a run dir of its own.
    let log = run_logs(dir.path(), "worker")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .find(|log| log.contains("doubled to"))
        .expect("a run printed the doubled numbers");
    let lines: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("adder has cost") || line.contains("doubled to"))
        .collect();
    assert_eq!(lines.len(), 3, "{log}");
    assert!(
        lines[0].ends_with("adder has cost $0.25 in 3 turns this run"),
        "the first send's own: {log}"
    );
    assert!(
        lines[1].ends_with("adder has cost $0.5 in 6 turns this run"),
        "both sends' sums: {log}"
    );
    assert!(lines[2].ends_with("doubled to 4 and 6 — 二倍 ✓"), "{log}");
}
