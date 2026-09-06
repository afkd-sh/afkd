//! Drive scaffolding shared by both GitHub triggers (ADR-0041): the env/scratch
//! spellings, the credentials-env builder, the lifecycle-action executor over the
//! [`GithubClient`] seam, and the **claim** — a `[afkd-claim]` marker comment
//! decided by `afkd_forge::claim`'s pure winner rule.
//!
//! The claim is a marker, not an assignee. GitHub's assignee write is additive, so
//! it cannot double-claim the way a replace-set write can — but the decision that
//! read it back was still made from a stale read, with two faults of its own: two
//! instances that both add themselves each see the other as a rival, both release,
//! and nobody takes the issue; and a **human** assignee is indistinguishable from a
//! rival afkd, so an issue a person is on is added-to and released forever. The
//! marker is written into the issue's append-only comment log, settled, re-read,
//! and won iff a pure function of that shared list names us — the same decision
//! Gitea and Trello make, and the reason it lives in `afkd_forge` (ADR-0041's
//! revision). The only thing that can beat afkd to a unit is another afkd marker.
//!
//! The assignee and the `afkd/claimed` label keep the role the ADR always gave
//! them: **visible status**, written after the claim is decided. The label is
//! additionally the re-pick gate, so the trigger — not a user's `on_claim` list —
//! is what adds it.
//!
//! These are vendor-internal names and decisions — the engine names none of them
//! (ADR-0006). The two triggers differ only in their eligibility/watermark logic;
//! everything here is identical between them and so lives in one place.
//!
//! GitHub assignment is **additive** (dedicated `add`/`remove` endpoints, not a
//! replace), so `AssignMe` adds the bot and `Unassign` removes only the bot —
//! neither verb can evict a co-assignee it did not write.

use std::collections::BTreeMap;

use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::run_ref;
use afkd_engine::step::RunFacts;
use afkd_engine::sync::StopToken;
use afkd_forge::claim::{
    claim_key, claim_renewal_text, claim_text, split_claim_key, won_claim, ClaimMarker,
    CLAIM_LIFETIME, CLAIM_SETTLE,
};
use afkd_forge::Diagnostics;

use crate::client::{GithubClient, GithubError, IssueComment, Repo};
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

/// The unit's stable identity: `owner/name#number`, unique across an org's repos
/// and **the same across every claim of the same issue** — the agent-session thread
/// (ADR-0067). The in-flight journal key carries the claim marker on top of it
/// ([`claim_key_for`]).
pub fn unit_key(repo: &Repo, number: u64) -> String {
    format!("{}#{number}", repo.full_name())
}

/// The in-flight claim-journal key for one claim of a unit (ADR-0059):
/// [`unit_key`]'s two halves plus the claim marker's comment id, so the startup
/// reaper can delete a crashed run's marker rather than leaving it to block the
/// next claim for an hour.
pub fn claim_key_for(repo: &Repo, number: u64, marker_id: u64) -> String {
    claim_key(&repo.full_name(), number, marker_id)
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

/// What one claim attempt decided.
///
/// Three outcomes, not two, because the candidate loops around this call must tell
/// them apart: a **lost** race means "this unit is someone else's, try the next
/// candidate", while an **abandoned** attempt means a stop landed before the claim
/// committed, so the poll must claim nothing further — posting and deleting a
/// marker on every remaining candidate during a drain is exactly the commit-point
/// contract this claim is porting from Trello.
#[derive(Debug, PartialEq, Eq)]
pub enum Claimed {
    /// We hold the unit; the payload is our claim marker's comment id (the thing
    /// released at run end and reaped after a crash).
    Won(u64),
    /// A rival's marker out-orders ours. Our marker is gone; the next candidate may
    /// be tried.
    Lost,
    /// A stop arrived during the settle or at the commit point. Our marker is gone
    /// and nothing is claimed — including any candidate after this one.
    Abandoned,
}

/// Claim issue/PR `index` for `me` with a `[afkd-claim]` marker comment.
///
/// Post the marker, settle [`CLAIM_SETTLE`] on the beat's own `clock` so a rival's
/// concurrent marker becomes visible, re-read the thread, and decide with
/// [`won_claim`] over `(created_at, id)`. Nothing concludes "I won" from its own
/// write: the decision is a pure function of the re-read list, which both
/// contenders compute identically. Nothing reads the assignee set either, which is
/// what stops a **human** assignee from reading as a rival claimant.
///
/// Every non-winning exit — a stop during the settle, a failed re-read, a stop at
/// the commit point, a lost race — deletes our marker on the way out, so a marker
/// never outlives the attempt that posted it. Those deletes are best-effort
/// (logged through `diag`): a leaked marker ages out after [`CLAIM_LIFETIME`].
///
/// The claim runs in the drive loop **before** the visible status (`afkd/claimed`,
/// then `on_claim`).
pub fn claim_issue(
    client: &dyn GithubClient,
    repo: &Repo,
    index: u64,
    me: &str,
    clock: &dyn Clock,
    stop: &StopToken,
    diag: &Diagnostics,
) -> Result<Claimed, GithubError> {
    let marker = client.post_comment(repo, index, &claim_text(me))?;
    // Settle so a rival's concurrently-posted marker has time to be visible in the
    // read the winner is computed from; a stop here abandons the attempt.
    if clock.wait(CLAIM_SETTLE, stop) == WaitOutcome::Interrupted {
        delete_marker(client, repo, marker.id, diag);
        return Ok(Claimed::Abandoned);
    }
    let comments = match client.list_issue_comments(repo, index) {
        Ok(comments) => comments,
        Err(e) => {
            delete_marker(client, repo, marker.id, diag);
            return Err(e);
        }
    };
    if !won_claim(&claim_markers(&comments), &marker.id, CLAIM_LIFETIME) {
        delete_marker(client, repo, marker.id, diag);
        return Ok(Claimed::Lost);
    }
    // Commit point: we hold the sole live claim. A stop observed here — a realistic
    // landing spot, since the re-read above is a real round-trip — means we must not
    // *begin* a unit: release the marker and claim nothing.
    if stop.is_stopped() {
        delete_marker(client, repo, marker.id, diag);
        return Ok(Claimed::Abandoned);
    }
    Ok(Claimed::Won(marker.id))
}

/// Map an issue's comments into the vendor-blind view the shared claim decision
/// reads ([`won_claim`]): the comment id ties are broken on, both of the comment's
/// times, and the text the marker predicate reads. The two times have one reader
/// each — **creation orders** (editing an older comment must not reshuffle who spoke
/// first) and the **update judges liveness** (a claim its holder is still renewing is
/// live however old it is). The whole list is handed over unfiltered — the marker
/// predicate lives inside the decision.
fn claim_markers(comments: &[IssueComment]) -> Vec<ClaimMarker<u64>> {
    comments
        .iter()
        .map(|c| ClaimMarker {
            id: c.id,
            posted_at: c.created_at,
            renewed_at: c.updated_at,
            text: c.body.clone(),
        })
        .collect()
}

/// Delete one claim marker, best-effort: a failure is diagnosed, never propagated
/// (a leaked marker ages out after [`CLAIM_LIFETIME`], and every caller is already
/// on its way out).
fn delete_marker(client: &dyn GithubClient, repo: &Repo, marker_id: u64, diag: &Diagnostics) {
    if let Err(e) = client.delete_comment(repo, marker_id) {
        diag.err(&e);
    }
}

/// Renew one claim marker: rewrite it to [`claim_renewal_text`], which moves the
/// comment's `updated_at` and so keeps a rival reading it as live for another
/// [`CLAIM_LIFETIME`]. Best-effort, like the delete it sits beside: a failure is
/// diagnosed, never propagated — the fire holding the claim must not fail because
/// the forge would not take an edit, and the next renewal is a few minutes away.
pub(crate) fn renew_marker(
    client: &dyn GithubClient,
    repo: &Repo,
    marker_id: u64,
    owner: &str,
    renewal: u64,
    diag: &Diagnostics,
) {
    if let Err(e) = client.edit_comment(repo, marker_id, &claim_renewal_text(owner, renewal)) {
        diag.err(&e);
    }
}

/// Release afkd's claim on an issue/PR: remove the `afkd/claimed` status label (by
/// name — never the all-clearing bare path), remove **only the bot** from the
/// assignees, and delete the claim marker. Best-effort (a partial release is no
/// worse than the leaked claim it undoes).
///
/// Unlike Gitea's release this does take an assignee back, because GitHub's
/// `remove_assignees` is natively self-scoped: it can drop the bot's own row
/// without touching a human co-assignee, so a status write afkd made is undone
/// while a person's assignment survives.
///
/// The startup stale-claim reaper (ADR-0059) is what calls it: a crashed run's
/// leftover claim is released so the unit is retried from the top.
pub fn release_claim(
    client: &dyn GithubClient,
    repo: &Repo,
    index: u64,
    me: &str,
    marker_id: u64,
    diag: &Diagnostics,
) {
    if let Err(e) = client.remove_label(repo, index, CLAIMED_LABEL) {
        diag.err(&e);
    }
    if let Err(e) = client.remove_assignees(repo, index, &[me.to_string()]) {
        diag.err(&e);
    }
    delete_marker(client, repo, marker_id, diag);
}

/// Release one stale claim named by a whole journal key (ADR-0059), shared by both
/// triggers' `release_stale` override.
///
/// `None` — the key is not a [`claim_key_for`] shape, so it names nothing
/// releasable and the entry is dropped. `Some(false)` — the location half has no
/// `owner/name` shape, so the entry is left to retry. `Some(true)` — released
/// (best-effort, per the ADR-0059 contract).
pub(crate) fn release_stale(
    client: &dyn GithubClient,
    key: &str,
    me: &str,
    diag: &Diagnostics,
) -> Option<bool> {
    let (location, number, marker_id) = split_claim_key(key)?;
    // A location half with no `owner/name` shape cannot be reconstructed into a
    // call, but the key is well-formed — leave it to retry rather than dropping it.
    let Some(repo) = Repo::parse(location) else {
        return Some(false);
    };
    release_claim(client, &repo, number, me, marker_id, diag);
    Some(true)
}

#[cfg(test)]
mod tests {
    //! No network: these drive the in-memory `MockClient`.

    use super::*;
    use crate::client::{Action, MockClient};
    use afkd_engine::testutil::{FakeClock, Tick};
    use afkd_forge::claim::is_claim;

    fn repo() -> Repo {
        Repo {
            owner: "acme".into(),
            name: "widgets".into(),
        }
    }

    /// The second every same-second race is staged in — a real wall-clock instant,
    /// decades from the epoch the seeded fixtures sit at.
    const T: u64 = 1_700_000_000;

    /// A clock that lets exactly one settle through, then interrupts — the budget one
    /// claim attempt costs.
    fn settling() -> FakeClock {
        FakeClock::interrupting([Tick::Elapsed])
    }

    /// Claim `index` for `owner` against `c` with a live stop token and a settling
    /// clock — the shape every claim test but the stop ones drives.
    fn claim(c: &MockClient, index: u64, owner: &str) -> Claimed {
        claim_issue(
            c,
            &repo(),
            index,
            owner,
            &settling(),
            &StopToken::new(),
            &Diagnostics::new(),
        )
        .expect("the claim ran")
    }

    /// The `[afkd-claim]` markers left on issue `index`, as `(id, body)`. Read
    /// through the trait's own list call — the same thing the claim reads — so no
    /// test-only accessor can disagree with production about what is on the thread.
    fn markers_on(c: &MockClient, index: u64) -> Vec<(u64, String)> {
        c.list_issue_comments(&repo(), index)
            .expect("read the thread")
            .into_iter()
            .filter(|c| is_claim(&c.body))
            .map(|c| (c.id, c.body))
            .collect()
    }

    /// The comment ids this claim deleted, in order.
    fn deleted(c: &MockClient) -> Vec<u64> {
        c.actions()
            .iter()
            .filter_map(|a| match a {
                Action::DeleteComment { id } => Some(*id),
                _ => None,
            })
            .collect()
    }

    /// The id of the surviving marker `owner` posted on `index` — the winner's, by
    /// construction (a loser deletes its own on the way out).
    fn surviving_marker(c: &MockClient, index: u64, owner: &str) -> u64 {
        let text = claim_text(owner);
        markers_on(c, index)
            .into_iter()
            .find(|(_, body)| *body == text)
            .map(|(id, _)| id)
            .unwrap_or_else(|| panic!("no surviving marker for {owner}"))
    }

    /// Two contenders claiming the same issue **in the same second**: exactly one
    /// wins and the loser leaves no marker.
    ///
    /// The post clock is frozen, so both markers carry an identical `created_at` and
    /// the only thing that *can* decide is `won_claim`'s `(created_at, id)`
    /// tie-break on the ids the forge minted. Sequential calls against one mock are
    /// how the race is staged (a unit test has no true concurrency); each contender
    /// runs the same `claim_issue` the trigger calls, and the trigger contributes
    /// nothing to the decision.
    #[test]
    fn two_contenders_in_the_same_second_yield_exactly_one_winner() {
        let c = MockClient::new("bot-a");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        c.set_clock(T);

        let first = claim(&c, 7, "bot-a");
        let second = claim(&c, 7, "bot-b");

        // Exactly one win, and it is the earlier id — the tie-break, not the order
        // of the calls (both markers carry second `T`).
        assert_eq!(first, Claimed::Won(surviving_marker(&c, 7, "bot-a")));
        assert_eq!(second, Claimed::Lost);
        // One marker survives on the thread, and it is the *winner's*: the loser
        // deleted its own on the way out.
        assert_eq!(
            markers_on(&c, 7)
                .into_iter()
                .map(|(_, body)| body)
                .collect::<Vec<_>>(),
            vec![claim_text("bot-a")]
        );
        let winner = surviving_marker(&c, 7, "bot-a");
        assert_eq!(deleted(&c).len(), 1, "one delete: {:?}", deleted(&c));
        assert!(
            !deleted(&c).contains(&winner),
            "the loser deleted its own marker, never the winner's"
        );
    }

    /// The N-way shape of the same rule: five contenders in one second leave one
    /// winner, four losses, and one marker.
    #[test]
    fn n_contenders_in_the_same_second_yield_exactly_one_winner() {
        let c = MockClient::new("bot-1");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        c.set_clock(T);

        // A non-ASCII owner among them: the identity is handed through verbatim, and
        // the decision must not care what it says.
        let owners = ["bot-1", "björn-öst[bot]", "bot-3", "bot-4", "bot-5"];
        let outcomes: Vec<Claimed> = owners.iter().map(|o| claim(&c, 7, o)).collect();

        assert_eq!(
            outcomes.iter().filter(|o| o == &&Claimed::Lost).count(),
            4,
            "{outcomes:?}"
        );
        assert!(
            matches!(outcomes[0], Claimed::Won(_)),
            "the first-posted (smallest id) wins: {outcomes:?}"
        );
        assert_eq!(
            markers_on(&c, 7)
                .into_iter()
                .map(|(_, body)| body)
                .collect::<Vec<_>>(),
            vec![claim_text("bot-1")],
            "one marker left, the winner's"
        );
        assert_eq!(deleted(&c).len(), 4, "each loser deleted its own");
    }

    /// Our own post
    /// succeeded and handed us an id, yet an earlier live rival that landed during
    /// the settle takes the unit. Nothing concludes "I won" from its own write, and
    /// the claim path records only a comment — no assignee or label write can be
    /// deciding it.
    #[test]
    fn the_claim_never_concludes_it_won_from_its_own_write() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        c.set_clock(T);
        // A rival marker that landed between our post and our re-read, one second
        // earlier and so strictly ahead of us in the order.
        c.rival_claims_next("rival", 42, T - 1);

        assert_eq!(claim(&c, 7, "me"), Claimed::Lost);
        assert_eq!(
            markers_on(&c, 7),
            vec![(42, claim_text("rival"))],
            "our marker is gone; the rival's is untouched"
        );
        assert!(
            !c.actions().iter().any(|a| matches!(
                a,
                Action::AddAssignees { .. } | Action::RemoveAssignees { .. } | Action::Label { .. }
            )),
            "the claim writes no assignee and no label at all: {:?}",
            c.actions()
        );
    }

    /// The marker order is each comment's **creation** time: a rival created before
    /// ours but *edited* after it still wins, and the mirror image still loses. Under
    /// `updated_at` both assertions would flip.
    #[test]
    fn an_edited_older_claim_still_orders_first() {
        // Created before ours, edited long after: still first.
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        c.set_clock(T);
        c.add_comment_edited(7, 42, "rival", &claim_text("rival"), T - 10, T + 9_000);
        assert_eq!(claim(&c, 7, "me"), Claimed::Lost);

        // Created after ours, edited before it: never a threat.
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        c.set_clock(T);
        c.add_comment_edited(7, 42, "rival", &claim_text("rival"), T + 10, T - 10);
        assert!(matches!(claim(&c, 7, "me"), Claimed::Won(_)));
    }

    /// Our marker is deleted and
    /// nothing is claimed. `Abandoned`, not `Lost`, so the candidate loop above
    /// stops rather than posting a marker on every remaining candidate.
    #[test]
    fn a_stop_during_the_settle_abandons_and_leaves_no_marker() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);

        let outcome = claim_issue(
            &c,
            &repo(),
            7,
            "me",
            // Every wait interrupted: the settle never completes.
            &FakeClock::interrupting([]),
            &StopToken::new(),
            &Diagnostics::new(),
        )
        .unwrap();

        assert_eq!(outcome, Claimed::Abandoned);
        assert!(markers_on(&c, 7).is_empty(), "{:?}", markers_on(&c, 7));
        assert_eq!(deleted(&c).len(), 1);
    }

    #[test]
    fn a_stop_at_the_commit_point_abandons_and_leaves_no_marker() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        let stop = StopToken::new();
        stop.stop();

        let outcome = claim_issue(
            &c,
            &repo(),
            7,
            "me",
            &settling(),
            &stop,
            &Diagnostics::new(),
        )
        .unwrap();

        assert_eq!(outcome, Claimed::Abandoned);
        assert!(
            markers_on(&c, 7).is_empty(),
            "the uncommitted claim left no marker: {:?}",
            markers_on(&c, 7)
        );
    }

    /// A failed re-read deletes our marker before propagating: the error is still the
    /// caller's to log, but the issue is not left locked for an hour by a claim
    /// nobody is acting on.
    #[test]
    fn a_failed_reread_deletes_our_marker_and_propagates() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        c.fail("list comments");

        let err = claim_issue(
            &c,
            &repo(),
            7,
            "me",
            &settling(),
            &StopToken::new(),
            &Diagnostics::new(),
        )
        .expect_err("the re-read failure propagates");
        assert_eq!(err.stage(), "list comments");

        c.clear_failure();
        assert!(markers_on(&c, 7).is_empty(), "{:?}", markers_on(&c, 7));
    }

    /// A marker older than the claim lifetime does not block a new claim, and one
    /// exactly *at* the boundary still does. Liveness is measured against our own
    /// post time, so the fixture is hermetic.
    #[test]
    fn a_marker_past_the_claim_lifetime_does_not_block_a_new_claim() {
        let lifetime = CLAIM_LIFETIME.as_secs();
        for (age, blocks) in [(lifetime + 1, false), (lifetime, true)] {
            let c = MockClient::new("me");
            c.add_issue(7, "T", "B", &["afkd/ready"]);
            c.set_clock(T);
            c.add_comment_body(7, 42, "crashed-bot", &claim_text("crashed-bot"), T - age);

            let outcome = claim(&c, 7, "me");
            assert_eq!(
                matches!(outcome, Claimed::Lost),
                blocks,
                "a marker {age}s old: {outcome:?}"
            );
        }
    }

    /// Releasing drops the label, our own marker, and **only** afkd's own
    /// assignee row: a human's assignment survives the reaper untouched (GitHub's
    /// remove is self-scoped, unlike Gitea's replace set).
    #[test]
    fn release_claim_drops_the_label_and_our_marker_and_only_our_assignee() {
        let c = MockClient::new("me");
        c.add_issue_assigned(7, "T", "B", &["afkd/claimed"], &["alice", "me"]);
        c.add_comment_body(7, 42, "me", &claim_text("me"), 100);
        c.add_comment_body(7, 43, "alice", "any progress?", 200);

        release_claim(&c, &repo(), 7, "me", 42, &Diagnostics::new());

        assert!(!c.has_label(7, CLAIMED_LABEL));
        assert!(markers_on(&c, 7).is_empty());
        assert_eq!(
            c.assignees_of(7),
            vec!["alice".to_string()],
            "only afkd's own assignee row is taken back"
        );
        assert_eq!(
            c.list_issue_comments(&repo(), 7).unwrap().len(),
            1,
            "only the marker was deleted"
        );
    }

    /// The reaper's key handling over the three shapes it can be handed: a well-formed
    /// key releases, an unparseable location half is left to retry, and a key that is
    /// not a claim key at all names nothing releasable.
    #[test]
    fn release_stale_reads_the_three_key_shapes() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/claimed"]);
        c.add_comment_body(7, 4242, "me", &claim_text("me"), 100);

        assert_eq!(
            release_stale(&c, "acme/widgets#7#4242", "me", &Diagnostics::new()),
            Some(true)
        );
        assert!(markers_on(&c, 7).is_empty(), "the marker was reaped");
        assert!(!c.has_label(7, CLAIMED_LABEL));

        // A location half with no `owner/name` shape: retried, not dropped.
        assert_eq!(
            release_stale(&c, "not-a-repo#7#4242", "me", &Diagnostics::new()),
            Some(false)
        );
        // The pre-marker two-part key an older binary persisted: not read, not
        // migrated (ADR-0069) — it names nothing releasable, so it is dropped.
        assert_eq!(
            release_stale(&c, "acme/widgets#7", "me", &Diagnostics::new()),
            None
        );
        assert_eq!(
            release_stale(&c, "garbage", "me", &Diagnostics::new()),
            None
        );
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
