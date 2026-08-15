//! Drive scaffolding shared by both Gitea triggers (ADR-0031): the env/scratch
//! spellings, the credentials-env builder, the lifecycle-action executor over the
//! [`GiteaClient`] seam, and the native assignee + `afkd/claimed`-label claim with
//! its pure race decision.
//!
//! These are vendor-internal names and decisions — the engine names none of them
//! (ADR-0006). The two triggers differ only in their eligibility/watermark logic;
//! everything here is identical between them and so lives in one place.

use std::collections::BTreeMap;
use std::time::SystemTime;

use afkd_engine::run_ref;
use afkd_engine::step::RunFacts;

use crate::client::{GiteaClient, GiteaError, Issue, IssueComment, Repo};
use crate::settings::{GiteaConfig, LifecycleAction};

// The vendor-blind file vocabulary + renderers live in the forge base layer;
// re-export them so the crate-internal surface (`crate::common::…`) this crate's
// client mocks, briefs and scratch layouts use is unchanged. The drive's own
// scaffold (`RunFileLog`, `unit_run_name`, `panic_message`) is reached only by
// `afkd_forge::drive` now, so it is no longer re-exported here.
pub use afkd_forge::{
    lock, render_feedback_section, FeedbackItem, ISSUE_DIR, NUMBER_FILE, TASK_FILE,
};

/// The in-progress label the claim adds (and `on_fail` removes by id). A fixed
/// internal name, like Trello's `[afkd-claim]` marker (ADR-0031).
pub const CLAIMED_LABEL: &str = "afkd/claimed";

/// The label the trigger adds when a run **parks** an issue awaiting human input
/// (the clarification gate), and removes again on the next claim. A fixed
/// internal name, sibling of [`CLAIMED_LABEL`]: the trigger manages it itself so
/// the awaiting state stays authoritative regardless of any user
/// `on_needs_input` actions.
pub(crate) const AWAITING_LABEL: &str = "afkd/awaiting-reply";

/// Scratch-root-relative marker file an agent writes (via the `gitea` skill's
/// `ask` action) to request the run be parked pending human input. The workflow
/// gates on it to stop the run at the ask — `if run_cmd "test -f
/// $AFKD_SCRATCH_DIR/needs-input" { fail … }` — and the trigger then reads it to
/// **park** the issue rather than fail it (labels `afkd/awaiting-reply`,
/// unassigns), re-claiming once a human replies.
///
/// It lives in the attempt's scratch dir, which the agent reaches through
/// [`afkd_engine::context::ENV_SCRATCH_DIR`], for two reasons. The scratch dir is *outside* any
/// `in_worktree` copy, so agent, gate, and trigger name the same file whether the
/// run is in-repo or in a worktree the engine tears down. And it is minted fresh
/// per unit-attempt, so a marker can only ever speak for the attempt that wrote
/// it — there is no stale marker to park the next issue, and no cleanup step to
/// forget.
pub(crate) const NEEDS_INPUT_FILE: &str = "needs-input";

/// The scratch sub-location holding the bare PR number (PR-review trigger).
pub const PR_DIR: &str = "pr";

/// Env var carrying the personal access token to the worker child.
pub const ENV_TOKEN: &str = "GITEA_TOKEN";
/// Env var carrying the instance base URL to the worker child.
pub const ENV_BASE_URL: &str = "GITEA_BASE_URL";
/// Env var carrying the active repository (`owner/name`) to the worker child.
pub const ENV_REPO: &str = "GITEA_REPO";
/// Env var carrying the active issue number to the worker child.
pub const ENV_ISSUE_NUMBER: &str = "GITEA_ISSUE_NUMBER";
/// Env var carrying the active PR number to the worker child.
pub const ENV_PR_NUMBER: &str = "GITEA_PR_NUMBER";
/// Env var carrying the active PR's head branch to the worker child.
pub const ENV_PR_BRANCH: &str = "GITEA_PR_BRANCH";

/// The credentials merged into every run's environment: the token and base URL
/// (the repo + number are per-unit and merged at run time). Built once from
/// `cfg` at trigger construction, mirroring Trello's `creds_env`.
pub fn creds_env(cfg: &GiteaConfig) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert(ENV_TOKEN.to_string(), cfg.token.clone());
    env.insert(ENV_BASE_URL.to_string(), cfg.base_url.clone());
    env
}

/// The in-flight key for a unit: `owner/name#number`, unique across an org's repos.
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
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
    actions: &[LifecycleAction],
    me: &str,
    facts: &RunFacts,
) -> Result<(), GiteaError> {
    for action in actions {
        do_action(client, repo, index, action, me, facts)?;
    }
    Ok(())
}

/// Carry out one (already-flattened) lifecycle action against an issue/PR.
///
/// `LabelRemove` resolves the name to its id and removes by id (**never** the
/// all-clearing bare `…/labels` path — ADR-0031); a name that resolves to no id
/// is a no-op (nothing to remove).
pub fn do_action(
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
    action: &LifecycleAction,
    me: &str,
    facts: &RunFacts,
) -> Result<(), GiteaError> {
    match action {
        LifecycleAction::AssignMe => client
            .patch_assignees(repo, index, &[me.to_string()])
            .map(|_| ()),
        LifecycleAction::Unassign => client.patch_assignees(repo, index, &[]).map(|_| ()),
        LifecycleAction::LabelAdd(name) => client.add_label(repo, index, name),
        LifecycleAction::LabelRemove(name) => match client.label_id(repo, name)? {
            Some(id) => client.remove_label(repo, index, &id),
            None => Ok(()),
        },
        LifecycleAction::Close => client.set_state(repo, index, "closed"),
        // Interpolate `@{run:…}` against the finishing run's facts (ADR-0064). The
        // settings parser has already proven every reference legal for this moment.
        LifecycleAction::Comment(text) => client
            .post_comment(repo, index, &run_ref::substitute(text, facts))
            .map(|_| ()),
    }
}

/// The pure claim decision: we won iff the re-read shows us assigned and **no**
/// rival assignee landed. Gitea serializes assignee writes server-side, so the
/// re-read after the claim `PATCH` reflects whoever wrote last.
pub fn won_claim(issue: &Issue, me: &str) -> bool {
    let mine = issue.assignees.iter().any(|u| u.login == me);
    let rival = issue.assignees.iter().any(|u| u.login != me);
    mine && !rival
}

/// Claim issue/PR `index` for `me`: assign + add the `afkd/claimed` label, then
/// re-read and decide via [`won_claim`]. Returns whether we won. On a lost race
/// the claim is released (remove the label by id + clear assignees) so the rival
/// keeps it. The claim runs in the drive loop **before** `on_claim`.
pub fn claim_issue(
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
    me: &str,
) -> Result<bool, GiteaError> {
    client.patch_assignees(repo, index, &[me.to_string()])?;
    client.add_label(repo, index, CLAIMED_LABEL)?;
    let issue = client.get_issue(repo, index)?;
    if won_claim(&issue, me) {
        Ok(true)
    } else {
        // Lost the race: release our claim so the winner is undisturbed.
        release_claim(client, repo, index);
        Ok(false)
    }
}

/// Release afkd's claim on an issue/PR: remove the `afkd/claimed` label and clear the
/// assignees. Best-effort (a partial release is no worse than the leaked claim it
/// undoes). Shared by the lost-race branch of [`claim_issue`] and the startup
/// stale-claim reaper (ADR-0059), which releases a crashed run's leftover claims so
/// the unit is retried from the top.
pub fn release_claim(client: &dyn GiteaClient, repo: &Repo, index: u64) {
    if let Ok(Some(id)) = client.label_id(repo, CLAIMED_LABEL) {
        let _ = client.remove_label(repo, index, &id);
    }
    let _ = client.patch_assignees(repo, index, &[]);
}

/// Park issue/PR `index` awaiting human input: add [`AWAITING_LABEL`], remove
/// [`CLAIMED_LABEL`] (by id — never the all-clearing bare path), and clear
/// assignees. This releases the issue to a human **without closing it**, the
/// mirror image of [`claim_issue`]. Best-effort in order: the first error is
/// returned for the caller to log.
pub(crate) fn park_issue(
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
) -> Result<(), GiteaError> {
    client.add_label(repo, index, AWAITING_LABEL)?;
    if let Some(id) = client.label_id(repo, CLAIMED_LABEL)? {
        client.remove_label(repo, index, &id)?;
    }
    client.patch_assignees(repo, index, &[])?;
    Ok(())
}

/// The watermark: the newest `updated_at` among the bot's **own** comments, or
/// `None` when the bot has said nothing yet (every human comment then counts as
/// new). The comment-only analogue of `afkd_forge::feedback::watermark`.
pub(crate) fn comment_watermark(comments: &[IssueComment], me: &str) -> Option<SystemTime> {
    comments
        .iter()
        .filter(|c| c.user.login == me)
        .map(|c| c.updated_at)
        .max()
}

/// The comments newer than the bot's last word whose author `allows` accepts,
/// **oldest-first** and each carrying its author — the signal that a parked issue's
/// question has been answered and it may be re-claimed (non-empty), *and* the answer
/// itself, so the regenerated brief can show the agent what it parked on rather than
/// making it re-derive it. Mirrors `afkd_forge::feedback::delta` over issue
/// comments only (no reviews).
///
/// `allows` is the `discuss_with` allow-list (`|_| true` on the awaiting-reply
/// re-arm path, which takes any author). It filters the retained delta, not only the
/// fire decision, so the brief cannot name an author the gate did not count as a
/// reply.
pub(crate) fn new_reply_comments(
    comments: &[IssueComment],
    me: &str,
    allows: impl Fn(&str) -> bool,
) -> Vec<FeedbackItem> {
    let watermark = comment_watermark(comments, me);
    let mut items: Vec<&IssueComment> = comments
        .iter()
        .filter(|c| {
            c.user.login != me
                && watermark.is_none_or(|w| c.updated_at > w)
                && allows(&c.user.login)
        })
        .collect();
    items.sort_by_key(|c| c.updated_at);
    items
        .into_iter()
        .map(|c| FeedbackItem {
            author: c.user.login.clone(),
            body: c.body.clone(),
        })
        .collect()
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
        // We released the claim label on the way out (by id).
        assert!(!c.has_label(7, CLAIMED_LABEL));
    }

    #[test]
    fn do_action_label_remove_resolves_to_an_id() {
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
        // The recorded action names the label id, never the all-clearing bare path.
        assert!(c
            .actions()
            .iter()
            .any(|a| matches!(a, crate::client::Action::Unlabel { .. })));
        assert!(!c.has_label(7, "afkd/claimed"));
    }

    #[test]
    fn do_action_label_remove_is_a_no_op_when_the_name_has_no_id() {
        // A LabelRemove for a name that resolves to no id is a no-op (nothing to remove) —
        // never the all-clearing bare `…/labels` path (ADR-0031). Here the label was never
        // defined, so `label_id` returns `None` and no removal is recorded.
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &[]);
        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::LabelRemove("afkd/absent".into()),
            "me",
            &RunFacts::none(),
        )
        .unwrap();
        assert!(
            !c.actions()
                .iter()
                .any(|a| matches!(a, crate::client::Action::Unlabel { .. })),
            "an unresolved label name removes nothing"
        );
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
    fn do_action_comment_substitutes_run_facts() {
        // The primary run-end proof (ADR-0064): a `@{run:…}` comment posts the rendered
        // facts — `format_duration` output, `$<2dp>`, the bare turn count, and the
        // finishing fire's run directory name.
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
    fn park_adds_awaiting_removes_claimed_and_unassigns() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready", "afkd/claimed"]);
        c.patch_assignees(&repo(), 7, &["me".into()]).unwrap();

        park_issue(&c, &repo(), 7).unwrap();

        assert!(c.has_label(7, AWAITING_LABEL));
        assert!(!c.has_label(7, CLAIMED_LABEL));
        assert!(c.has_label(7, "afkd/ready"), "the source label is kept");
        assert!(c.assignees_of(7).is_empty());
    }

    /// An unedited comment: written and last touched at the same instant.
    fn comment(id: u64, author: &str, secs: u64) -> IssueComment {
        edited_comment(id, author, secs, secs)
    }

    /// A comment written at `created` and last edited at `updated` — the shape that
    /// tells the gate's two times apart.
    fn edited_comment(id: u64, author: &str, created: u64, updated: u64) -> IssueComment {
        IssueComment {
            id,
            body: format!("comment {id}"),
            user: User {
                login: author.to_string(),
            },
            created_at: std::time::UNIX_EPOCH + std::time::Duration::from_secs(created),
            updated_at: std::time::UNIX_EPOCH + std::time::Duration::from_secs(updated),
        }
    }

    #[test]
    fn watermark_is_the_newest_of_the_bots_own_comments() {
        let comments = [comment(1, "human", 100), comment(2, "me", 200)];
        assert_eq!(
            comment_watermark(&comments, "me"),
            Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(200))
        );
        // With nothing said by the bot, there is no watermark.
        assert_eq!(comment_watermark(&[comment(1, "human", 100)], "me"), None);
    }

    /// The delta with no allow-list — the awaiting-reply re-arm path, which takes
    /// any author.
    fn new_human_comments(comments: &[IssueComment], me: &str) -> Vec<FeedbackItem> {
        new_reply_comments(comments, me, |_| true)
    }

    #[test]
    fn new_human_comment_only_when_one_postdates_the_bots_last_word() {
        // Human spoke after the bot's question → answered, re-claimable.
        assert!(
            !new_human_comments(&[comment(1, "me", 100), comment(2, "human", 200)], "me")
                .is_empty()
        );
        // The bot replied last; nothing newer arrived → still waiting.
        assert!(
            new_human_comments(&[comment(1, "human", 100), comment(2, "me", 200)], "me").is_empty()
        );
        // Bot never spoke but a human has → counts as new (first round).
        assert!(!new_human_comments(&[comment(1, "human", 100)], "me").is_empty());
        // Silence is not an answer.
        assert!(new_human_comments(&[comment(1, "me", 100)], "me").is_empty());
    }

    /// The allow-list filters the retained delta, not only the fire decision: a
    /// disallowed author's reply in the tail is neither counted nor briefed, and a
    /// disallowed comment landing *after* an allowed one does not mask it.
    #[test]
    fn new_reply_comments_drop_a_disallowed_author() {
        let comments = [
            comment(1, "me", 100),
            comment(2, "alice", 200),
            comment(3, "mallory", 300),
        ];
        let delta = new_reply_comments(&comments, "me", |l| l == "alice");
        assert_eq!(
            delta,
            vec![FeedbackItem {
                author: "alice".into(),
                body: "comment 2".into(),
            }],
            "only the allowed author's reply is retained"
        );
        assert!(
            new_reply_comments(&comments, "me", |l| l == "bob").is_empty(),
            "nobody allowed in the tail is an empty delta"
        );
    }

    /// The delta the bool never carried: who answered and what they said, in
    /// thread order, with the bot's own word excluded — several humans may have
    /// replied since the park, and the brief shows all of them.
    #[test]
    fn new_human_comments_carry_each_replier_oldest_first() {
        // The park shape: an old human comment, the bot's parking question, then
        // two humans answering it out of order.
        let comments = [
            comment(1, "alice", 50),
            comment(2, "me", 100),
            comment(4, "bob", 400),
            comment(3, "alice", 200),
        ];
        let delta = new_human_comments(&comments, "me");
        assert_eq!(
            delta,
            vec![
                FeedbackItem {
                    author: "alice".into(),
                    body: "comment 3".into(),
                },
                FeedbackItem {
                    author: "bob".into(),
                    body: "comment 4".into(),
                },
            ],
            "oldest-first, authored, never the bot's own, and never pre-watermark"
        );
    }

    /// The `discuss_with` gate's two halves keep reading `updated_at` now that a
    /// comment also carries `created_at`: the question is "has this been touched
    /// since the bot last spoke", and an edited answer is still an answer. The
    /// fixture flips under the other key — the bot wrote first but edited last,
    /// one human wrote before the bot's word and edited after it, and one wrote
    /// after the bot's word but has not touched it since.
    #[test]
    fn the_reply_gate_reads_updated_at_not_created_at() {
        let comments = [
            edited_comment(1, "me", 100, 500),
            edited_comment(2, "robertreviewer", 200, 600),
            edited_comment(3, "björn-öst", 300, 400),
        ];

        // The watermark is the bot's *edit* (500), not when it wrote (100).
        assert_eq!(
            comment_watermark(&comments, "me"),
            Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(500))
        );
        // Only the edited-after reply answers the park. Under `created_at` both
        // humans would count, and `björn-öst` would sort last rather than vanish.
        assert_eq!(
            new_reply_comments(&comments, "me", |_| true),
            vec![FeedbackItem {
                author: "robertreviewer".into(),
                body: "comment 2".into(),
            }]
        );
        // The allow-list half is unaffected by the new field: the same fixture with
        // only the untouched author allowed is still silence.
        assert!(new_reply_comments(&comments, "me", |l| l == "björn-öst").is_empty());
    }
}
