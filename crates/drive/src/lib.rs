//! afkd's unit-drive base layer: the spine a plugin trigger runs on (ADR-0082). It names
//! no upstream concept; what an upstream's vocabulary decides lives in the plugin, which
//! the `app` crate speaks to over the wire. Above the core, below `app`.

#![deny(clippy::expect_used)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]
pub mod brief;
pub mod claim;
pub mod rfc3339;
pub mod spine;
pub mod watch;

/// The brief's folder at the scratch directory's root: its [`TASK_FILE`] README and the
/// files the README links beside it, each written byte for byte.
pub const TASK_DIR: &str = "task";

/// The brief's README inside [`TASK_DIR`], the one entry written under [`brief::framed`]
/// since its contents are a third party's text.
pub const TASK_FILE: &str = "task/README.md";
