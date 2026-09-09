//! afkd **Trello** board+trigger provider (ADR-0006 §3).
//!
//! The real [`afkd_engine::trigger::Trigger`] for a Trello board: it claims
//! cards over the Trello REST API and fires the service's
//! [`afkd_engine::step::StepsRunner`] once per claimed card. The poll → claim →
//! attempt → terminal *drive* around that is [`afkd_forge`]'s, shared with the six
//! forge triggers; what this crate owns is the vendor half — the comment-lock
//! claim, the eligibility gates, the brief and the lifecycle actions
//! ([`trigger::TrelloCardUnits`]). The network REST mapping lives behind a mockable
//! [`board::BoardClient`] seam (with an in-memory `MockBoard` for offline tests), so
//! the trigger's logic is unit-tested with no network. This is the single
//! Trello-aware crate — the engine and config never name it; only the wiring
//! crate ([`afkd-app`]) reaches it, behind the trigger seam.
//!
//! [`afkd-app`]: https://docs.rs/afkd-app
//!
//! The crate DAG points one way (`config ◀ engine ◀ forge ◀ trello`): it
//! implements the engine's trigger seam using only engine seams, the
//! vendor-blind [`afkd_forge`] base layer (the HTTP spine, the per-run file log,
//! the RFC-3339 reader) and std — it spawns no children, so it needs no `system`
//! edge. It parses/validates its settings from the generic
//! [`afkd_config::SettingsTree`] and owns its own
//! [`ListPosition`]/[`LifecycleAction`] vocabulary — the core names no vendor.

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

/// Repo-wide proptest sample count: every `proptest!` block in this crate draws this
/// many cases, four times proptest's stock 256. `PROPTEST_CASES` overrides it — the
/// `proptest!` macro passes its config expression through
/// [`proptest::test_runner::contextualize_config`], which reads the environment last —
/// so a deep-fuzz CI job can dial it up without touching the source.
#[cfg(test)]
pub(crate) const DEFAULT_PROPTEST_CASES: u32 = 1024;

pub mod board;
pub mod client;
pub mod settings;
pub mod trigger;
mod watch_card;

pub use board::{BoardClient, BoardError, Card, Comment};
pub use client::TrelloClient;
// The forge spine's slow-call threshold, re-exported so the wiring crate can name
// it when it installs the sink on the client: `afkd-app` depends on this crate but
// not on `afkd-forge`, and the constant belongs beside the timeouts it sits with.
pub use afkd_forge::http::SLOW_CALL_THRESHOLD;
pub use settings::{
    board_config, derive_board_id, settings_keys, BoardConfig, DiscussWith, LifecycleAction,
    ListPosition, MemberRef, DURATION_KEYS,
};
pub use trigger::{TrelloCardUnits, TrelloTrigger, TriggerIdentity};

/// The trigger-kind token this provider serves (ADR-0006 §3). The config root
/// stores only an opaque `kind` string; this literal lives in the vendor crate.
pub const TRIGGER_KIND: &str = "trello";

/// The dashboard's display noun for [`TRIGGER_KIND`] — the `Trigger` cell's described
/// cadence (`afkd_app`'s `trigger_label`), Title-Cased per ADR-0032. It lives beside the
/// kind so a vendor rename carries its display name with it and a new vendor arrives
/// already named; the wiring crate imports it, never a literal.
pub const TRIGGER_DISPLAY_NAME: &str = "Trello";

#[cfg(test)]
mod kind_tests {
    use super::*;

    /// The kind token is the config-facing wire word (ADR-0006 §3): a service's
    /// `trigger <kind>` line spells it, so it is pinned to its literal — and its display
    /// noun beside it, since that one crosses to the dashboard's `Trigger` column.
    #[test]
    fn the_kind_token_and_its_display_noun_are_stable() {
        assert_eq!(TRIGGER_KIND, "trello");
        assert_eq!(TRIGGER_DISPLAY_NAME, "Trello");
    }
}
