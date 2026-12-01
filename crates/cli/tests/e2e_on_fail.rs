//! End-to-end **`on_fail`** tests (reference §10.3, §10.4) through the real headless daemon:
//! every service's own hook after a run that faults, passed the run and its outcome. A run
//! ended by a `fail(…)`, by a runtime error and by a `fail` that carries a command's timeout
//! each runs it once, in the failed run's own kept dir, in the service's `work_dir` and `env`,
//! and a later good run runs it not at all; under `stop_on_fail` it runs before `on_stop`; a
//! fault in it is logged once and never runs it again; and a head with the wrong parameters
//! is one error whose hint writes the right one.
//!
//! A timeout never fails a run by itself (reference §4.13, §17.6): the only one that does is
//! a `$` line's fixed bound, which the engine's own tests drive with a mocked command. The
//! third service here is the `fail` a program writes for a call's timeout.
//!
//! These use the sentinel-guard + `wait_or_kill` idioms documented in `common`, so the
//! assertions hold however many times an interval runs.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::common::*;

/// How many lines `path` holds, 0 when it is not there yet.
fn lines_in(path: &Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |text| text.lines().count())
}

/// Polls until `path` holds `n` lines, up to ten seconds.
fn wait_for_lines(path: &Path, n: usize) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while lines_in(path) < n {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    true
}

/// An interval service `name` whose first run does `fault` and every later one writes a
/// line to `good.txt`, both in its own `work_dir`, and whose `on_fail` appends
/// `run.id|message|duration|$PWD|$WHERE` to `<home>/<name>.fail`.
fn faulting_service(home: &Path, name: &str, fault: &str) -> String {
    let home = home.display();
    format!(
        r#"
{name} :: service(interval) {{
  every    200ms
  work_dir "{home}/work-{name}"
  env      {{ WHERE: "env-of-{name} ✓" }}

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f seen.marker") {{
      Ok(_) => {{
        $ touch seen.marker
{fault}
      }}
      Err(_) => {{
        $ echo good >> good.txt
      }}
    }}
  }}

  on_fail proc(run: afkd.Run, outcome: afkd.Outcome) {{
    if outcome.error != nil {{
      $ printf '%s|%s|%s|%s|%s\n' #{{run.id}} #{{outcome.error.message}} #{{duration.to_str(outcome.duration)}} "$PWD" "$WHERE" >> "{home}/{name}.fail"
    }}
  }}
}}
"#
    )
}

/// A home whose config is `body` under the imports every test here needs, and the work dir
/// each of `services` runs in.
fn home_with(services: &[&str], body: impl Fn(&Path) -> String) -> tempfile::TempDir {
    let dir = dir_with_config("");
    for name in services {
        std::fs::create_dir_all(dir.path().join(format!("work-{name}"))).expect("mk a work dir");
    }
    let text = format!(
        "import \"afkd\"; import \"std:duration\"; import \"std:list\"; import \"svc:interval\"\n{}",
        body(dir.path())
    );
    std::fs::write(daemon_afk(dir.path()), text).expect("write the config");
    dir
}

/// Each of three services faults its first run, one by `fail(…)`, one by an index past a list
/// built at run time, and one by a `fail` carrying the timeout of a `sh` call, and runs well
/// after: its `on_fail` runs once, in the failed run's own kept dir, with the run's fault and
/// span, in its `work_dir` and `env`, and not again after the good runs.
#[test]
fn on_fail_runs_once_after_each_kind_of_fault_and_not_after_good_runs() {
    let services = ["alpha", "beta", "gamma"];
    let dir = home_with(&services, |home| {
        [
            faulting_service(home, "alpha", r#"        fail("alpha gave up — 降参")"#),
            faulting_service(
                home,
                "beta",
                "        mut xs := [\"a\"]\n        list.push(mut xs, \"b\")\n        xs[5] = \"c\"",
            ),
            faulting_service(
                home,
                "gamma",
                "        if Err(e) := sh(\"sleep 5\", timeout=200ms) {\n          fail(\"sleep ran out: #{e.message}\")\n        }",
            ),
        ]
        .concat()
    });

    let child = spawn_headless(dir.path(), &[]);
    let ran_well = services
        .iter()
        .all(|name| wait_for_lines(&dir.path().join(format!("work-{name}/good.txt")), 2));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(ran_well, "every service ran well twice; stderr=\n{stderr}");
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    for (name, fault) in [
        ("alpha", "alpha gave up — 降参"),
        ("beta", "index 5 is out of range for a list of 2 items"),
        ("gamma", "sleep ran out: "),
    ] {
        let written = std::fs::read_to_string(dir.path().join(format!("{name}.fail")))
            .unwrap_or_else(|e| panic!("{name}: on_fail never ran: {e}\nstderr=\n{stderr}"));
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "{name}: once, not after good runs: {written}"
        );
        let parts: Vec<&str> = lines[0].split('|').collect();
        assert_eq!(parts.len(), 5, "{name}: {}", lines[0]);

        let kept: Vec<String> = std::fs::read_dir(runs_root(dir.path()).join(name))
            .unwrap_or_else(|e| panic!("{name}: no runs dir: {e}"))
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            kept,
            [parts[0]],
            "{name}: run.id names the one kept run dir"
        );
        assert!(parts[1].contains(fault), "{name}: the fault: {}", parts[1]);
        assert!(
            !parts[2].is_empty() && parts[2] != "0s" && parts[2] != "0ms",
            "{name}: the run's span is set: {}",
            parts[2]
        );
        assert_eq!(
            Path::new(parts[3]),
            dir.path().join(format!("work-{name}")),
            "{name}: the service's work dir"
        );
        assert_eq!(parts[4], format!("env-of-{name} ✓"), "{name}: its env");
    }
    let timeout = std::fs::read_to_string(dir.path().join("gamma.fail")).unwrap_or_default();
    assert!(
        timeout.contains("timed out"),
        "gamma's fail carries the call's timeout: {timeout}"
    );
}

/// Under `stop_on_fail true` the faulted run's `on_fail` finishes, a slow one included,
/// before the stop's `on_stop` runs.
#[test]
fn on_fail_runs_before_on_stop_under_stop_on_fail() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:interval"

stopper :: service(interval) {
  every        200ms
  stop_on_fail true

  on_run proc(run: afkd.Run) {
    fail("stopper broke — 壊れた")
  }

  on_fail proc(run: afkd.Run, outcome: afkd.Outcome) {
    $ sleep 0.3
    $ echo on_fail >> order.txt
  }

  on_stop proc() {
    $ echo on_stop >> order.txt
  }
}
"#,
    );

    let child = spawn_headless(dir.path(), &[]);
    let ordered = wait_for_lines(&dir.path().join("order.txt"), 2);
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(ordered, "both ran; stderr=\n{stderr}");
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    let order = std::fs::read_to_string(dir.path().join("order.txt")).unwrap_or_default();
    assert_eq!(
        order.lines().collect::<Vec<_>>(),
        ["on_fail", "on_stop"],
        "the hook, then the stop; stderr=\n{stderr}"
    );
}

/// An `on_fail` that faults is logged once, as its own, and is never run again for it.
#[test]
fn a_fault_in_on_fail_is_logged_once_and_never_runs_it_again() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:interval"

flaky :: service(interval) {
  every 200ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f seen.marker") {
      Ok(_) => {
        $ touch seen.marker
        fail("flaky broke")
      }
      Err(_) => {
        $ echo good >> good.txt
      }
    }
  }

  on_fail proc(run: afkd.Run, outcome: afkd.Outcome) {
    $ echo mark >> marks.txt
    fail("the hook broke too — フックも失敗")
  }
}
"#,
    );

    let child = spawn_headless(dir.path(), &[]);
    let ran_well = wait_for_lines(&dir.path().join("good.txt"), 2);
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(ran_well, "later runs went well; stderr=\n{stderr}");
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    let marks = std::fs::read_to_string(dir.path().join("marks.txt")).unwrap_or_default();
    assert_eq!(
        marks.lines().collect::<Vec<_>>(),
        ["mark"],
        "no second call"
    );
    // The supervisor's own line; the run narration's `✗ on_fail failed:` trace is the
    // body's step trace, not a second report of the fault.
    let logged: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("[flaky] on_fail failed:"))
        .collect();
    assert_eq!(
        logged.len(),
        1,
        "one line for the hook's own fault: {logged:?}"
    );
    assert!(
        logged[0].contains("the hook broke too — フックも失敗"),
        "{}",
        logged[0]
    );
}

/// A head with the wrong parameters is refused with the hint that writes the right one.
#[test]
fn an_on_fail_with_the_wrong_head_is_refused_with_the_right_one() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:interval"

nightly :: service(interval) {
  every 1h

  on_run proc(run: afkd.Run) {
    $ true
  }

  on_fail proc(run) {
    $ echo #{run.id}
  }
}
"#,
    );

    let out = run_subcommand(dir.path(), "validate");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_ne!(out.status.code(), Some(0), "{text}");
    assert!(
        text.contains("on_fail under service(interval) is missing parameter \"outcome\""),
        "{text}"
    );
    assert!(text.contains("write on_fail proc(run, outcome)"), "{text}");
}
