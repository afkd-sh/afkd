//! Drive scaffolding shared by both GitLab triggers (ADR-0041): the env/scratch
//! spellings, the credentials-env builder, the lifecycle-action executor over the
//! [`GitlabClient`] seam, and the native assignee + `afkd::claimed`-label claim with
//! its pure race decision.
//!
//! These are vendor-internal names and decisions — the engine names none of them
//! (ADR-0006). The two triggers differ only in their eligibility/watermark logic
//! and the [`ItemKind`] they act on (issues vs. merge requests); everything here is
//! identical between them and so lives in one place.
//!
//! GitLab's identity is an id **and** a username: the claim writes and compares
//! numeric assignee ids ([`won_claim`]), while the `author_me` filter and the
//! note-author watermark (in the triggers) compare usernames. This is the one deep
//! divergence from Gitea's login-only `me: &str`.

use std::collections::BTreeMap;

use afkd_engine::run_ref;
use afkd_engine::step::RunFacts;

use crate::client::{GitlabClient, GitlabError, ItemKind, Project, User};
use crate::settings::{GitlabConfig, LifecycleAction};

// The vendor-blind file vocabulary + renderers live in the forge base layer;
// re-export them so the crate-internal surface (`crate::common::…`) this crate's
// client mocks, briefs and scratch layouts use is unchanged. The drive's own
// scaffold (`RunFileLog`, `unit_run_name`, `panic_message`) is reached only by
// `afkd_forge::drive` now, so it is no longer re-exported here.
pub use afkd_forge::{
    lock, render_feedback_section, FeedbackItem, ISSUE_DIR, NUMBER_FILE, TASK_FILE,
};

/// The in-progress label the claim adds (and `on_fail` removes by name). A fixed
/// internal name, like Gitea's `afkd/claimed` marker (ADR-0041). GitLab labels are
/// commonly scoped, so this uses the `::` convention.
pub const CLAIMED_LABEL: &str = "afkd::claimed";

/// The scratch sub-location holding the bare MR iid (MR-review trigger).
pub(crate) const MR_DIR: &str = "mr";

/// Env var carrying the personal/project access token to the worker child.
pub const ENV_TOKEN: &str = "GITLAB_TOKEN";
/// Env var carrying the instance base URL to the worker child.
pub const ENV_BASE_URL: &str = "GITLAB_BASE_URL";
/// Env var carrying the active project (raw setting) to the worker child.
pub(crate) const ENV_PROJECT: &str = "GITLAB_PROJECT";
/// Env var carrying the active issue iid to the worker child.
pub const ENV_ISSUE_NUMBER: &str = "GITLAB_ISSUE_NUMBER";
/// Env var carrying the active MR iid to the worker child.
pub(crate) const ENV_MR_NUMBER: &str = "GITLAB_MR_NUMBER";
/// Env var carrying the active MR's source branch to the worker child.
pub(crate) const ENV_MR_BRANCH: &str = "GITLAB_MR_BRANCH";

/// The credentials merged into every run's environment: the token and base URL
/// (the project + number are per-unit and merged at run time). Built once from
/// `cfg` at trigger construction, mirroring Gitea's `creds_env`.
pub fn creds_env(cfg: &GitlabConfig) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert(ENV_TOKEN.to_string(), cfg.token.clone());
    env.insert(ENV_BASE_URL.to_string(), cfg.base_url.clone());
    env
}

/// The in-flight key for a unit: `project#iid`.
pub fn unit_key(project: &Project, iid: u64) -> String {
    format!("{}#{iid}", project.raw())
}

/// Run a lifecycle moment's actions in order, stopping at the first failure.
/// Returns the first error so the caller can log it (the caller treats any error
/// as "this moment did not fully apply").
///
/// `facts` are the [`RunFacts`] the run that just finished produced (duration,
/// cost, turns, tokens, outcome) — the terminal `on_done`/`on_fail` dispatch hands
/// them in so an action can read what the run actually did. The pre-run `on_claim`
/// dispatch (no run yet) passes [`RunFacts::none`]. A `comment` action interpolates
/// its `@{run:…}` references against them in [`do_action`] (ADR-0064).
pub fn apply_actions(
    client: &dyn GitlabClient,
    project: &Project,
    kind: ItemKind,
    iid: u64,
    actions: &[LifecycleAction],
    me: &User,
    facts: &RunFacts,
) -> Result<(), GitlabError> {
    for action in actions {
        do_action(client, project, kind, iid, action, me, facts)?;
    }
    Ok(())
}

/// Carry out one (already-flattened) lifecycle action against an issue/MR.
///
/// `LabelRemove` removes the single named label via `remove_labels` (**never** an
/// all-clearing path — GitLab has none); no name→id lookup is needed. `Close` uses
/// the `close` state event.
pub fn do_action(
    client: &dyn GitlabClient,
    project: &Project,
    kind: ItemKind,
    iid: u64,
    action: &LifecycleAction,
    me: &User,
    facts: &RunFacts,
) -> Result<(), GitlabError> {
    match action {
        LifecycleAction::AssignMe => client.set_assignees(project, kind, iid, &[me.id]),
        LifecycleAction::Unassign => client.set_assignees(project, kind, iid, &[]),
        LifecycleAction::LabelAdd(name) => client.add_label(project, kind, iid, name),
        LifecycleAction::LabelRemove(name) => client.remove_label(project, kind, iid, name),
        LifecycleAction::Close => client.set_state(project, kind, iid, "close"),
        // Interpolate `@{run:…}` against the finishing run's facts (ADR-0064). The
        // settings parser has already proven every reference legal for this moment.
        LifecycleAction::Comment(text) => client
            .post_comment(project, kind, iid, &run_ref::substitute(text, facts))
            .map(|_| ()),
    }
}

/// The pure claim decision: we won iff the re-read shows us assigned (by **id**)
/// and **no** rival assignee landed. GitLab serializes assignee writes server-side,
/// so the re-read after the claim `PUT` reflects whoever wrote last.
pub fn won_claim(assignees: &[User], me: &User) -> bool {
    let mine = assignees.iter().any(|u| u.id == me.id);
    let rival = assignees.iter().any(|u| u.id != me.id);
    mine && !rival
}

/// Claim item `iid` (of `kind`) for `me`: assign us + add the `afkd::claimed`
/// label, then re-read the assignees and decide via [`won_claim`]. Returns whether
/// we won. On a lost race the claim is released (remove the label by name + clear
/// assignees) so the rival keeps it. The claim runs in the drive loop **before**
/// `on_claim`.
pub(crate) fn claim_item(
    client: &dyn GitlabClient,
    project: &Project,
    kind: ItemKind,
    iid: u64,
    me: &User,
) -> Result<bool, GitlabError> {
    client.set_assignees(project, kind, iid, &[me.id])?;
    client.add_label(project, kind, iid, CLAIMED_LABEL)?;
    let assignees = client.get_assignees(project, kind, iid)?;
    if won_claim(&assignees, me) {
        Ok(true)
    } else {
        // Lost the race: release our claim so the winner is undisturbed.
        release_claim(client, project, kind, iid);
        Ok(false)
    }
}

/// Release afkd's claim on an issue/MR: remove the `afkd::claimed` label (by name) and
/// clear the assignees. Best-effort (a partial release is no worse than the leaked claim
/// it undoes). Shared by the lost-race branch of [`claim_item`] and the startup
/// stale-claim reaper (ADR-0059), which releases a crashed run's leftover claims so the
/// unit is retried from the top.
pub fn release_claim(client: &dyn GitlabClient, project: &Project, kind: ItemKind, iid: u64) {
    let _ = client.remove_label(project, kind, iid, CLAIMED_LABEL);
    let _ = client.set_assignees(project, kind, iid, &[]);
}

#[cfg(test)]
mod tests {
    //! No network: these drive the in-memory `MockClient`.

    use super::*;
    use crate::client::MockClient;

    fn project() -> Project {
        Project::new("group/widgets")
    }

    fn me() -> User {
        User {
            id: 1,
            username: "me".into(),
        }
    }

    #[test]
    fn won_claim_requires_us_and_no_rival() {
        let mk = |ids: &[u64]| {
            ids.iter()
                .map(|id| User {
                    id: *id,
                    username: String::new(),
                })
                .collect::<Vec<_>>()
        };
        assert!(won_claim(&mk(&[1]), &me()));
        assert!(!won_claim(&mk(&[99]), &me()));
        assert!(!won_claim(&mk(&[1, 99]), &me()));
        assert!(!won_claim(&mk(&[]), &me()));
    }

    #[test]
    fn claim_wins_when_unrivalled() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        assert!(claim_item(&c, &project(), ItemKind::Issue, 7, &me()).unwrap());
        assert_eq!(c.assignee_ids(ItemKind::Issue, 7), vec![1]);
        assert!(c.has_label(ItemKind::Issue, 7, CLAIMED_LABEL));
    }

    #[test]
    fn claim_loses_to_a_concurrent_rival_and_releases() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        c.rival_claims_next(99);
        assert!(!claim_item(&c, &project(), ItemKind::Issue, 7, &me()).unwrap());
        // We released the claim label on the way out (by name) and cleared ours.
        assert!(!c.has_label(ItemKind::Issue, 7, CLAIMED_LABEL));
        assert!(c.assignee_ids(ItemKind::Issue, 7).is_empty());
    }

    #[test]
    fn do_action_label_remove_removes_by_name() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::claimed"]);
        do_action(
            &c,
            &project(),
            ItemKind::Issue,
            7,
            &LifecycleAction::LabelRemove("afkd::claimed".into()),
            &me(),
            &RunFacts::none(),
        )
        .unwrap();
        assert!(c.actions().iter().any(|a| matches!(
            a,
            crate::client::Action::Unlabel { name, .. } if name == "afkd::claimed"
        )));
        assert!(!c.has_label(ItemKind::Issue, 7, "afkd::claimed"));
    }

    #[test]
    fn do_action_close_sets_the_close_state_event() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &[]);
        do_action(
            &c,
            &project(),
            ItemKind::Issue,
            7,
            &LifecycleAction::Close,
            &me(),
            &RunFacts::none(),
        )
        .unwrap();
        assert!(c.actions().iter().any(|a| matches!(
            a,
            crate::client::Action::State { event, .. } if event == "close"
        )));
    }

    #[test]
    fn do_action_comment_posts_the_text_on_the_kind() {
        let c = MockClient::new(1, "me");
        c.add_mr(3, 1, "me", "topic");
        do_action(
            &c,
            &project(),
            ItemKind::MergeRequest,
            3,
            &LifecycleAction::Comment("handled by afkd".into()),
            &me(),
            &RunFacts::none(),
        )
        .unwrap();
        assert!(c.actions().iter().any(|a| matches!(
            a,
            crate::client::Action::Comment { kind: ItemKind::MergeRequest, body, .. }
                if body == "handled by afkd"
        )));
    }

    #[test]
    fn apply_actions_stops_at_the_first_failure() {
        // A lifecycle moment's actions run in order; the first failure aborts the
        // rest and is returned, so a half-applied moment is surfaced (not silently
        // finished). Here the label add fails, so the following Close never runs.
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        c.fail("add label");
        let err = apply_actions(
            &c,
            &project(),
            ItemKind::Issue,
            7,
            &[
                LifecycleAction::LabelAdd("afkd::claimed".into()),
                LifecycleAction::Close,
            ],
            &me(),
            &RunFacts::none(),
        )
        .expect_err("the failing label add aborts the moment");
        assert_eq!(err.stage(), "add label");
        // The Close after the failed action never ran (no state change recorded).
        assert!(
            !c.actions()
                .iter()
                .any(|a| matches!(a, crate::client::Action::State { .. })),
            "actions after the first failure are not applied"
        );
    }

    #[test]
    fn do_action_comment_substitutes_run_facts() {
        // A `@{run:…}` comment posts the rendered facts at run end (ADR-0064), the
        // fire's own run directory name among them.
        let c = MockClient::new(1, "me");
        c.add_mr(3, 1, "me", "topic");
        let facts = RunFacts {
            outcome: afkd_engine::signal::Signal::Proceed,
            duration: std::time::Duration::from_secs(5),
            cost: 1.5,
            turns: Some(3),
            tokens: None,
            run_name: Some("260722-141802-mr-3-1".into()),
        };
        do_action(
            &c,
            &project(),
            ItemKind::MergeRequest,
            3,
            &LifecycleAction::Comment(
                "done in @{run:duration} — @{run:cost}, @{run:turns} turns — \
                 log: .afkd/runs/afkd::selfdev/@{run:name}/run.log"
                    .into(),
            ),
            &me(),
            &facts,
        )
        .unwrap();
        assert!(
            c.actions().iter().any(|a| matches!(
                a,
                crate::client::Action::Comment { body, .. }
                    if body == "done in 5.00s — $1.50, 3 turns — \
                                log: .afkd/runs/afkd::selfdev/260722-141802-mr-3-1/run.log"
            )),
            "{:?}",
            c.actions()
        );
    }
}
