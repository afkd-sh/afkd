//! The item order `clippy.toml` configures: **a `mod` declaration after another item is
//! refused.**
//!
//! Each test builds a dependency-free crate in a tempdir of its own, with a copy of the repo's
//! `clippy.toml` and `rust-toolchain.toml` and the one lint table the root `Cargo.toml` sets
//! for the order, and runs `cargo clippy -- -D warnings` on it, as CI's Clippy step does on the
//! workspace. The tempdir sits outside the repo, where rustup would fall back to the machine's
//! default, so the copied `rust-toolchain.toml` makes the fixture run the pin too. A clippy
//! that does not accept `clippy.toml` fails the first test, so it also shows the pinned
//! toolchain and the config agree.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

/// The repository root, reached from this crate the way the `llms.txt` contract reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The fixture's manifest: no dependencies, and the order lint on as the root `Cargo.toml`
/// sets it.
const MANIFEST: &str = r#"[package]
name = "item-order-fixture"
version = "0.0.0"
edition = "2021"
publish = false

[lints.clippy]
arbitrary_source_item_ordering = "warn"
"#;

/// A `lib.rs` in the order `clippy.toml` configures: an import, a module, then a fn.
const ORDERED: &str = "use std::fmt::Debug;

pub mod inner {}

pub fn show(value: &impl Debug) -> String {
    format!(\"{value:?}\")
}
";

/// A `lib.rs` with its `fn` before its `mod` declaration.
const MOD_AFTER_FN: &str = "pub fn show() {}

pub mod inner {}
";

/// Runs `cargo clippy --offline -- -D warnings` on a fixture crate whose `lib.rs` is `lib`.
fn clippy_on(lib: &str) -> Output {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    fs::write(root.join("Cargo.toml"), MANIFEST).expect("write Cargo.toml");
    for file in ["clippy.toml", "rust-toolchain.toml"] {
        fs::copy(Path::new(REPO_ROOT).join(file), root.join(file))
            .unwrap_or_else(|err| panic!("copy {file}: {err}"));
    }
    fs::create_dir(root.join("src")).expect("mk src");
    fs::write(root.join("src/lib.rs"), lib).expect("write lib.rs");
    Command::new("cargo")
        .args(["clippy", "--offline", "--", "-D", "warnings"])
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .output()
        .expect("run cargo clippy")
}

#[test]
fn clippy_accepts_the_configured_order() {
    let out = clippy_on(ORDERED);

    assert!(
        out.status.success(),
        "clippy refused a lib.rs in the configured order, or clippy.toml itself:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn clippy_refuses_a_mod_declaration_after_a_fn() {
    let out = clippy_on(MOD_AFTER_FN);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "clippy passed a mod declared after a fn:\n{stderr}"
    );
    assert!(
        stderr.contains("arbitrary_source_item_ordering")
            || stderr.contains("arbitrary-source-item-ordering"),
        "clippy refused for another reason than the item order:\n{stderr}"
    );
    assert!(
        stderr.contains("src/lib.rs:3") && stderr.contains("pub mod inner {}"),
        "clippy did not point at the mod declaration:\n{stderr}"
    );
}
