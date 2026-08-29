//! afkd **Gitea** issue+PR-review trigger provider (ADR-0031).
//!
//! Two real [`afkd_engine::trigger::Trigger`]s for a Gitea repository (or org):
//! [`GiteaIssueTrigger`] claims eligible issues and drives each through the
//! service's [`afkd_engine::step::StepsRunner`]; [`GiteaPrReviewTrigger`] polls
//! the bot's own open pull requests and re-fires whenever a human leaves feedback
//! newer than the bot's last word. Both reflect lifecycle back via Gitea's native
//! assignee/label/state primitives. Each trigger's `drive` is strictly serial —
//! one claimed unit runs to completion before the next poll (no fan-out), the same
//! model `crates/trello` uses.
//!
//! The network REST mapping lives behind a mockable [`client::GiteaClient`] seam
//! (with an in-memory `MockClient` for offline tests), so both triggers'
//! claim/eligibility/watermark logic is unit-tested with **no network**. This is
//! the single Gitea-aware crate — the engine and config never name it; only the
//! wiring crate ([`afkd-app`]) reaches it, behind the trigger seam.
//!
//! [`afkd-app`]: https://docs.rs/afkd-app
//!
//! The crate DAG points one way (`config ◀ engine ◀ gitea`): it implements the
//! engine's trigger seam using only engine + forge seams + std (it spawns no
//! children, so it needs no `system` edge). It parses/validates its settings from
//! the generic [`afkd_config::SettingsTree`] and owns its own
//! [`LifecycleAction`]/credential vocabulary — the core names no vendor (ADR-0006).

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod client;
pub mod common;
pub mod settings;
pub mod trigger_issue;
pub mod trigger_pr;
mod watch_issue;

pub use client::{
    Gitea, GiteaClient, GiteaError, Issue, IssueComment, Label, PullRequest, Repo, Review, User,
};
pub use settings::{
    issue_config, pr_review_config, settings_keys, DiscussWith, GiteaConfig, LifecycleAction,
    DURATION_KEYS,
};
pub use trigger_issue::GiteaIssueTrigger;
pub use trigger_pr::GiteaPrReviewTrigger;

/// The issue trigger's kind token (ADR-0031 Capability 1). The config root stores
/// only an opaque `kind` string; this literal lives in the vendor crate.
pub const ISSUE_TRIGGER_KIND: &str = "gitea";

/// The PR-review trigger's kind token (ADR-0031 Capability 3). Distinct from
/// [`ISSUE_TRIGGER_KIND`] so a service fires on exactly one of the two loops.
pub const PR_REVIEW_TRIGGER_KIND: &str = "gitea_pr_review";

/// The dashboard's display noun for [`ISSUE_TRIGGER_KIND`] — the `Trigger` cell's
/// described cadence (`afkd_app`'s `trigger_label`), Title-Cased per ADR-0032 (leading
/// capital only; `issues` is a word, not an acronym). It lives beside the kind so a vendor
/// rename carries its display name with it; the wiring crate imports it, never a literal.
pub const ISSUE_TRIGGER_DISPLAY_NAME: &str = "Gitea issues";

/// The dashboard's display noun for [`PR_REVIEW_TRIGGER_KIND`], the twin of
/// [`ISSUE_TRIGGER_DISPLAY_NAME`]. `PRs` keeps its acronym shape.
pub const PR_REVIEW_TRIGGER_DISPLAY_NAME: &str = "Gitea PRs";

#[cfg(test)]
mod kind_tests {
    use super::*;

    /// The two tokens are the config-facing wire words (ADR-0006 §3): a service's
    /// `trigger <kind>` line spells one of them, so each is pinned to its literal — and
    /// its display noun beside it, since those cross to the dashboard's `Trigger` column.
    #[test]
    fn the_two_kind_tokens_are_distinct_and_stable() {
        assert_eq!(ISSUE_TRIGGER_KIND, "gitea");
        assert_eq!(PR_REVIEW_TRIGGER_KIND, "gitea_pr_review");
        assert_eq!(ISSUE_TRIGGER_DISPLAY_NAME, "Gitea issues");
        assert_eq!(PR_REVIEW_TRIGGER_DISPLAY_NAME, "Gitea PRs");
    }
}
