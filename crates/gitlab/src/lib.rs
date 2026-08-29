//! afkd **GitLab** issue+MR-review trigger provider (ADR-0041, parallel to
//! ADR-0031's Gitea provider).
//!
//! Two real [`afkd_engine::trigger::Trigger`]s for a GitLab project:
//! [`GitlabIssueTrigger`] claims eligible issues and drives each through the
//! service's [`afkd_engine::step::StepsRunner`]; [`GitlabMrReviewTrigger`] polls
//! the bot's own open merge requests and re-fires whenever a human leaves a note
//! newer than the bot's last word. Both claim with a `[afkd-claim]` marker note
//! (the decision is `afkd_forge::claim`'s) and reflect lifecycle back via GitLab's
//! native assignee/label/state primitives. Each trigger's `drive` is strictly serial —
//! one claimed unit runs to completion before the next poll (no fan-out), the same
//! model `crates/gitea` uses.
//!
//! The network REST mapping lives behind a mockable [`client::GitlabClient`] seam
//! (with an in-memory `MockClient` for offline tests), so both triggers'
//! claim/eligibility/watermark logic is unit-tested with **no network**. This is
//! the single GitLab-aware crate — the engine and config never name it; only the
//! wiring crate ([`afkd-app`]) reaches it, behind the trigger seam.
//!
//! [`afkd-app`]: https://docs.rs/afkd-app
//!
//! The crate DAG points one way (`config ◀ engine ◀ gitlab`): it implements the
//! engine's trigger seam using only engine + forge seams + std. It parses/validates
//! its settings from the generic [`afkd_config::SettingsTree`] and owns its own
//! [`LifecycleAction`]/credential vocabulary — the core names no vendor (ADR-0006).
//!
//! GitLab carries the genuine structural divergences from the Gitea template: an
//! id+username [`client::User`] identity (assignment writes numeric ids), an
//! [`client::ItemKind`] split between `/issues/:iid` and `/merge_requests/:iid`, a
//! one-`PUT` lifecycle with label removal by name, and MR feedback as **notes**
//! (there is no separate review list).

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod client;
pub mod common;
pub mod settings;
pub mod trigger_issue;
pub mod trigger_mr;
mod watch_unit;

pub use client::{
    gitlab_api_base, Gitlab, GitlabClient, GitlabError, Issue, ItemKind, MergeRequest, Note,
    Project, User,
};
pub use settings::{
    issue_config, mr_review_config, settings_keys, GitlabConfig, LifecycleAction, DURATION_KEYS,
};
pub use trigger_issue::GitlabIssueTrigger;
pub use trigger_mr::GitlabMrReviewTrigger;

/// The issue trigger's kind token (ADR-0041). The config root stores only an
/// opaque `kind` string; this literal lives in the vendor crate.
pub const ISSUE_TRIGGER_KIND: &str = "gitlab";

/// The MR-review trigger's kind token (ADR-0041). Distinct from
/// [`ISSUE_TRIGGER_KIND`] so a service fires on exactly one of the two loops.
pub const MR_REVIEW_TRIGGER_KIND: &str = "gitlab_mr_review";

/// The dashboard's display noun for [`ISSUE_TRIGGER_KIND`] — the `Trigger` cell's
/// described cadence (`afkd_app`'s `trigger_label`), Title-Cased per ADR-0032 (leading
/// capital only; `issues` is a word, not an acronym). It lives beside the kind so a vendor
/// rename carries its display name with it; the wiring crate imports it, never a literal.
pub const ISSUE_TRIGGER_DISPLAY_NAME: &str = "GitLab issues";

/// The dashboard's display noun for [`MR_REVIEW_TRIGGER_KIND`], the twin of
/// [`ISSUE_TRIGGER_DISPLAY_NAME`]. `MRs` keeps its acronym shape.
pub const MR_REVIEW_TRIGGER_DISPLAY_NAME: &str = "GitLab MRs";

#[cfg(test)]
mod kind_tests {
    use super::*;

    /// The two tokens are the config-facing wire words (ADR-0006 §3): a service's
    /// `trigger <kind>` line spells one of them, so each is pinned to its literal — and
    /// its display noun beside it, since those cross to the dashboard's `Trigger` column.
    #[test]
    fn the_two_kind_tokens_are_distinct_and_stable() {
        assert_eq!(ISSUE_TRIGGER_KIND, "gitlab");
        assert_eq!(MR_REVIEW_TRIGGER_KIND, "gitlab_mr_review");
        assert_eq!(ISSUE_TRIGGER_DISPLAY_NAME, "GitLab issues");
        assert_eq!(MR_REVIEW_TRIGGER_DISPLAY_NAME, "GitLab MRs");
    }
}
