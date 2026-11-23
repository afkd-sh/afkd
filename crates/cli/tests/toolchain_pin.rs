//! The toolchain pin: **CI and the gate run one clippy.**
//!
//! `rust-toolchain.toml` names the toolchain `clippy.toml` was written for, by its exact
//! release, so rustup runs it in the repo whatever the machine's default is. `tools/bcx` reads
//! the pin from it and refuses any other rustc, and every workflow installs what the file names.
//! A channel name such as `stable` would move CI to a clippy that can name a module item kind
//! `clippy.toml` does not list, and a second copy of the release in a workflow could drift. The
//! workspace reads no TOML or YAML here, so the tests read both as text, as `tools/bcx` and
//! `ci_trigger.rs` do.

use std::fs;

/// The repository root, reached from this crate the way the `llms.txt` contract reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The values of the `channel = ` lines of a toolchain file, each with its trailing comment
/// and quotes taken off.
fn channels(file: &str) -> Vec<&str> {
    file.lines()
        .filter_map(|line| line.trim_start().strip_prefix("channel"))
        .filter_map(|rest| rest.trim_start().strip_prefix('='))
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
fn rust_toolchain_toml_pins_one_exact_toolchain_release() {
    let file = fs::read_to_string(format!("{REPO_ROOT}/rust-toolchain.toml"))
        .expect("read rust-toolchain.toml");
    let found = channels(&file);
    assert!(
        matches!(found.as_slice(), [pin] if is_release(pin)),
        "rust-toolchain.toml must hold exactly one `channel`, an exact X.Y.Z release and no \
         channel name, so CI and `tools/bcx` run one clippy; found {found:?}"
    );
}

#[test]
fn no_workflow_holds_a_second_copy_of_the_release() {
    let dir = format!("{REPO_ROOT}/.github/workflows");
    let mut read = 0;
    for entry in fs::read_dir(&dir).expect("read the workflows dir") {
        let path = entry.expect("workflow dir entry").path();
        if path.extension().is_none_or(|ext| ext != "yml") {
            continue;
        }
        let workflow = fs::read_to_string(&path).expect("read a workflow");
        let name = path.file_name().expect("workflow name").to_string_lossy();
        for line in workflow.lines() {
            let code = line.split('#').next().unwrap_or_default();
            assert!(
                !code.trim_start().starts_with("toolchain:")
                    && !code.contains("dtolnay/rust-toolchain"),
                "{name} names a toolchain of its own in `{}`; `rustup toolchain install` reads \
                 rust-toolchain.toml, the one place the release is written",
                line.trim()
            );
        }
        read += 1;
    }
    assert!(read > 0, "no workflow found under {dir}");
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
fn a_channel_line_is_read_without_its_quotes_or_comment() {
    let file = "[toolchain]\nchannel = \"1.100.0\" # pin\ncomponents = [\"clippy\"]\n";
    assert_eq!(channels(file), ["1.100.0"]);
    assert_eq!(
        channels("[toolchain]\nprofile = \"minimal\"\n"),
        Vec::<&str>::new()
    );
}
