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
