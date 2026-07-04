//! End-to-end **service-lifecycle** tests: a realistic, multi-construct service
//! config driven through the real `afkd` binary, proving `init` / `on_trigger` /
//! `cleanup` fire in order and that the per-fire body's `file_exists`,
//! `delete_file`, `if`, `times`, and `run_cmd` steps compose into a plausible
//! real flow with observable disk side effects.
//!
//! These use the sentinel-guard + `wait_or_kill` idioms documented in `common`,
//! so assertions are invariant to how many times the interval fires.
//!
//! ## Construct-coverage matrix
//!
//! The construct-coverage inventory (every config-language surface and lifecycle
//! action × its covering tests) now lives in the single source of truth at
//! **`docs/test-coverage-matrix.md`**, which supersets the table that used to live
//! here (it carries the same def-level `workflow`/`service`/`agent`/`sandbox` and
//! hook `init`/`cleanup`/`on_trigger` rows, plus the Section-A/Section-B rows and
//! the `reached-via` / `status` columns). Update that doc when adding or moving a
//! construct's covering test.
//!
//! Naming note: the lifecycle hooks are `init` / `cleanup` / `on_trigger`. There
//! is no `on_fail` construct and none is invented.

mod common;

use std::time::Duration;

use common::*;

/// A single realistic service exercising `init`, `file_exists`, `if`, `times`,
/// `run_cmd`, `delete_file`, and `cleanup` in one plausible config flow:
///
/// - `init` seeds `seed.txt` once, before the trigger arms.
/// - the guarded `on_trigger` proves the seed exists (`file_exists`), folds it
///   into `log.txt`, appends two ticks (`times 2`), removes the seed
///   (`delete_file`), and drops the completion marker.
/// - `cleanup` writes `cleanup.txt` once on graceful stop.
#[test]
fn init_seeds_then_on_trigger_consumes_then_cleanup_tears_down() {
    let dir = dir_with_config(
        r#"
        service worker {
          init { run_cmd "echo seeded > seed.txt" }

          trigger interval { every 100ms }

          on_trigger {
            if run_cmd "test ! -f done.marker" {
              file_exists "seed.txt"
              run_cmd "cat seed.txt >> log.txt"
              times 2 { run_cmd "echo tick >> log.txt" }
              delete_file "seed.txt"
              run_cmd "touch done.marker"
            }
          }

          cleanup { run_cmd "echo torn > cleanup.txt" }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");

    // The seed was created by `init` then removed by `delete_file` during the fire.
    assert!(
        !dir.path().join("seed.txt").exists(),
        "delete_file removed the init-seeded file"
    );

    // The log proves order: the seeded line first (so `file_exists` passed and the
    // seed was readable), then exactly two ticks from `times 2`.
    let log = read_trimmed(dir.path(), "log.txt");
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines, vec!["seeded", "tick", "tick"], "log = {log:?}");

    // `cleanup` ran once on the graceful stop.
    assert_eq!(read_trimmed(dir.path(), "cleanup.txt"), "torn");
}

/// `delete_file` on an absent path is now **strict**: bare it would fault the
/// fire (ADR-0033 §6). `{ force true }` restores the best-effort no-op-on-absent
/// reading, so the fire proceeds past the missing-path delete to touch the
/// marker and the process drains exit 0. The e2e complement to the interp
/// `delete_file_force_absent_proceeds` test (the strict bare-absent fault itself
/// is pinned at the engine level, where a faulted fire is directly observable).
#[test]
fn delete_file_force_true_on_a_missing_path_is_a_noop() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              delete_file "nope.txt" { force true }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(
        out.status.code(),
        Some(0),
        "force-true made the missing-path delete a no-op; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        wait_for(&dir.path().join(DONE), Duration::from_secs(0)),
        "the fire proceeded past the force-true missing-path delete to the marker"
    );
}

/// A **forced** quit during the drain forces shutdown (ADR-0009): a fire wedged in a
/// long awaited `run_cmd "sleep 30"` cannot drain gracefully (the first `q` starts no
/// new work but joins the still-running fire), so the force-confirm sequence
/// (`q`,`q`,`y`) escalates to `kill_all` — the process exits **130** (forced), and the
/// step *after* the sleep never runs (no orphan finished the work).
#[test]
fn second_interrupt_forces_shutdown_of_a_wedged_run_cmd() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f started.marker" {
              run_cmd "touch started.marker"
              run_cmd "sleep 30"
              run_cmd "touch finished.marker"
            }
          }
        }
        "#,
    );

    let (child, pty) = spawn_run(dir.path());
    // Once `started.marker` exists, the fire is inside the 30 s sleep.
    assert!(
        wait_for(&dir.path().join("started.marker"), Duration::from_secs(10)),
        "the wedged fire started"
    );
    // First `q`: graceful drain begins but blocks on the in-flight sleep.
    pty.write_all(b"q");
    std::thread::sleep(Duration::from_millis(400));
    // Second `q` raises the force-confirm modal; `y` confirms → kill_all tears the
    // sleep's group down (the exit-130 path).
    pty.write_all(b"q");
    pty.write_all(b"y");
    let out = wait_or_kill(child, Duration::from_secs(10));

    assert_eq!(
        out.status.code(),
        Some(130),
        "the forced shutdown reports the exit-130 intent; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !dir.path().join("finished.marker").exists(),
        "the step after the killed sleep never ran (no orphan completed the work)"
    );
}

/// A single interrupt drains an **idle** supervisor to exit 0: with a long
/// `interval` that never fires inside the test window, the first interrupt wakes
/// the sleeping clock, starts no work, and joins cleanly. Proves the graceful
/// exit-code contract (the TTY-restore path) on the no-fire boundary.
#[test]
fn graceful_interrupt_while_idle_drains_to_zero() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 1h }
          on_trigger { run_cmd "touch never.marker" }
          cleanup { run_cmd "touch cleanup.marker" }
        }
        "#,
    );

    let (child, pty) = spawn_run(dir.path());
    // Give the loop a beat to arm and park on its hour-long wait, then quit.
    std::thread::sleep(Duration::from_millis(300));
    pty.write_all(b"q");
    let out = wait_or_kill(child, Duration::from_secs(10));

    assert_eq!(
        out.status.code(),
        Some(0),
        "an idle graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !dir.path().join("never.marker").exists(),
        "the hour-long interval never fired"
    );
    // `cleanup` still ran on the graceful stop.
    assert!(
        wait_for(&dir.path().join("cleanup.marker"), Duration::from_secs(0)),
        "cleanup ran on the graceful stop"
    );
}

/// One interrupt drains **every** service loop (ADR-0009 broadcasts the stop to
/// all): two independent services each fire once, then a single interrupt drains
/// both and each runs its `cleanup` before the process exits 0.
#[test]
fn a_single_interrupt_drains_every_service() {
    let dir = dir_with_config(
        r#"
        service alpha {
          trigger interval { every 100ms }
          on_trigger { if run_cmd "test ! -f alpha.done" { run_cmd "touch alpha.done" } }
          cleanup { run_cmd "touch alpha.cleanup" }
        }
        service beta {
          trigger interval { every 100ms }
          on_trigger { if run_cmd "test ! -f beta.done" { run_cmd "touch beta.done" } }
          cleanup { run_cmd "touch beta.cleanup" }
        }
        "#,
    );

    let (child, pty) = spawn_run(dir.path());
    assert!(
        wait_for(&dir.path().join("alpha.done"), Duration::from_secs(10))
            && wait_for(&dir.path().join("beta.done"), Duration::from_secs(10)),
        "both services fired"
    );
    pty.write_all(b"q");
    let out = wait_or_kill(child, Duration::from_secs(10));

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("alpha.cleanup").exists() && dir.path().join("beta.cleanup").exists(),
        "both services drained and ran their cleanup"
    );
}

/// A `run_cmd { timeout … }` whose command wedges is torn down through the real
/// escalation ladder (ADR-0037), faulting the fire: the step *after* the timed-out
/// one is skipped, but a later step outside the faulting body still runs — so the
/// run continued past the fault rather than the whole service dying. This pins the
/// timeout→fault→continue contract e2e (the escalation *signal* sequence itself is
/// pinned deterministically at the `run_escalation` seam).
#[test]
fn run_cmd_timeout_faults_the_fire_but_the_service_keeps_running() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f slept.marker" {
              run_cmd "touch slept.marker"
              run_cmd "sleep 30" { timeout 300ms }
              run_cmd "touch after.marker"
            }
            run_cmd "touch alive.marker"
          }
        }
        "#,
    );

    // `alive.marker` sits outside the faulting body, so its appearance proves the
    // fire faulted and the loop kept running — well under the 30 s the sleep asks.
    let out = run_observing(dir.path(), "alive.marker");

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        !dir.path().join("after.marker").exists(),
        "the step after the timed-out run_cmd was skipped (the fire faulted)"
    );
}
