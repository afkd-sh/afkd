//! End-to-end tests for the service-level `sandbox NAME` property and the
//! looser-nested-in-stricter **widening** validation warning, driven through the
//! real `afkd` binary (ADR-0015 §2, ADR-0011 §2).
//!
//! These exercise the **`validate` subcommand surface**, which is where the
//! property and the warning are observable host-independently: a service
//! `sandbox NAME` resolves (exit 0) or faults on an unknown name (exit 1); a
//! looser-in-stricter config loads (exit 0) and prints a widening warning naming
//! both scopes and the axis, while a purely-tightening config prints none. All are
//! load-time facts, provable without spawning a confined process.
//!
//! **Why no run-lifecycle confinement test here.** This mirrors the deliberate
//! split `e2e_sandbox.rs` records: live OS confinement is proven at the **confiner
//! layer** by `crates/app/tests/live_bwrap_confinement.rs` (it drives the composed
//! `SandboxStack` → `BwrapConfiner` directly and asserts real deny-outside / network
//! isolation), *not* through the binary's TUI lifecycle — a confined `run_cmd` body
//! spawned through `afkd -i` is not observable via on-disk markers here (the same is
//! true of a hand-written `in_sandbox` body, so it is a property of the lifecycle
//! spawn path, not of this feature). The service `sandbox` property is **strict
//! sugar** over an outermost `in_sandbox`: that it wraps `init`/`run`/`cleanup`
//! identically is proven structurally by
//! `afkd_app` → `service_sandbox_property_wraps_lifecycle_bodies_outermost`, and the
//! `in_sandbox` mechanism it desugars to is what the confiner suite enforces. That
//! split is recorded in `docs/test-coverage-matrix.md`.

mod common;

use common::*;

// ── The `validate` binary surface ───────────────────────────────────────────

/// A service whose `sandbox NAME` names a defined top-level `sandbox` validates
/// cleanly (exit 0): the property resolves exactly as an `in_sandbox` step does.
#[test]
fn service_sandbox_property_referencing_a_defined_sandbox_validates() {
    let dir = dir_with_config(
        r#"
        sandbox locked { network none }

        service worker {
          sandbox locked
          trigger interval { every 1s }
          run { run_cmd "true" }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(0),
        "a defined service sandbox reference validates; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A service whose `sandbox NAME` names no defined sandbox is rejected at load
/// (exit 1) with an `unknown sandbox` diagnostic naming the ref — the SAME fault an
/// `in_sandbox` step raises (the property is sugar over one).
#[test]
fn service_sandbox_property_referencing_an_undefined_sandbox_is_rejected() {
    let dir = dir_with_config(
        r#"
        sandbox locked { network none }

        service worker {
          sandbox lockd
          trigger interval { every 1s }
          run { run_cmd "true" }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(1),
        "an undefined service sandbox reference fails validation"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unknown sandbox") && stderr.contains("lockd"),
        "diagnostic names the unresolved sandbox; stderr=\n{stderr}"
    );
}

/// A looser sandbox nested inside a stricter one **loads** (exit 0) and prints a
/// widening warning to stderr naming both scopes and the widening axis — a warning,
/// never a fault (the run still proceeds).
#[test]
fn a_looser_sandbox_nested_in_a_stricter_one_warns_but_validates() {
    let dir = dir_with_config(
        r#"
        sandbox strict { network none }
        sandbox loose  { network host }

        service worker {
          trigger interval { every 1s }
          run {
            in_sandbox strict {
              in_sandbox loose { run_cmd "true" }
            }
          }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(
        out.status.code(),
        Some(0),
        "a widening nest is a warning, not a fault — it still validates; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("loose")
            && stderr.contains("strict")
            && stderr.contains("widens")
            && stderr.contains("network"),
        "the widening warning names both scopes and the axis; stderr=\n{stderr}"
    );
}

/// A purely-tightening nest (inner narrows the enclosing meet) validates with **no**
/// widening warning — the lint fires only on a genuine widening.
#[test]
fn a_purely_tightening_nest_prints_no_widening_warning() {
    let dir = dir_with_config(
        r#"
        sandbox wide   { network host }
        sandbox narrow { network none }

        service worker {
          trigger interval { every 1s }
          run {
            in_sandbox wide {
              in_sandbox narrow { run_cmd "true" }
            }
          }
        }
        "#,
    );

    let out = run_subcommand(dir.path(), "validate");

    assert_eq!(out.status.code(), Some(0), "a tightening nest validates");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("widens"),
        "a tightening nest must print no widening warning; stderr=\n{stderr}"
    );
}
