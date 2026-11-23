//! The toolchain pin: **CI and the gate run one clippy.**
//!
//! `ci.yml` installs the toolchain `clippy.toml` was written for, by its exact release, and
//! `tools/bcx` refuses any other. A channel name such as `stable` would move CI to a clippy
//! that can name a module item kind `clippy.toml` does not list. The workspace reads no YAML,
//! so the test reads `ci.yml` as text, as `ci_trigger.rs` does.

use std::fs;

/// The repository root, reached from this crate the way the `llms.txt` contract reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The values of the `toolchain:` lines of a workflow, each with its trailing comment and
/// quotes taken off.
fn toolchains(workflow: &str) -> Vec<&str> {
    workflow
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("toolchain:"))
        .map(|value| {
            let value = value.split('#').next().unwrap_or_default();
            value.trim().trim_matches(['"', '\''])
        })
        .collect()
}

/// Whether `value` is an exact release, three numbers joined by dots, and no channel name.
fn is_release(value: &str) -> bool {
    let parts: Vec<&str> = value.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

#[test]
fn ci_pins_one_exact_toolchain_release() {
    let workflow =
        fs::read_to_string(format!("{REPO_ROOT}/.github/workflows/ci.yml")).expect("read ci.yml");
    let found = toolchains(&workflow);
    assert!(
        matches!(found.as_slice(), [pin] if is_release(pin)),
        "ci.yml must hold exactly one `toolchain:` line, an exact X.Y.Z release and no channel \
         name, so CI and `tools/bcx` run one clippy; found {found:?}"
    );
}

#[test]
fn a_release_is_three_numbers_and_a_channel_is_not() {
    for release in ["1.99.1", "1.100.0"] {
        assert!(is_release(release), "{release} is a release");
    }
    for other in [
        "stable",
        "beta",
        "nightly",
        "1.99",
        "1.99.1-beta",
        "1.99.x",
        "",
    ] {
        assert!(!is_release(other), "{other:?} is not a release");
    }
}

#[test]
fn a_toolchain_line_is_read_without_its_quotes_or_comment() {
    let flow = "      - uses: x\n        with:\n          toolchain: \"1.99.1\" # pin\n";
    assert_eq!(toolchains(flow), ["1.99.1"]);
    assert_eq!(toolchains("name: CI\n"), Vec::<&str>::new());
}
