//! End-to-end tests of `in_sandbox` **named-reference resolution** through the
//! real binary (ADR-0015 §2). These deliberately use the `validate` subcommand
//! rather than `run`: name resolution is a load-time check
//! (`reject_unknown_in_sandbox_refs`), so it is provable without ever spawning a
//! confined process — host-independent and free of any `bwrap` requirement.
//!
//! Live confinement enforcement (deny-outside writes, `network none`) is proven
//! separately and at the OS layer by `crates/app/tests/live_bwrap_confinement.rs`.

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
