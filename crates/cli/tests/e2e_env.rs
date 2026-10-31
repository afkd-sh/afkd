//! End-to-end **environment** test through the real binary: `env.get` (lang-v2 §14.6)
//! reads the daemon's own process environment at every site it may stand — a constant
//! and a setting at load, code when the line runs — and the service-level `env { … }`
//! baseline carries a load-time read to a spawned `$` line.
//!
//! It uses the sentinel-guard + `wait_or_kill` idioms from `common`, so its assertions
//! are invariant to how many times the interval runs.

mod common;

use common::*;

/// `env.get(name)` reads the daemon's own environment wherever it is written, through the
/// whole binary: a constant and a setting at load, code when the line runs. A set
/// variable is its value (wide glyphs included), an unset one `nil`, which `??` replaces,
/// and an empty one `""`, which `??` keeps.
#[test]
fn env_get_reads_the_daemons_environment_in_a_constant_a_setting_and_code() {
    let dir = dir_with_config(
        r##"import "core"; import "core:env"; import "service:interval"

C :: env.get("AFKD_E2E_SET") ?? "-"

worker :: service(interval) {
  every 100ms
  env   { GREETING: env.get("AFKD_E2E_UNSET_9D2B") ?? "fallback" }

  on_run proc(run: core.Run) {
    if sh("test ! -f done.marker").error == nil {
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
