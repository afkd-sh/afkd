//! End-to-end tests of `in_sandbox` **named-reference resolution** through the
//! real binary (ADR-0015 §2). These deliberately use the `validate` subcommand
//! rather than `run`: name resolution is a load-time check
//! (`reject_unknown_in_sandbox_refs`), so it is provable without ever spawning a
//! confined process — host-independent and free of any `bwrap` requirement.
//!
//! Live confinement enforcement (deny-outside writes, `network none`) is proven
//! separately and at the OS layer by `crates/app/tests/live_bwrap_confinement.rs`
//! (gated on `bwrap` + user namespaces) and the deterministic `afkd-sandbox` /
//! `afkd-bwrap` unit + `policy_argv` integration suites — so these binary e2e
//! tests stay **hermetic** (validate-surface only), which is why they never touch
//! the host or require `bwrap`. That split is recorded in
//! `docs/test-coverage-matrix.md`.

mod common;

use common::*;

/// T8a — a service whose `in_sandbox NAME` names a defined top-level `sandbox`
/// validates cleanly (exit 0): the reference resolves.
#[test]
fn in_sandbox_referencing_a_defined_sandbox_validates() {
    let dir = dir_with_config(
        r#"
        sandbox locked { network none }

        service worker {
          trigger interval { every 1s }
          on_trigger {
            in_sandbox locked { run_cmd "true" }
          }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(0),
        "a defined sandbox reference validates; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// T8b — a service whose `in_sandbox NAME` names no defined sandbox is rejected
/// at load time (exit 1) with an `unknown sandbox` diagnostic naming the ref.
#[test]
fn in_sandbox_referencing_an_undefined_sandbox_is_rejected() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger interval { every 1s }
          on_trigger {
            in_sandbox missing { run_cmd "true" }
          }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(1),
        "an undefined sandbox reference fails validation"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unknown sandbox") && stderr.contains("missing"),
        "diagnostic names the unresolved sandbox; stderr=\n{stderr}"
    );
}

/// A sandbox policy declaring a full grant surface — `read_write` + `read_only`
/// paths and `network none` — validates cleanly: the policy body parses and the
/// `in_sandbox` reference resolves, all at load time with no spawn.
#[test]
fn sandbox_with_read_write_read_only_and_network_none_validates() {
    let dir = dir_with_config(
        r#"
        sandbox locked {
          network    none
          read_write "/repo"
          read_only  "/etc/ssl"
        }

        service worker {
          root "/repo"
          trigger interval { every 1s }
          on_trigger {
            in_sandbox locked { run_cmd "true" }
          }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(0),
        "a full sandbox policy validates; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Every supported `network` mode (`none` / `loopback` / `host`) validates: three
/// named sandboxes, one per mode, each referenced by an `in_sandbox` scope.
#[test]
fn sandbox_all_network_modes_validate() {
    let dir = dir_with_config(
        r#"
        sandbox off  { network none }
        sandbox lo   { network loopback }
        sandbox open { network host }

        service worker {
          trigger interval { every 1s }
          on_trigger {
            in_sandbox off  { run_cmd "true" }
            in_sandbox lo   { run_cmd "true" }
            in_sandbox open { run_cmd "true" }
          }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(0),
        "none/loopback/host all validate; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// An unknown `network` mode is a load-time fault (exit 1): the policy body is
/// validated hermetically, before any spawn, with a diagnostic naming `network`.
#[test]
fn sandbox_unknown_network_mode_is_rejected() {
    let dir = dir_with_config(
        r#"
        sandbox bad { network bogus }

        service worker {
          trigger interval { every 1s }
          on_trigger {
            in_sandbox bad { run_cmd "true" }
          }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(1),
        "an unknown network mode fails validation"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("network"),
        "the diagnostic names the offending `network` setting; stderr=\n{stderr}"
    );
}

/// An unknown key in a sandbox body (the removed `enforcement` key) is a load-time
/// fault (exit 1): sandbox policies are validated hermetically at wire time, the
/// same InvalidSetting path a bad vendor setting takes.
#[test]
fn sandbox_unknown_key_is_rejected() {
    let dir = dir_with_config(
        r#"
        sandbox bad { network none; enforcement required }

        service worker {
          trigger interval { every 1s }
          on_trigger {
            in_sandbox bad { run_cmd "true" }
          }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(1),
        "an unknown sandbox key fails validation"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("enforcement"),
        "the diagnostic names the unknown `enforcement` key; stderr=\n{stderr}"
    );
}

/// Nested `in_sandbox` scopes referencing two distinct policies validate: the
/// lexical-nesting composition surface (ADR-0011 meet) is a load-time reference
/// resolution, provable without executing either policy.
#[test]
fn nested_in_sandbox_scopes_validate() {
    let dir = dir_with_config(
        r#"
        sandbox outer { network none }
        sandbox inner { read_only "/etc/ssl" }

        service worker {
          trigger interval { every 1s }
          on_trigger {
            in_sandbox outer {
              in_sandbox inner { run_cmd "true" }
            }
          }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(0),
        "nested in_sandbox scopes validate; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A `read_write` grant with an overlapping narrower `read_only` carve-out (the
/// within-policy carve-out surface) validates: the algebra is the sandbox crate's
/// decision, so the grammar accepts overlapping paths without complaint.
#[test]
fn sandbox_overlapping_read_write_then_read_only_validates() {
    let dir = dir_with_config(
        r#"
        sandbox carve {
          read_write "/repo"
          read_only  "/repo/.git"
        }

        service worker {
          root "/repo"
          trigger interval { every 1s }
          on_trigger {
            in_sandbox carve { run_cmd "true" }
          }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(0),
        "an overlapping rw/ro carve-out validates; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
