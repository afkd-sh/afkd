//! End-to-end tests of `with sandbox(…)` **named-reference resolution** through the
//! real binary (ADR-0015 §2). These deliberately use the `validate` subcommand
//! rather than `run`: name resolution is a load-time check (the v2 name check,
//! lang-v2 §3.5), so it is provable without ever spawning a confined process —
//! host-independent and free of any `bwrap` requirement.
//!
//! Live confinement enforcement (deny-outside writes, `network none`) is proven
//! separately and at the OS layer by `crates/app/tests/live_bwrap_confinement.rs`
//! (gated on `bwrap` + user namespaces) and the deterministic `afkd-sandbox` /
//! `afkd-bwrap` unit + `policy_argv` integration suites — so these binary e2e
//! tests stay **hermetic** (validate-surface only), which is why they never touch
//! the host or require `bwrap`. That split is recorded in
//! `docs/test-coverage-matrix.md`.
//!
//! Every fixture opens its `on_run()` with a `$ true` line before the `with`: a slot that
//! is only one `with sandbox(…)` is its own error (lang-v2 §15.1), so the leading line
//! keeps each negative case down to the one error under test, and each asserts the verdict
//! counts exactly that one.

mod common;

use common::*;

/// `afkd validate` over the seeded default config, returning `(exit code, stdout, stderr)`:
/// the findings land on stderr and the verdict line on stdout.
fn validate(dir: &std::path::Path) -> (Option<i32>, String, String) {
    let out = run_subcommand(dir, "validate");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Assert a clean validate: exit 0 and no `error:` row on stderr.
fn assert_valid(dir: &std::path::Path, what: &str) {
    let (code, _, stderr) = validate(dir);
    assert_eq!(code, Some(0), "{what} validates; stderr=\n{stderr}");
    assert!(
        !stderr.contains("error:"),
        "{what} validates with no error; stderr=\n{stderr}"
    );
}

/// Assert a refused validate whose **only** error carries `headline`, returning stderr for
/// any further needle. Exit 1 alone would also pass on an unrelated second error, so the
/// verdict line on stdout pins the count.
fn assert_one_error(dir: &std::path::Path, headline: &str) -> String {
    let (code, stdout, stderr) = validate(dir);
    assert_eq!(
        code,
        Some(1),
        "`{headline}` fails validation; stderr=\n{stderr}"
    );
    assert!(
        stderr.contains(headline),
        "the diagnostic is `{headline}`; stderr=\n{stderr}"
    );
    assert!(
        stdout.contains("— 1 error, "),
        "`{headline}` is the only error; stdout=\n{stdout}\nstderr=\n{stderr}"
    );
    stderr
}

/// T8a — a service whose `with sandbox(NAME)` names a defined `sandbox`
/// validates cleanly (exit 0): the reference resolves.
#[test]
fn with_sandbox_referencing_a_defined_sandbox_validates() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

locked :: sandbox {
  network none
}

worker :: service(interval) {
  every 1s

  on_run(run: core.Run) {
    $ true
    with sandbox(locked) {
      $ true
    }
  }
}
"#,
    );

    assert_valid(dir.path(), "a defined sandbox reference");
}

/// T8b — a service whose `with sandbox(NAME)` names no defined sandbox is rejected
/// at load time (exit 1) with an `unknown name` diagnostic naming the ref.
#[test]
fn with_sandbox_referencing_an_undefined_sandbox_is_rejected() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

worker :: service(interval) {
  every 1s

  on_run(run: core.Run) {
    $ true
    with sandbox(missing) {
      $ true
    }
  }
}
"#,
    );

    assert_one_error(dir.path(), "error: unknown name \"missing\"");
}

/// A sandbox policy declaring a full grant surface — `read_write` + `read_only`
/// paths and `network none` — validates cleanly: the policy body parses and the
/// `with sandbox(…)` reference resolves, all at load time with no spawn.
#[test]
fn sandbox_with_read_write_read_only_and_network_none_validates() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

locked :: sandbox {
  network    none
  read_write [ "/repo" ]
  read_only  [ "/etc/ssl" ]
}

worker :: service(interval) {
  every    1s
  work_dir "/repo"

  on_run(run: core.Run) {
    $ true
    with sandbox(locked) {
      $ true
    }
  }
}
"#,
    );

    assert_valid(dir.path(), "a full sandbox policy");
}

/// Every supported `network` mode (`none` / `loopback` / `host`) validates: three
/// named sandboxes, one per mode, each referenced by a `with sandbox(…)` scope.
#[test]
fn sandbox_all_network_modes_validate() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

off :: sandbox {
  network none
}

lo :: sandbox {
  network loopback
}

open :: sandbox {
  network host
}

worker :: service(interval) {
  every 1s

  on_run(run: core.Run) {
    $ true
    with sandbox(off) {
      $ true
    }
    with sandbox(lo) {
      $ true
    }
    with sandbox(open) {
      $ true
    }
  }
}
"#,
    );

    assert_valid(dir.path(), "none/loopback/host");
}

/// An unknown `network` mode is a load-time fault (exit 1): the policy body is
/// validated hermetically, before any spawn, with a diagnostic naming `network` and
/// the values it takes.
#[test]
fn sandbox_unknown_network_mode_is_rejected() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

bad :: sandbox {
  network bogus
}

worker :: service(interval) {
  every 1s

  on_run(run: core.Run) {
    $ true
    with sandbox(bad) {
      $ true
    }
  }
}
"#,
    );

    let stderr = assert_one_error(dir.path(), "error: network has no value \"bogus\"");
    assert!(
        stderr.contains("note: network takes none, loopback or host"),
        "the note lists the modes; stderr=\n{stderr}"
    );
}

/// An unknown key in a sandbox body (the removed `enforcement` key) is a load-time
/// fault (exit 1): sandbox policies are validated hermetically against the sandbox
/// schema, the same unknown-setting path a bad vendor setting takes.
#[test]
fn sandbox_unknown_key_is_rejected() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

bad :: sandbox {
  network     none
  enforcement required
}

worker :: service(interval) {
  every 1s

  on_run(run: core.Run) {
    $ true
    with sandbox(bad) {
      $ true
    }
  }
}
"#,
    );

    assert_one_error(
        dir.path(),
        "error: unknown setting \"enforcement\" for sandbox",
    );
}

/// Nested `with sandbox(…)` scopes referencing two distinct policies validate: the
/// lexical-nesting composition surface (ADR-0011 meet) is a load-time reference
/// resolution, provable without executing either policy.
#[test]
fn nested_with_sandbox_scopes_validate() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

outer :: sandbox {
  network none
}

inner :: sandbox {
  read_only [ "/etc/ssl" ]
}

worker :: service(interval) {
  every 1s

  on_run(run: core.Run) {
    $ true
    with sandbox(outer) {
      with sandbox(inner) {
        $ true
      }
    }
  }
}
"#,
    );

    assert_valid(dir.path(), "nested with sandbox scopes");
}

/// A `read_write` grant with an overlapping narrower `read_only` carve-out (the
/// within-policy carve-out surface) validates: the algebra is the sandbox crate's
/// decision, so the grammar accepts overlapping paths without complaint.
#[test]
fn sandbox_overlapping_read_write_then_read_only_validates() {
    let dir = dir_with_config(
        r#"import "core"; import "core:interval"

carve :: sandbox {
  read_write [ "/repo" ]
  read_only  [ "/repo/.git" ]
}

worker :: service(interval) {
  every    1s
  work_dir "/repo"

  on_run(run: core.Run) {
    $ true
    with sandbox(carve) {
      $ true
    }
  }
}
"#,
    );

    assert_valid(dir.path(), "an overlapping rw/ro carve-out");
}

/// The config behind the shared [`sandbox_confinement_usable`] preflight validates clean —
/// no error and no warning. That probe gates every live confined test, and on a host that
/// cannot confine (or a config that cannot load) it reports "unusable" and those tests
/// **skip**; a shape mistake in its v2 text would therefore turn them all into silent skips
/// on every host. This guard needs no `bwrap`, so it runs everywhere.
#[test]
fn the_confinement_probe_config_validates_clean() {
    let dir = dir_with_config("");
    std::fs::write(
        daemon_afkd(dir.path()),
        confinement_probe_config(dir.path()),
    )
    .expect("write the probe config");

    let (code, _, stderr) = validate(dir.path());
    assert_eq!(
        code,
        Some(0),
        "the probe config validates; stderr=\n{stderr}"
    );
    assert!(
        !stderr.contains("error:") && !stderr.contains("warning:") && !stderr.contains('⚠'),
        "the probe config carries no error or warning; stderr=\n{stderr}"
    );
}
