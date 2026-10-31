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
#![allow(
    clippy::assert_is_empty,
    clippy::duration_suboptimal_units,
    clippy::items_after_statements,
    clippy::manual_assert,
    clippy::needless_pass_by_value,
    clippy::redundant_closure_for_method_calls,
    clippy::semicolon_if_nothing_returned,
    clippy::used_underscore_binding,
    reason = "cleared by the next issue"
)]

pub mod brief;
pub mod claim;
pub mod drive;
pub mod rfc3339;
pub mod watch;

/// The brief written at the scratch directory's root, under [`brief::framed`] since its
/// contents are a third party's text.
pub const TASK_FILE: &str = "task.md";

/// Renders a caught panic payload as a readable line. Rust's common panic payloads
/// are `&str` / `String`; anything else falls back to a generic note.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_message_renders_string_and_non_string_payloads() {
        // The common `&str`/`String` panic payloads render verbatim; any other payload type
        // (here an `i32`) falls back to the generic note rather than being lost.
        assert_eq!(panic_message(&"boom"), "boom");
        assert_eq!(panic_message(&"boom".to_owned()), "boom");
        assert_eq!(panic_message(&42i32), "non-string panic payload");
    }
}
