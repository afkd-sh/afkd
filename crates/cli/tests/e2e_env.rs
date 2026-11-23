//! End-to-end **environment** test through the real binary: `env.get` (reference §14.5)
//! reads the daemon's own process environment at every site it may stand — a constant
//! and a setting at load, code when the line runs — and the service-level `env { … }`
//! baseline carries a load-time read to a spawned `$` line, and the `PATH` `os.which`
//! (reference §14.12) searches.
//!
//! It uses the sentinel-guard + `wait_or_kill` idioms from `common`, so its assertions
//! are invariant to how many times the interval runs.

use crate::common::*;

/// `env.get(name)` reads the daemon's own environment wherever it is written, through the
/// whole binary: a constant and a setting at load, code when the line runs. A set
/// variable is its value (wide glyphs included), an unset one `nil`, which `??` replaces,
/// and an empty one `""`, which `??` keeps.
#[test]
fn env_get_reads_the_daemons_environment_in_a_constant_a_setting_and_code() {
    let dir = dir_with_config(
        r##"import "afkd"; import "std:env"; import "svc:interval"

C :: env.get("AFKD_E2E_SET") ?? "-"

worker :: service(interval) {
  every 100ms
  env   { GREETING: env.get("AFKD_E2E_UNSET_9D2B") ?? "fallback" }

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      .ok(_) => {
        e := env.get("AFKD_E2E_EMPTY")
        prefix := "AFKD_E2E_"
        u := env.get("#{prefix}UNSET_9D2B")
        mut label := "set"
        if u == nil {
          label = "nil-ok"
        }
        rest := "[#{e ?? "nil"}]|#{label}"
        $ printf '%s|%s|%s' #{C} "$GREETING" #{rest} > env-get.txt
        $ touch done.marker
      }
      .err(_) => { }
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

/// `os.which` searches the `PATH` the service's `env` setting gives its commands, not the
/// daemon's own, through the whole binary: a program in a dir with a space and wide glyphs
/// that only the service's `PATH` names is found there, and one in no dir is `nil`.
#[test]
fn os_which_searches_the_path_the_service_env_sets() {
    let tools = tempfile::TempDir::new().expect("a tools tempdir");
    let bin = tools.path().join("deploy tools — 日本");
    std::fs::create_dir_all(&bin).expect("mk the tools dir");
    let deploy = bin.join("deploy-tool");
    write_executable(&deploy, "#!/bin/sh\n");
    let dir = dir_with_config(&format!(
        r#"import "afkd"; import "std:os"; import "svc:interval"

worker :: service(interval) {{
  every 100ms
  env   {{ PATH: "{bin}:/usr/bin:/bin" }}

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f done.marker") {{
      .ok(_) => {{
        found := os.which("deploy-tool") ?? "none"
        missing := os.which("afkd-no-such-program") ?? "none"
        $ printf '%s|%s' #{{found}} #{{missing}} > which.txt
        $ touch done.marker
      }}
      .err(_) => {{ }}
    }}
  }}
}}
"#,
        bin = bin.display()
    ));

    let out = run_observing_with_env(dir.path(), &[("PATH", "/usr/bin:/bin")], DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "which.txt"),
        format!("{}|none", deploy.display()),
        "stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
