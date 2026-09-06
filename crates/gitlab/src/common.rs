//! Drive scaffolding shared by both GitLab triggers (ADR-0041): the env/scratch
//! spellings, the credentials-env builder, the lifecycle-action executor over the
//! [`GitlabClient`] seam, and the **claim** — a `[afkd-claim]` marker note decided
//! by `afkd_forge::claim`'s pure winner rule.
//!
//! The claim is a marker, not an assignee. GitLab's assignee write is a
//! **replace-set** `PUT` (`assignee_ids`), so the old "assign us, re-read, am I
//! assigned and is nobody else?" claim could hand *both* contenders a win: each one
//! clobbered the other's write and then re-read only itself. Interleaved the other
//! way it starved instead — each re-read showed the rival, both released, and the
//! item stayed unclaimed with the winner's own claim wiped. A serialized *write*
//! never made a read-then-decide atomic. The marker is written into the item's
//! append-only note log, settled, re-read, and won iff a pure function of that
//! shared list names us — the same decision Gitea, GitHub and Trello make, and the
//! reason it lives in `afkd_forge` (ADR-0041's revision). The only thing that can
//! beat afkd to a unit is another afkd marker.
//!
//! The assignee and the `afkd::claimed` label keep the role the ADR always gave
//! them: **visible status**, written after the claim is decided. The label is
//! additionally the re-pick gate, so the trigger — not a user's `on_claim` list —
//! is what adds it.
//!
//! These are vendor-internal names and decisions — the engine names none of them
//! (ADR-0006). The two triggers differ only in their eligibility/watermark logic
//! and the [`ItemKind`] they act on (issues vs. merge requests); everything here is
//! identical between them and so lives in one place.
//!
//! GitLab's identity is an id **and** a username: the assignee verbs write and
//! compare numeric ids, while the marker's owner field, the `author_me` filter and
//! the note-author watermark (in the triggers) compare usernames. GitLab has no
//! self-scoped assignee verb — one replacing `PUT` is all there is — so `assign_me`
//! and `unassign` are **read-modify-write** over the assignee set, and neither can
//! evict a co-assignee it did not write.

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

use crate::client::{GitlabClient, GitlabError, ItemKind, Note, Project, User};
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

/// The unit's stable identity: `project#iid`, **the same across every claim of the
/// same item** — the agent-session thread (ADR-0067). The in-flight journal key
/// carries the claim marker on top of it ([`claim_key_for`]).
pub fn unit_key(project: &Project, iid: u64) -> String {
    format!("{}#{iid}", project.raw())
}

/// The in-flight claim-journal key for one claim of a unit (ADR-0059):
/// [`unit_key`]'s two halves plus the claim marker's note id, so the startup reaper
/// can delete a crashed run's marker rather than leaving it to block the next claim
/// for an hour.
pub fn claim_key_for(project: &Project, iid: u64, marker_id: u64) -> String {
    claim_key(project.raw(), iid, marker_id)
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
/// the `close` state event. `AssignMe`/`Unassign` are [`assign_me`]/[`unassign`],
/// which read the set before replacing it so neither evicts a human.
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
        LifecycleAction::AssignMe => assign_me(client, project, kind, iid, me),
        LifecycleAction::Unassign => unassign(client, project, kind, iid, me),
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

/// Add the bot to an item's assignees, keeping everyone already there.
///
/// GitLab has no self-scoped assignee verb — `assignee_ids` is one replacing `PUT`
/// — so the union is read-modify-write over [`GitlabClient::get_assignees`]. A set
/// that already carries us is left alone rather than re-`PUT`, so a status write
/// that changes nothing costs nothing. Two concurrent writers can still lose one
/// another's row; this is *status*, not the lock, and the claim no longer reads it.
fn assign_me(
    client: &dyn GitlabClient,
    project: &Project,
    kind: ItemKind,
    iid: u64,
    me: &User,
) -> Result<(), GitlabError> {
    let assignees = client.get_assignees(project, kind, iid)?;
    if assignees.iter().any(|u| u.id == me.id) {
        return Ok(());
    }
    let mut ids: Vec<u64> = assignees.iter().map(|u| u.id).collect();
    ids.push(me.id);
    client.set_assignees(project, kind, iid, &ids)
}

/// Remove **only the bot** from an item's assignees, keeping every other one — the
/// self-scoped counterpart to [`assign_me`], so releasing never clears an assignment
/// afkd did not make.
fn unassign(
    client: &dyn GitlabClient,
    project: &Project,
    kind: ItemKind,
    iid: u64,
    me: &User,
) -> Result<(), GitlabError> {
    let assignees = client.get_assignees(project, kind, iid)?;
    if !assignees.iter().any(|u| u.id == me.id) {
        return Ok(());
    }
    let ids: Vec<u64> = assignees
        .iter()
        .map(|u| u.id)
        .filter(|id| *id != me.id)
        .collect();
    client.set_assignees(project, kind, iid, &ids)
}

/// What one claim attempt decided.
///
/// Three outcomes, not two, because the candidate loop around this call must tell
/// them apart: a **lost** race means "this unit is someone else's, try the next
/// candidate", while an **abandoned** attempt means a stop landed before the claim
/// committed, so the poll must claim nothing further — posting and deleting a marker
/// on every remaining candidate during a drain is exactly the commit-point contract
/// this claim is porting from Trello.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Claimed {
    /// We hold the unit; the payload is our claim marker's note id (the thing
    /// released at run end and reaped after a crash).
    Won(u64),
    /// A rival's marker out-orders ours. Our marker is gone; the next candidate may
    /// be tried.
    Lost,
    /// A stop arrived during the settle or at the commit point. Our marker is gone
    /// and nothing is claimed — including any candidate after this one.
    Abandoned,
}

/// Claim item `iid` (of `kind`) for `me` with a `[afkd-claim]` marker note.
///
/// Post the marker, settle [`CLAIM_SETTLE`] on the beat's own `clock` so a rival's
/// concurrent marker becomes visible, re-read the thread, and decide with
/// [`won_claim`] over `(created_at, id)`. Nothing concludes "I won" from its own
/// write: the decision is a pure function of the re-read list, which both contenders
/// compute identically. Nothing reads the assignee set either, which is what stops a
/// **human** assignee from reading as a rival claimant — and what stops GitLab's
/// replace-set `PUT` from handing two instances the same unit.
///
/// Every non-winning exit — a stop during the settle, a failed re-read, a stop at
/// the commit point, a lost race — deletes our marker on the way out, so a marker
/// never outlives the attempt that posted it. Those deletes are best-effort (logged
/// through `diag`): a leaked marker ages out after [`CLAIM_LIFETIME`].
///
/// Both kinds share this one path, so the issue trigger and `gitlab_mr_review` are
/// covered alike; the `kind` routes every call, exactly as the lifecycle writes do.
/// The claim runs in the drive loop **before** the visible status (`afkd::claimed`,
/// then `on_claim`).
// One over clippy's limit, and each of the eight is load-bearing: GitLab's item
// coordinate is three values (`project`/`kind`/`iid`), which is the spelling every
// call in this module and every `GitlabClient` method uses, and the claim's own
// contract adds the identity, the beat's `clock`/`stop`, and `diag`. Bundling the
// coordinate here alone would make this the one function that spells it differently.
#[allow(clippy::too_many_arguments)]
pub(crate) fn claim_item(
    client: &dyn GitlabClient,
    project: &Project,
    kind: ItemKind,
    iid: u64,
    me: &User,
    clock: &dyn Clock,
    stop: &StopToken,
    diag: &Diagnostics,
) -> Result<Claimed, GitlabError> {
    let marker = client.post_comment(project, kind, iid, &claim_text(&me.username))?;
    // Settle so a rival's concurrently-posted marker has time to be visible in the
    // read the winner is computed from; a stop here abandons the attempt.
    if clock.wait(CLAIM_SETTLE, stop) == WaitOutcome::Interrupted {
        delete_marker(client, project, kind, iid, marker.id, diag);
        return Ok(Claimed::Abandoned);
    }
    let notes = match client.list_notes(project, kind, iid) {
        Ok(notes) => notes,
        Err(e) => {
            delete_marker(client, project, kind, iid, marker.id, diag);
            return Err(e);
        }
    };
    if !won_claim(&claim_markers(&notes), &marker.id, CLAIM_LIFETIME) {
        delete_marker(client, project, kind, iid, marker.id, diag);
        return Ok(Claimed::Lost);
    }
    // Commit point: we hold the sole live claim. A stop observed here — a realistic
    // landing spot, since the re-read above is a real round-trip — means we must not
    // *begin* a unit: release the marker and claim nothing.
    if stop.is_stopped() {
        delete_marker(client, project, kind, iid, marker.id, diag);
        return Ok(Claimed::Abandoned);
    }
    Ok(Claimed::Won(marker.id))
}

/// Map an item's notes into the vendor-blind view the shared claim decision reads
/// ([`won_claim`]): the note id ties are broken on, both of the note's times, and the
/// text the marker predicate reads. The two times have one reader each — **creation
/// orders** (editing an older note must not reshuffle who spoke first) and the
/// **update judges liveness** (a claim its holder is still renewing is live however
/// old it is; the MR watermark reads that same time, for its own reason). The whole
/// list is handed over unfiltered — the marker predicate lives inside the decision.
fn claim_markers(notes: &[Note]) -> Vec<ClaimMarker<u64>> {
    notes
        .iter()
        .map(|n| ClaimMarker {
            id: n.id,
            posted_at: n.created_at,
            renewed_at: n.updated_at,
            text: n.body.clone(),
        })
        .collect()
}

/// Delete one claim marker, best-effort: a failure is diagnosed, never propagated (a
/// leaked marker ages out after [`CLAIM_LIFETIME`], and every caller is already on
/// its way out). GitLab's note delete is **item-scoped**, so the `kind`/`iid` ride
/// along — the one shape difference from GitHub's and Gitea's repo-scoped delete.
fn delete_marker(
    client: &dyn GitlabClient,
    project: &Project,
    kind: ItemKind,
    iid: u64,
    marker_id: u64,
    diag: &Diagnostics,
) {
    if let Err(e) = client.delete_comment(project, kind, iid, marker_id) {
        diag.err(&e);
    }
}

/// Renew one claim marker: rewrite it to [`claim_renewal_text`], which moves the
/// note's `updated_at` and so keeps a rival reading it as live for another
/// [`CLAIM_LIFETIME`]. Best-effort, like the delete it sits beside: a failure is
/// diagnosed, never propagated — the fire holding the claim must not fail because
/// the forge would not take an edit, and the next renewal is a few minutes away.
/// Item-scoped too, so the `kind`/`iid` ride along.
// One argument over the lint, for the same reason `claim_item` above is: GitLab's
// item coordinate is three values (`project`/`kind`/`iid`), the spelling every call
// in this module uses, and the renewal adds the marker, the owner it renews as, the
// counter its body carries, and `diag`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn renew_marker(
    client: &dyn GitlabClient,
    project: &Project,
    kind: ItemKind,
    iid: u64,
    marker_id: u64,
    owner: &str,
    renewal: u64,
    diag: &Diagnostics,
) {
    if let Err(e) = client.edit_comment(
        project,
        kind,
        iid,
        marker_id,
        &claim_renewal_text(owner, renewal),
    ) {
        diag.err(&e);
    }
}

/// Release afkd's claim on an issue/MR: remove the `afkd::claimed` status label (by
/// name — GitLab has no all-clearing label path), take **only the bot** back out of
/// the assignees, and delete the claim marker. Best-effort (a partial release is no
/// worse than the leaked claim it undoes).
///
/// The assignee half is [`unassign`]'s read-modify-write, so a human co-assignee
/// survives a release afkd makes — unlike the wholesale `assignee_ids: []` clear
/// this used to be.
///
/// The startup stale-claim reaper (ADR-0059) is what calls it: a crashed run's
/// leftover claim is released so the unit is retried from the top.
pub fn release_claim(
    client: &dyn GitlabClient,
    project: &Project,
    kind: ItemKind,
    iid: u64,
    me: &User,
    marker_id: u64,
    diag: &Diagnostics,
) {
    if let Err(e) = client.remove_label(project, kind, iid, CLAIMED_LABEL) {
        diag.err(&e);
    }
    if let Err(e) = unassign(client, project, kind, iid, me) {
        diag.err(&e);
    }
    delete_marker(client, project, kind, iid, marker_id, diag);
}

/// Release one stale claim named by a whole journal key (ADR-0059), shared by both
/// triggers' `release_stale` override.
///
/// `None` — the key is not a [`claim_key_for`] shape, so it names nothing releasable
/// and the entry is dropped. `Some(true)` — released (best-effort, per the ADR-0059
/// contract). There is no `Some(false)` retry arm: GitLab addresses a single
/// `project`, so the key's location half is not reconstructed into a call — the
/// release always targets this trigger's own project, exactly as the pre-marker
/// `release_stale_claim` did.
pub(crate) fn release_stale(
    client: &dyn GitlabClient,
    project: &Project,
    kind: ItemKind,
    key: &str,
    me: &User,
    diag: &Diagnostics,
) -> Option<bool> {
    let (_location, iid, marker_id) = split_claim_key(key)?;
    release_claim(client, project, kind, iid, me, marker_id, diag);
    Some(true)
}

#[cfg(test)]
mod tests {
    //! No network: these drive the in-memory `MockClient`.

    use super::*;
    use crate::client::{Action, MockClient};
    use afkd_engine::testutil::{FakeClock, Tick};
    use afkd_forge::claim::is_claim;

    fn project() -> Project {
        Project::new("group/widgets")
    }

    fn me() -> User {
        User {
            id: 1,
            username: "me".into(),
        }
    }

    /// A contender identity: GitLab's claim identity is the whole user record, and
    /// the marker's owner field is the **username** (the handle GitLab shows and
    /// `author_me` compares).
    fn bot(id: u64, username: &str) -> User {
        User {
            id,
            username: username.into(),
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

    /// Claim item `(kind, iid)` for `owner` against `c` with a live stop token and a
    /// settling clock — the shape every claim test but the stop ones drives.
    fn claim(c: &MockClient, kind: ItemKind, iid: u64, owner: &User) -> Claimed {
        claim_item(
            c,
            &project(),
            kind,
            iid,
            owner,
            &settling(),
            &StopToken::new(),
            &Diagnostics::new(),
        )
        .expect("the claim ran")
    }

    /// The `[afkd-claim]` markers left on item `(kind, iid)`, as `(id, body)`. Read
    /// through the trait's own list call — the same thing the claim reads — so no
    /// test-only accessor can disagree with production about what is on the thread.
    fn markers_on(c: &MockClient, kind: ItemKind, iid: u64) -> Vec<(u64, String)> {
        c.list_notes(&project(), kind, iid)
            .expect("read the thread")
            .into_iter()
            .filter(|n| is_claim(&n.body))
            .map(|n| (n.id, n.body))
            .collect()
    }

    /// The note ids this claim deleted, in order.
    fn deleted(c: &MockClient) -> Vec<u64> {
        c.actions()
            .iter()
            .filter_map(|a| match a {
                Action::DeleteComment { id, .. } => Some(*id),
                _ => None,
            })
            .collect()
    }

    /// The id of the surviving marker `owner` posted on `(kind, iid)` — the winner's,
    /// by construction (a loser deletes its own on the way out).
    fn surviving_marker(c: &MockClient, kind: ItemKind, iid: u64, owner: &str) -> u64 {
        let text = claim_text(owner);
        markers_on(c, kind, iid)
            .into_iter()
            .find(|(_, body)| *body == text)
            .map(|(id, _)| id)
            .unwrap_or_else(|| panic!("no surviving marker for {owner}"))
    }

    /// Two contenders claiming the same issue **in the same second**: exactly one
    /// wins and the loser leaves no marker.
    ///
    /// The post clock is frozen, so both markers carry an identical `created_at` and
    /// the only thing that *can* decide is `won_claim`'s `(created_at, id)` tie-break
    /// on the ids the forge minted. Sequential calls against one mock are how the
    /// race is staged (a unit test has no true concurrency); each contender runs the
    /// same `claim_item` the trigger calls, and the trigger contributes nothing to
    /// the decision.
    #[test]
    fn two_contenders_in_the_same_second_yield_exactly_one_winner() {
        let c = MockClient::new(1, "bot-a");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        c.set_clock(T);

        let first = claim(&c, ItemKind::Issue, 7, &bot(1, "bot-a"));
        let second = claim(&c, ItemKind::Issue, 7, &bot(2, "bot-b"));

        // Exactly one win, and it is the earlier id — the tie-break, not the order
        // of the calls (both markers carry second `T`).
        assert_eq!(
            first,
            Claimed::Won(surviving_marker(&c, ItemKind::Issue, 7, "bot-a"))
        );
        assert_eq!(second, Claimed::Lost);
        // One marker survives on the thread, and it is the *winner's*: the loser
        // deleted its own on the way out.
        assert_eq!(
            markers_on(&c, ItemKind::Issue, 7)
                .into_iter()
                .map(|(_, body)| body)
                .collect::<Vec<_>>(),
            vec![claim_text("bot-a")]
        );
        let winner = surviving_marker(&c, ItemKind::Issue, 7, "bot-a");
        assert_eq!(deleted(&c).len(), 1, "one delete: {:?}", deleted(&c));
        assert!(
            !deleted(&c).contains(&winner),
            "the loser deleted its own marker, never the winner's"
        );
    }

    /// The N-way shape of the same rule, on the **MR** kind: five contenders in one
    /// second leave one winner, four losses, and one marker.
    #[test]
    fn n_contenders_in_the_same_second_yield_exactly_one_winner() {
        let c = MockClient::new(1, "bot-1");
        c.add_mr(3, 1, "bot-1", "feature/x");
        c.set_clock(T);

        // A non-ASCII owner among them: the identity is handed through verbatim, and
        // the decision must not care what it says.
        let owners = ["bot-1", "björn-öst[bot]", "bot-3", "bot-4", "bot-5"];
        let outcomes: Vec<Claimed> = owners
            .iter()
            .enumerate()
            .map(|(i, o)| claim(&c, ItemKind::MergeRequest, 3, &bot(i as u64 + 1, o)))
            .collect();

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
            markers_on(&c, ItemKind::MergeRequest, 3)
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
    /// the claim path records only a note — no assignee or label write can be
    /// deciding it.
    #[test]
    fn the_claim_never_concludes_it_won_from_its_own_write() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        c.set_clock(T);
        // A rival marker that landed between our post and our re-read, one second
        // earlier and so strictly ahead of us in the order.
        c.rival_claims_next(99, "rival", 42, T - 1);

        assert_eq!(claim(&c, ItemKind::Issue, 7, &me()), Claimed::Lost);
        assert_eq!(
            markers_on(&c, ItemKind::Issue, 7),
            vec![(42, claim_text("rival"))],
            "our marker is gone; the rival's is untouched"
        );
        assert!(
            !c.actions()
                .iter()
                .any(|a| matches!(a, Action::Assign { .. } | Action::Label { .. })),
            "the claim writes no assignee and no label at all: {:?}",
            c.actions()
        );
    }

    /// The claim is routed by `kind`: a marker posted on MR !7 is invisible to a
    /// claim of issue #7, so two items sharing an iid never contend. (GitLab's two
    /// paths are the vendor's genuine divergence; a hard-coded one would silently
    /// read the wrong thread.)
    #[test]
    fn a_claim_reads_only_its_own_kinds_thread() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        c.add_mr(7, 1, "me", "feature/x");
        c.set_clock(T);
        // An earlier, still-live rival marker — on the MR's thread only.
        c.add_note_body(
            ItemKind::MergeRequest,
            7,
            42,
            99,
            "rival",
            &claim_text("rival"),
            T - 1,
        );

        assert!(
            matches!(claim(&c, ItemKind::Issue, 7, &me()), Claimed::Won(_)),
            "the MR's marker never reaches the issue's claim"
        );
        assert_eq!(claim(&c, ItemKind::MergeRequest, 7, &me()), Claimed::Lost);
    }

    /// The marker order is each comment's **creation** time: a rival created before
    /// ours but *edited* after it still wins, and the mirror image still loses. Under
    /// `updated_at` both assertions would flip.
    #[test]
    fn an_edited_older_claim_still_orders_first() {
        // Created before ours, edited long after: still first.
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        c.set_clock(T);
        c.add_note_edited(
            ItemKind::Issue,
            7,
            42,
            99,
            "rival",
            &claim_text("rival"),
            T - 10,
            T + 9_000,
        );
        assert_eq!(claim(&c, ItemKind::Issue, 7, &me()), Claimed::Lost);

        // Created after ours, edited before it: never a threat.
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        c.set_clock(T);
        c.add_note_edited(
            ItemKind::Issue,
            7,
            42,
            99,
            "rival",
            &claim_text("rival"),
            T + 10,
            T - 10,
        );
        assert!(matches!(
            claim(&c, ItemKind::Issue, 7, &me()),
            Claimed::Won(_)
        ));
    }

    /// Our marker is deleted and nothing
    /// is claimed. `Abandoned`, not `Lost`, so the candidate loop above stops rather
    /// than posting a marker on every remaining candidate.
    #[test]
    fn a_stop_during_the_settle_abandons_and_leaves_no_marker() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);

        let outcome = claim_item(
            &c,
            &project(),
            ItemKind::Issue,
            7,
            &me(),
            // Every wait interrupted: the settle never completes.
            &FakeClock::interrupting([]),
            &StopToken::new(),
            &Diagnostics::new(),
        )
        .unwrap();

        assert_eq!(outcome, Claimed::Abandoned);
        assert!(
            markers_on(&c, ItemKind::Issue, 7).is_empty(),
            "{:?}",
            markers_on(&c, ItemKind::Issue, 7)
        );
        assert_eq!(deleted(&c).len(), 1);
    }

    #[test]
    fn a_stop_at_the_commit_point_abandons_and_leaves_no_marker() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        let stop = StopToken::new();
        stop.stop();

        let outcome = claim_item(
            &c,
            &project(),
            ItemKind::Issue,
            7,
            &me(),
            &settling(),
            &stop,
            &Diagnostics::new(),
        )
        .unwrap();

        assert_eq!(outcome, Claimed::Abandoned);
        assert!(
            markers_on(&c, ItemKind::Issue, 7).is_empty(),
            "the uncommitted claim left no marker: {:?}",
            markers_on(&c, ItemKind::Issue, 7)
        );
    }

    /// The error is
    /// still the caller's to log, but the item is not left locked for an hour by a
    /// claim nobody is acting on.
    #[test]
    fn a_failed_reread_deletes_our_marker_and_propagates() {
        let c = MockClient::new(1, "me");
        c.add_issue(7, "T", "B", &["afkd::ready"]);
        c.fail("list notes");

        let err = claim_item(
            &c,
            &project(),
            ItemKind::Issue,
            7,
            &me(),
            &settling(),
            &StopToken::new(),
            &Diagnostics::new(),
        )
        .expect_err("the re-read failure propagates");
        assert_eq!(err.stage(), "list notes");

        c.clear_failure();
        assert!(
            markers_on(&c, ItemKind::Issue, 7).is_empty(),
            "{:?}",
            markers_on(&c, ItemKind::Issue, 7)
        );
    }

    /// A marker older than the claim lifetime does not block a new claim, and
    /// one exactly *at* the boundary still does. Liveness is measured against our own
    /// post time, so the fixture is hermetic.
    #[test]
    fn a_marker_past_the_claim_lifetime_does_not_block_a_new_claim() {
        let lifetime = CLAIM_LIFETIME.as_secs();
        for (age, blocks) in [(lifetime + 1, false), (lifetime, true)] {
            let c = MockClient::new(1, "me");
            c.add_issue(7, "T", "B", &["afkd::ready"]);
            c.set_clock(T);
            c.add_note_body(
                ItemKind::Issue,
                7,
                42,
                99,
                "crashed-bot",
                &claim_text("crashed-bot"),
                T - age,
            );

            let outcome = claim(&c, ItemKind::Issue, 7, &me());
            assert_eq!(
                matches!(outcome, Claimed::Lost),
                blocks,
                "a marker {age}s old: {outcome:?}"
            );
        }
    }

    /// `assign_me` **unions** the bot into the assignee set rather than
    /// replacing it, so a human already on the item keeps their assignment. Under the
    /// old replace-set `PUT` this evicted them.
    #[test]
    fn do_action_assign_me_unions_the_bot_in() {
        let c = MockClient::new(1, "me");
        c.add_issue_assigned(7, "T", "B", &[], &[(99, "robertreviewer")]);
        do_action(
            &c,
            &project(),
            ItemKind::Issue,
            7,
            &LifecycleAction::AssignMe,
            &me(),
            &RunFacts::none(),
        )
        .unwrap();
        assert_eq!(c.assignee_ids(ItemKind::Issue, 7), vec![99, 1]);

        // Idempotent: a set that already carries us is not re-`PUT` at all.
        let before = c.actions().len();
        do_action(
            &c,
            &project(),
            ItemKind::Issue,
            7,
            &LifecycleAction::AssignMe,
            &me(),
            &RunFacts::none(),
        )
        .unwrap();
        assert_eq!(
            c.actions().len(),
            before,
            "no redundant write: {:?}",
            c.actions()
        );
    }

    /// `unassign` takes back **only** the bot's own row; the human co-assignee
    /// survives. Under the old all-clearing `assignee_ids: []` they did not.
    #[test]
    fn do_action_unassign_removes_only_the_bot() {
        let c = MockClient::new(1, "me");
        c.add_issue_assigned(7, "T", "B", &[], &[(99, "robertreviewer"), (1, "me")]);
        do_action(
            &c,
            &project(),
            ItemKind::Issue,
            7,
            &LifecycleAction::Unassign,
            &me(),
            &RunFacts::none(),
        )
        .unwrap();
        assert_eq!(c.assignee_ids(ItemKind::Issue, 7), vec![99]);
        assert!(c.actions().iter().any(|a| matches!(
            a,
            Action::Assign { ids, .. } if ids == &vec![99]
        )));
    }

    /// Releasing drops the status label, our own marker, and **only** afkd's
    /// own assignee row: a human's assignment survives the reaper untouched, and a
    /// note that is not ours is left on the thread.
    #[test]
    fn release_claim_drops_the_label_and_our_marker_and_only_our_assignee() {
        let c = MockClient::new(1, "me");
        c.add_issue_assigned(
            7,
            "T",
            "B",
            &["afkd::claimed"],
            &[(99, "robertreviewer"), (1, "me")],
        );
        c.add_note_body(ItemKind::Issue, 7, 42, 1, "me", &claim_text("me"), 100);
        c.add_note_body(
            ItemKind::Issue,
            7,
            43,
            99,
            "robertreviewer",
            "any progress?",
            200,
        );

        release_claim(
            &c,
            &project(),
            ItemKind::Issue,
            7,
            &me(),
            42,
            &Diagnostics::new(),
        );

        assert!(!c.has_label(ItemKind::Issue, 7, CLAIMED_LABEL));
        assert!(markers_on(&c, ItemKind::Issue, 7).is_empty());
        assert_eq!(
            c.assignee_ids(ItemKind::Issue, 7),
            vec![99],
            "only afkd's own assignee row is taken back"
        );
        assert_eq!(
            c.list_notes(&project(), ItemKind::Issue, 7).unwrap().len(),
            1,
            "only the marker was deleted"
        );
    }

    /// The reaper's key handling over the shapes it can be handed: a well-formed
    /// three-part key releases, and anything that is not a claim key at all names
    /// nothing releasable. GitLab is single-project, so there is no `Some(false)`
    /// retry arm — the location half is never reconstructed into a call.
    #[test]
    fn release_stale_reads_the_key_shapes() {
        let c = MockClient::new(1, "me");
        c.add_issue_assigned(7, "T", "B", &["afkd::claimed"], &[(1, "me")]);
        c.add_note_body(ItemKind::Issue, 7, 4242, 1, "me", &claim_text("me"), 100);

        assert_eq!(
            release_stale(
                &c,
                &project(),
                ItemKind::Issue,
                "group/widgets#7#4242",
                &me(),
                &Diagnostics::new()
            ),
            Some(true)
        );
        assert!(
            markers_on(&c, ItemKind::Issue, 7).is_empty(),
            "the marker was reaped"
        );
        assert!(!c.has_label(ItemKind::Issue, 7, CLAIMED_LABEL));
        assert!(c.assignee_ids(ItemKind::Issue, 7).is_empty());

        // The pre-marker two-part key an older binary persisted: not read, not
        // migrated (ADR-0069) — it names nothing releasable, so it is dropped.
        for key in ["group/widgets#7", "garbage", ""] {
            assert_eq!(
                release_stale(
                    &c,
                    &project(),
                    ItemKind::Issue,
                    key,
                    &me(),
                    &Diagnostics::new()
                ),
                None,
                "{key:?} names nothing releasable"
            );
        }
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
