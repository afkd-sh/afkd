//! afkd **unit-drive base layer**: the spine a plugin trigger runs on (ADR-0082 §4).
//!
//! Every slice here depends only on `afkd_lang`/`afkd_engine` + std and names no
//! upstream concept:
//!
//! - the **unit-drive spine** ([`drive`]): the whole poll → claim → attempt →
//!   terminal-lifecycle loop, as [`UnitTrigger`](drive::UnitTrigger) over a
//!   [`ForgeUnits`](drive::ForgeUnits) half — the identity resolve, the stale-claim
//!   reap (ADR-0059), the claim journalling, the §5 run-id mint, the scratch layout
//!   write, the attempt bound and its three-way [`UnitOutcome`](drive::UnitOutcome),
//!   the caught-panic path, and the poll cadence;
//! - the **drive scaffold**: the panic-payload renderer ([`panic_message`]), the fixed
//!   brief filename ([`TASK_FILE`]), the untrusted-text frame the spine writes it under
//!   ([`brief`]), and the shared timestamp reader ([`rfc3339`]);
//! - the **claim marker** ([`claim`]): the predicate that recognizes a claim comment
//!   on a unit, and the cadence a held claim is renewed at;
//! - the **comment watch** ([`watch`]): the follow-up loop that folds new comments on
//!   a claimed unit back into its run.
//!
//! What an upstream's own vocabulary decides — its endpoints, its eligibility rule, how
//! a win is *shown* on the unit, and the lifecycle actions — lives in the plugin, which
//! the `app` crate's `PluginUnits` speaks to over the wire (ADR-0006: the core names no
//! upstream; a plugin's own word for itself crosses as data). The crate DAG points one
//! way: `lang ◀ engine ◀ forge ◀ app` — above the core, below `app`, never a core
//! crate.

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod brief;
pub mod claim;
pub mod drive;
pub mod rfc3339;
pub mod watch;

/// The Markdown brief written at the scratch directory's root (becomes the agent's
/// prompt via a `run_agent` step's `prompt_file` override referencing it by its
/// literal path).
///
/// The spine writes this one entry under [`brief::framed`] — a header naming the item's
/// source and marking everything below it as data, since its contents are a third
/// party's text (ADR-0081).
pub const TASK_FILE: &str = "task.md";

/// Render a caught panic payload as a readable line. Rust's common panic payloads
/// are `&str` / `String`; anything else falls back to a generic note.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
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
        assert_eq!(panic_message(&"boom".to_string()), "boom");
        assert_eq!(panic_message(&42i32), "non-string panic payload");
    }
}
