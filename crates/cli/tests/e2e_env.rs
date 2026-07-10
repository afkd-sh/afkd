//! End-to-end **environment-binding** tests through the real binary for the
//! service-level `env { … }` baseline (ADR-0023) — the one binding surface not yet
//! exercised end-to-end (`in_env`'s step-scoped form is already in `e2e_steps.rs`).
//!
//! The first test proves the service-level baseline reaches a spawned `run_cmd`'s
//! environment; the second pins the precedence + scoping contract: a step-scoped
//! `in_env` shadows the baseline for the wrapped region only, and the baseline is
//! restored for a `run_cmd` after the block.
//!
//! These use the sentinel-guard + `wait_or_kill` idioms from `common`, so
//! assertions are invariant to how many times the interval fires.

mod common;

use common::*;

/// A service-level `env { K "v" }` baseline is visible to an `on_trigger`
/// `run_cmd` that echoes `$K`: the baseline reaches the spawned process's
/// environment e2e (the engine seam covers it via doubles; this proves it through
/// the whole binary).
#[test]
fn service_level_env_baseline_reaches_run_cmd() {
    let dir = dir_with_config(
        r#"
        service worker {
          env { GREETING "hello" }
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              run_cmd "printf '%s' \"$GREETING\" > env.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "env.txt"),
        "hello",
        "the service-level env baseline reached the spawned run_cmd's environment"
    );
}

/// `AFKD_SCRATCH_DIR` is exported to a spawned `run_cmd` for a keyless trigger kind
/// (here `interval`), and names a directory that really exists on disk (ADR-0050 §5).
/// Before this feature only the four vendor triggers set it, so `$AFKD_SCRATCH_DIR`
/// expanded to the empty string on an interval service — `test -d ""` was false and
/// no `ok.marker` was written. This is the whole-binary proof of the central export.
#[test]
fn scratch_dir_exported_to_run_cmd_on_interval() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              run_cmd "printf '%s' \"$AFKD_SCRATCH_DIR\" > scratch.txt"
              if run_cmd "test -d \"$AFKD_SCRATCH_DIR\"" {
                run_cmd "touch ok.marker"
              }
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert!(
        dir.path().join("ok.marker").exists(),
        "AFKD_SCRATCH_DIR named an existing directory (`test -d` passed)"
    );
    let scratch = read_trimmed(dir.path(), "scratch.txt");
    assert!(
        !scratch.is_empty(),
        "AFKD_SCRATCH_DIR reached the spawned run_cmd's environment (non-empty)"
    );
    // The exported value is relative to the run's working dir (that is where the
    // `test -d` above resolved it); resolve it the same way to confirm on the host.
    assert!(
        dir.path().join(&scratch).is_dir(),
        "AFKD_SCRATCH_DIR ({scratch:?}) is a real directory afkd created"
    );
}

/// A step-scoped `in_env` shadows the service `env` baseline for the wrapped region
/// only: a `run_cmd` inside the block sees the override, and a `run_cmd` *after* the
/// block sees the restored baseline. Pins the precedence + scope-restoration
/// contract concretely through the whole binary.
#[test]
fn step_in_env_overrides_service_env_baseline() {
    let dir = dir_with_config(
        r#"
        service worker {
          env { GREETING "service" }
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              in_env { GREETING "step" } {
                run_cmd "printf '%s' \"$GREETING\" > inside.txt"
              }
              run_cmd "printf '%s' \"$GREETING\" > outside.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "inside.txt"),
        "step",
        "in_env shadows the service baseline for the wrapped region"
    );
    assert_eq!(
        read_trimmed(dir.path(), "outside.txt"),
        "service",
        "the service baseline is restored for a run_cmd after the in_env block"
    );
}
