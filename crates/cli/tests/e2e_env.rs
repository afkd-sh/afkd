//! End-to-end **environment-binding** tests through the real binary for the
//! service-level `env { … }` baseline (ADR-0023) — the one binding surface not yet
//! exercised end-to-end (`with env.vars`'s scoped form is already in `e2e_steps.rs`).
//!
//! The first test proves the service-level baseline reaches a spawned `$` line's
//! environment; `with_env_vars_overrides_service_env_baseline` pins the precedence +
//! scoping contract: a scoped `with env.vars` shadows the baseline for the wrapped region
//! only, and the baseline is restored for a `$` line after the block. The last reads the
//! daemon's own environment with `env.get` (lang-v2 §14.6) at every site it may stand.
//!
//! These use the sentinel-guard + `wait_or_kill` idioms from `common`, so
//! assertions are invariant to how many times the interval runs.

mod common;

use common::*;

/// A service-level `env { K: "v" }` baseline is visible to an `on_run`
/// `$` line that echoes `$K`: the baseline reaches the spawned process's
/// environment e2e (the engine seam covers it via doubles; this proves it through
/// the whole binary).
#[test]
fn service_level_env_baseline_reaches_a_command() {
    let dir = dir_with_config(
        r#"import "core"; import "core:env"; import "core:interval"

worker :: service(interval) {
  every 100ms
  env   { GREETING: "hello" }

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      $ printf '%s' "$GREETING" > env.txt
      $ touch done.marker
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
        "the service-level env baseline reached the spawned command's environment"
    );
}

/// `AFKD_SCRATCH_DIR` is exported to a spawned `$` line for a keyless trigger kind
/// (here `interval`), and names a directory that really exists on disk (ADR-0050 §5).
/// Before this feature only the four vendor triggers set it, so `$AFKD_SCRATCH_DIR`
/// expanded to the empty string on an interval service — `test -d ""` was false and
/// no `ok.marker` was written. This is the whole-binary proof of the central export.
#[test]
fn scratch_dir_exported_to_a_command_on_interval() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

worker :: service(interval) {
  every 100ms

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      $ printf '%s' "$AFKD_SCRATCH_DIR" > scratch.txt
      if sh("test -d \"$AFKD_SCRATCH_DIR\"").ok {
        $ touch ok.marker
      }
      $ touch done.marker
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
        "AFKD_SCRATCH_DIR reached the spawned command's environment (non-empty)"
    );
    // The exported value is relative to the run's working dir (that is where the
    // `test -d` above resolved it); resolve it the same way to confirm on the host.
    assert!(
        dir.path().join(&scratch).is_dir(),
        "AFKD_SCRATCH_DIR ({scratch:?}) is a real directory afkd created"
    );
}

/// A scoped `with env.vars` shadows the service `env` baseline for the wrapped region
/// only: a `$` line inside the block sees the override, and a `$` line *after* the
/// block sees the restored baseline. Pins the precedence + scope-restoration
/// contract concretely through the whole binary.
#[test]
fn with_env_vars_overrides_service_env_baseline() {
    let dir = dir_with_config(
        r#"import "core"; import "core:env"; import "core:interval"

worker :: service(interval) {
  every 100ms
  env   { GREETING: "service" }

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      with env.vars({ GREETING: "step" }) {
        $ printf '%s' "$GREETING" > inside.txt
      }
      $ printf '%s' "$GREETING" > outside.txt
      $ touch done.marker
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
        "with env.vars shadows the service baseline for the wrapped region"
    );
    assert_eq!(
        read_trimmed(dir.path(), "outside.txt"),
        "service",
        "the service baseline is restored for a command after the with env.vars block"
    );
}

/// `env.get(name)` reads the daemon's own environment wherever it is written, through the
/// whole binary: a constant and a setting at load, code when the line runs. A set
/// variable is its value (wide glyphs included), an unset one `nil`, which `??` replaces,
/// and an empty one `""`, which `??` keeps.
#[test]
fn env_get_reads_the_daemons_environment_in_a_constant_a_setting_and_code() {
    let dir = dir_with_config(
        r##"import "core"; import "core:env"; import "core:interval"

C :: env.get("AFKD_E2E_SET") ?? "-"

worker :: service(interval) {
  every 100ms
  env   { GREETING: env.get("AFKD_E2E_UNSET_9D2B") ?? "fallback" }

  on_run(run: core.Run) {
    if sh("test ! -f done.marker").ok {
      e := env.get("AFKD_E2E_EMPTY")
      prefix := "AFKD_E2E_"
      u := env.get("#{prefix}UNSET_9D2B")
      label := "set"
      if u == nil {
        label = "nil-ok"
      }
      rest := "[#{e ?? "nil"}]|#{label}"
      $ printf '%s|%s|%s' #{C} "$GREETING" #{rest} > env-get.txt
      $ touch done.marker
    }
  }
}
"##,
    );

    let out = run_observing_with_env(
        dir.path(),
        &[("AFKD_E2E_SET", "ウェブ ✓"), ("AFKD_E2E_EMPTY", "")],
        DONE,
    );

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "env-get.txt"),
        "ウェブ ✓|fallback|[]|nil-ok",
        "stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
