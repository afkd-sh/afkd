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
