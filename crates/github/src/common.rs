//! Drive scaffolding shared by both GitHub triggers (ADR-0041): the env/scratch
//! spellings, the credentials-env builder, the lifecycle-action executor over the
//! [`GithubClient`] seam, and the native assignee + `afkd/claimed`-label claim with
//! its pure race decision.
//!
//! These are vendor-internal names and decisions — the engine names none of them
//! (ADR-0006). The two triggers differ only in their eligibility/watermark logic;
//! everything here is identical between them and so lives in one place.
//!
//! GitHub assignment is **additive** (dedicated `add`/`remove` endpoints, not a
//! replace), so `AssignMe` adds the bot and `Unassign` removes only the bot — a
//! rival assignee that lands first still makes the claim re-read lose, keeping the
//! same lost-race safety as Gitea's replace-set claim.

use std::collections::BTreeMap;

use afkd_engine::run_ref;
use afkd_engine::step::RunFacts;

use crate::client::{GithubClient, GithubError, Issue, Repo};
use crate::settings::{GithubConfig, LifecycleAction};

// The vendor-blind file vocabulary + renderers live in the forge base layer;
// re-export them so the crate-internal surface (`crate::common::…`) this crate's
// client mocks, briefs and scratch layouts use is unchanged. The drive's own
// scaffold (`RunFileLog`, `unit_run_name`, `panic_message`) is reached only by
// `afkd_forge::drive` now, so it is no longer re-exported here.
pub use afkd_forge::{
    lock, render_feedback_section, FeedbackItem, ISSUE_DIR, NUMBER_FILE, TASK_FILE,
};

/// The in-progress label the claim adds (and `on_fail` removes by name). A fixed
/// internal name, like Gitea's `afkd/claimed` marker (ADR-0041).
pub const CLAIMED_LABEL: &str = "afkd/claimed";

/// The scratch sub-location holding the bare PR number (PR-review trigger).
pub const PR_DIR: &str = "pr";

/// Env var carrying the personal access token to the worker child.
pub const ENV_TOKEN: &str = "GITHUB_TOKEN";
/// Env var carrying the GitHub host to the worker child.
pub(crate) const ENV_HOST: &str = "GITHUB_HOST";
/// Env var carrying the active repository (`owner/name`) to the worker child.
pub const ENV_REPO: &str = "GITHUB_REPO";
/// Env var carrying the active issue number to the worker child.
pub const ENV_ISSUE_NUMBER: &str = "GITHUB_ISSUE_NUMBER";
/// Env var carrying the active PR number to the worker child.
pub const ENV_PR_NUMBER: &str = "GITHUB_PR_NUMBER";
/// Env var carrying the active PR's head branch to the worker child.
pub const ENV_PR_BRANCH: &str = "GITHUB_PR_BRANCH";

/// The credentials merged into every run's environment: the token and host (the
/// repo + number are per-unit and merged at run time). Built once from `cfg` at
/// trigger construction, mirroring Gitea's `creds_env`.
pub fn creds_env(cfg: &GithubConfig) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert(ENV_TOKEN.to_string(), cfg.token.clone());
    env.insert(ENV_HOST.to_string(), cfg.host.clone());
    env
}

/// The in-flight key for a unit: `owner/name#number`.
pub fn unit_key(repo: &Repo, number: u64) -> String {
    format!("{}#{number}", repo.full_name())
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
    client: &dyn GithubClient,
    repo: &Repo,
    index: u64,
    actions: &[LifecycleAction],
    me: &str,
    facts: &RunFacts,
) -> Result<(), GithubError> {
    for action in actions {
        do_action(client, repo, index, action, me, facts)?;
    }
    Ok(())
}

/// Carry out one (already-flattened) lifecycle action against an issue/PR.
///
/// `LabelRemove` removes the single named label via the dedicated
/// `…/labels/{name}` path (**never** the all-clearing bare `…/labels` path —
/// ADR-0041); GitHub needs no name→id lookup. `Unassign` removes only the bot,
/// not an all-clear (GitHub assignment is additive).
pub fn do_action(
    client: &dyn GithubClient,
    repo: &Repo,
    index: u64,
    action: &LifecycleAction,
    me: &str,
    facts: &RunFacts,
) -> Result<(), GithubError> {
    match action {
        LifecycleAction::AssignMe => client.add_assignees(repo, index, &[me.to_string()]),
        LifecycleAction::Unassign => client.remove_assignees(repo, index, &[me.to_string()]),
        LifecycleAction::LabelAdd(name) => client.add_label(repo, index, name),
        LifecycleAction::LabelRemove(name) => client.remove_label(repo, index, name),
        LifecycleAction::Close => client.set_state(repo, index, "closed"),
        // Interpolate `@{run:…}` against the finishing run's facts (ADR-0064). The
        // settings parser has already proven every reference legal for this moment.
        LifecycleAction::Comment(text) => client
            .post_comment(repo, index, &run_ref::substitute(text, facts))
            .map(|_| ()),
    }
}

/// The pure claim decision: we won iff the re-read shows us assigned and **no**
/// rival assignee landed. GitHub serializes assignee writes server-side, so the
/// re-read after the claim add reflects whoever wrote last; because assignment
/// is additive, a rival already assigned makes us lose (and release).
pub fn won_claim(issue: &Issue, me: &str) -> bool {
    let mine = issue.assignees.iter().any(|u| u.login == me);
    let rival = issue.assignees.iter().any(|u| u.login != me);
    mine && !rival
}

/// Claim issue/PR `index` for `me`: add the bot as assignee + add the
/// `afkd/claimed` label, then re-read and decide via [`won_claim`]. Returns whether
/// we won. On a lost race the claim is released (remove the label by name + remove
/// the bot from the assignees) so the rival keeps it. The claim runs in the drive
/// loop **before** `on_claim`.
pub fn claim_issue(
    client: &dyn GithubClient,
    repo: &Repo,
    index: u64,
    me: &str,
) -> Result<bool, GithubError> {
    client.add_assignees(repo, index, &[me.to_string()])?;
    client.add_label(repo, index, CLAIMED_LABEL)?;
    let issue = client.get_issue(repo, index)?;
    if won_claim(&issue, me) {
        Ok(true)
    } else {
        // Lost the race: release our claim so the winner is undisturbed.
        release_claim(client, repo, index, me);
        Ok(false)
    }
}

/// Release afkd's claim on an issue/PR: remove the `afkd/claimed` label and remove the
/// bot from the assignees (only ourselves — assignment is additive, never an all-clear).
/// Best-effort (a partial release is no worse than the leaked claim it undoes). Shared by
/// the lost-race branch of [`claim_issue`] and the startup stale-claim reaper (ADR-0059),
/// which releases a crashed run's leftover claims so the unit is retried from the top.
pub fn release_claim(client: &dyn GithubClient, repo: &Repo, index: u64, me: &str) {
    let _ = client.remove_label(repo, index, CLAIMED_LABEL);
    let _ = client.remove_assignees(repo, index, &[me.to_string()]);
}

#[cfg(test)]
mod tests {
    //! No network: these drive the in-memory `MockClient`.

    use super::*;
    use crate::client::{MockClient, User};

    fn repo() -> Repo {
        Repo {
            owner: "acme".into(),
            name: "widgets".into(),
        }
    }

    #[test]
    fn won_claim_requires_us_and_no_rival() {
        let mk = |logins: &[&str]| Issue {
            number: 1,
            title: String::new(),
            body: String::new(),
            state: "open".into(),
            labels: Vec::new(),
            assignees: logins
                .iter()
                .map(|l| User {
                    login: l.to_string(),
                })
                .collect(),
        };
        assert!(won_claim(&mk(&["me"]), "me"));
        assert!(!won_claim(&mk(&["rival"]), "me"));
        assert!(!won_claim(&mk(&["me", "rival"]), "me"));
        assert!(!won_claim(&mk(&[]), "me"));
    }

    #[test]
    fn claim_wins_when_unrivalled() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        assert!(claim_issue(&c, &repo(), 7, "me").unwrap());
        assert_eq!(c.assignees_of(7), vec!["me".to_string()]);
        assert!(c.has_label(7, CLAIMED_LABEL));
    }

    #[test]
    fn claim_loses_to_a_concurrent_rival_and_releases() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        c.rival_claims_next("rival");
        assert!(!claim_issue(&c, &repo(), 7, "me").unwrap());
        // We released the claim label on the way out (by name).
        assert!(!c.has_label(7, CLAIMED_LABEL));
        // And removed only ourselves; the rival keeps their assignment.
        assert_eq!(c.assignees_of(7), vec!["rival".to_string()]);
    }

    #[test]
    fn do_action_label_remove_removes_by_name() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/claimed"]);
        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::LabelRemove("afkd/claimed".into()),
            "me",
            &RunFacts::none(),
        )
        .unwrap();
        // The recorded action names the label, never the all-clearing bare path.
        assert!(c.actions().iter().any(
            |a| matches!(a, crate::client::Action::Unlabel { name, .. } if name == "afkd/claimed")
        ));
        assert!(!c.has_label(7, "afkd/claimed"));
    }

    #[test]
    fn do_action_unassign_removes_only_the_bot() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &[]);
        c.add_assignees(&repo(), 7, &["me".into(), "human".into()])
            .unwrap();
        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::Unassign,
            "me",
            &RunFacts::none(),
        )
        .unwrap();
        // Only the bot is removed; a human co-assignee is left untouched.
        assert_eq!(c.assignees_of(7), vec!["human".to_string()]);
    }

    #[test]
    fn do_action_close_sets_state_closed() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &[]);
        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::Close,
            "me",
            &RunFacts::none(),
        )
        .unwrap();
        assert!(c
            .actions()
            .iter()
            .any(|a| matches!(a, crate::client::Action::State { state, .. } if state == "closed")));
    }

    #[test]
    fn do_action_comment_posts_the_text() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &[]);
        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::Comment("handled by afkd".into()),
            "me",
            &RunFacts::none(),
        )
        .unwrap();
        assert!(c.actions().iter().any(
            |a| matches!(a, crate::client::Action::Comment { body, .. } if body == "handled by afkd")
        ));
    }

    #[test]
    fn apply_actions_stops_at_the_first_failure() {
        // A lifecycle moment's actions run in order; the first failure aborts the
        // rest and is returned, so a half-applied moment is surfaced (not silently
        // finished). Here the label add fails, so the following Close never runs.
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        c.fail("add label");
        let err = apply_actions(
            &c,
            &repo(),
            7,
            &[
                LifecycleAction::LabelAdd("afkd/claimed".into()),
                LifecycleAction::Close,
            ],
            "me",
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
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &[]);
        let facts = RunFacts {
            outcome: afkd_engine::signal::Signal::Proceed,
            duration: std::time::Duration::from_secs(5),
            cost: 1.5,
            turns: Some(3),
            tokens: None,
            run_name: Some("260722-141802-issue-7-1".into()),
        };
        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::Comment(
                "done in @{run:duration} — @{run:cost}, @{run:turns} turns — \
                 log: .afkd/runs/afkd::selfdev/@{run:name}/run.log"
                    .into(),
            ),
            "me",
            &facts,
        )
        .unwrap();
        assert!(
            c.actions().iter().any(|a| matches!(
                a,
                crate::client::Action::Comment { body, .. }
                    if body == "done in 5.00s — $1.50, 3 turns — \
                                log: .afkd/runs/afkd::selfdev/260722-141802-issue-7-1/run.log"
            )),
            "{:?}",
            c.actions()
        );
    }
}
