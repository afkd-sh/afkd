//! End-to-end **service-run** tests: spawn the real `afkd run` binary against
//! a live service config and prove the supervisor fires a trigger, executes the
//! `on_trigger` steps, and produces observable side effects on disk — then
//! drains gracefully (exit 0) on a single interrupt.
//!
//! These cover the step language exercised through the *whole* binary
//! (config → load → build_services → supervisor → trigger → interpreter →
//! spawn chokepoint), complementing the deterministic seam-level unit tests in
//! `afkd-engine`. Every config uses the sentinel-guard idiom documented in
//! `common`, so assertions are invariant to how many times the interval fires.
//!
//! Scope: `interval`, `run_cmd`, `times`, `if`, `break`, `in_parallel`, `sleep`
//! (no `run_agent`, no `trello`).

mod common;

use std::time::{Duration, Instant};

use common::*;

/// T1 — the headline proof: an interval-triggered service actually executes a
/// command and writes a file. (The guard makes the single write stable.)
#[test]
fn interval_service_performs_observable_work() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo fired > result.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "fired");
}

/// T2 — `times N` runs its body exactly N times.
#[test]
fn times_runs_its_body_exactly_n_times() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              times 3 { run_cmd "echo x >> count.txt" }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0));
    let lines = read_trimmed(dir.path(), "count.txt").lines().count();
    assert_eq!(lines, 3, "times 3 appended exactly three lines");
}

/// T3 — `break` exits the enclosing `times` early; the run still proceeds.
#[test]
fn break_exits_the_loop_after_one_iteration() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              times 10 {
                run_cmd "echo tick >> count.txt"
                if run_cmd "true" { break }
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0));
    let lines = read_trimmed(dir.path(), "count.txt").lines().count();
    assert_eq!(lines, 1, "break stopped the times-10 loop after one pass");
}

/// T4 — `in_parallel` runs every branch and joins before proceeding (the marker
/// is touched after the block, so its presence proves the join completed).
#[test]
fn in_parallel_runs_all_branches_then_joins() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              in_parallel {
                run_cmd "echo a > a.txt"
                run_cmd "echo b > b.txt"
                run_cmd "echo c > c.txt"
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(read_trimmed(dir.path(), "a.txt"), "a");
    assert_eq!(read_trimmed(dir.path(), "b.txt"), "b");
    assert_eq!(read_trimmed(dir.path(), "c.txt"), "c");
}

/// ADR-0029 — a **bare** `afkd` (no `run` word) supervises the default config:
/// the service performs its observable work, then drains cleanly on interrupt.
/// The end-to-end proof that running is now the default action.
#[test]
fn bare_invocation_runs_the_default_config() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo fired > result.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing_bare(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "fired");
}

/// ADR-0018 — `run PATH` runs an explicitly named config file (not the default
/// `afkd.conf`): the service in `other.conf` performs its work, then drains
/// cleanly on interrupt. Proves the positional is wired through load → supervise.
#[test]
fn run_with_an_explicit_path_runs_that_config() {
    // Seed a NON-default config name so a default-only `run` could not find it.
    let dir = dir_with_named_config(
        "other.conf",
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo fired > result.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing_with_args(dir.path(), &["run", "other.conf"], DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "fired");
}

/// T6 — a failing `run_cmd` faults the run and stops the step sequence; the
/// supervisor itself survives the fault and still drains cleanly on interrupt.
///
/// The guard fires once: `before.txt` is written, `false` faults the sequence,
/// and `after.txt` is never reached. The marker after the block is also never
/// reached, so the sentinel here is `before.txt` itself.
#[test]
fn a_failing_command_stops_the_sequence_but_not_the_daemon() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f before.txt" {
              run_cmd "echo before > before.txt"
              run_cmd "false"
              run_cmd "echo after > after.txt"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), "before.txt");

    assert_eq!(
        out.status.code(),
        Some(0),
        "a per-fire fault must not crash the supervisor"
    );
    assert_eq!(read_trimmed(dir.path(), "before.txt"), "before");
    assert!(
        !dir.path().join("after.txt").exists(),
        "the fault at `false` stopped the sequence before `after.txt`"
    );
}

/// T5 — a `sleep` step rides the run's stop token: a single interrupt while the
/// service is parked in a 3600s sleep drains *promptly* (well under the
/// duration) with exit 0, rather than waiting out the full hour.
#[test]
fn sleep_wakes_promptly_on_graceful_interrupt() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger { sleep 3600s }
        }
        "#,
    );

    let (child, pty) = spawn_run(dir.path());
    // Let the first fire begin and park in the long sleep.
    std::thread::sleep(Duration::from_millis(500));

    let start = Instant::now();
    pty.write_all(b"q");
    let out = wait_or_kill(child, Duration::from_secs(10));
    let elapsed = start.elapsed();

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        elapsed < Duration::from_secs(5),
        "sleep woke via the stop token in {elapsed:?}, not after the full 3600s"
    );
}
