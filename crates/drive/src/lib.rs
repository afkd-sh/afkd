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

/// The brief written at the scratch directory's root, under [`brief::framed`] since its
/// contents are a third party's text.
pub const TASK_FILE: &str = "task.md";
