//! End-to-end guard on the config behind the shared [`sandbox_confinement_usable`]
//! preflight (ADR-0015 §2), through the real binary's `validate` subcommand: name resolution
//! is a load-time check, so the probe is provable without ever spawning a confined process —
//! host-independent and free of any `bwrap` requirement.
//!
//! Live confinement enforcement (deny-outside writes, `network none`) is proven
//! separately and at the OS layer by `crates/app/tests/live_bwrap_confinement.rs`
//! (gated on `bwrap` + user namespaces) and the deterministic `afkd-sandbox` /
//! `afkd-bwrap` unit + `policy_argv` integration suites. That split is recorded in
//! `docs/test-coverage-matrix.md`.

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
