//! Drive scaffolding shared by both Gitea triggers (ADR-0031): the env/scratch
//! spellings, the credentials-env builder, the lifecycle-action executor over the
//! [`GiteaClient`] seam, and the **claim** — a `[afkd-claim]` marker comment
//! decided by `afkd_forge::claim`'s pure winner rule.
//!
//! The claim is a marker, not an assignee. Gitea's assignee write is a *replace
//! set*, so an assign-and-re-read claim decides from its own write: two instances
//! can both conclude they won (or both back off and wipe the winner's claim). The
//! marker is written into the issue's append-only comment log, settled, re-read,
//! and won iff a pure function of that shared list names us — the same decision
//! Trello makes, and the reason it lives in `afkd_forge` (ADR-0031's revision).
//! The assignee and the `afkd/claimed` label keep the role the ADR always gave
//! them: **visible status**, written after the claim is decided. The label is
//! additionally the re-pick gate, so the trigger — not a user's `on_claim` list —
//! is what adds it.
//!
//! These are vendor-internal names and decisions — the engine names none of them
//! (ADR-0006). The two triggers differ only in their eligibility/watermark logic;
//! everything here is identical between them and so lives in one place.

use std::collections::BTreeMap;
use std::time::SystemTime;

use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::run_ref;
use afkd_engine::step::RunFacts;
use afkd_engine::sync::StopToken;
use afkd_forge::claim::{
    claim_key, claim_text, is_claim, split_claim_key, won_claim, ClaimMarker, CLAIM_LIFETIME,
    CLAIM_SETTLE,
};
use afkd_forge::{ClaimFault, Diagnostics};

use crate::client::{GiteaClient, GiteaError, IssueComment, Label, Repo};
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
/// internal name, like Trello's `[afkd-claim]` marker (ADR-0031). It is also the
/// **re-pick gate** the triggers' `eligible` reads, so the trigger creates it in a
/// repository that does not define it ([`ensure_labels`]) — Gitea would otherwise
/// drop the write and re-claim the unit on every poll, forever.
pub const CLAIMED_LABEL: &str = "afkd/claimed";

/// The label the trigger adds when a run **parks** an issue awaiting human input
/// (the clarification gate), and removes again on the next claim. A fixed
/// internal name, sibling of [`CLAIMED_LABEL`]: the trigger manages it itself so
/// the awaiting state stays authoritative regardless of any user
/// `on_needs_input` actions.
pub(crate) const AWAITING_LABEL: &str = "afkd/awaiting-reply";

/// The colour every afkd-managed label is created with (`CreateLabelOption`
/// requires a `color` beside the name). One constant for both, so a repository
/// afkd set up itself shows a consistent pair of badges.
pub(crate) const AFKD_LABEL_COLOR: &str = "#7057ff";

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

/// The repository's definition of label `name`, if it has one — the whole
/// [`Label`], because its two halves are both needed: the id a by-id removal must
/// name, and the `exclusive` flag [`ensure_labels`] refuses to build a gate on.
pub(crate) fn label_named(
    client: &dyn GiteaClient,
    repo: &Repo,
    name: &str,
) -> Result<Option<Label>, GiteaError> {
    Ok(client
        .list_labels(repo)?
        .into_iter()
        .find(|l| l.name == name))
}

/// Whether a failure is a **definite** verdict — the forge answered, and the answer
/// will not change on the next beat — as opposed to a blip worth retrying.
///
/// A [`Refused`](GiteaError::Refused) is definite by construction (the forge did the
/// thing it was going to do, and it was not what was asked), and so is a **4xx**: a
/// permission or a validity problem is not cured by polling again. A 5xx, a
/// transport failure and an undecodable body are all transient. Only a definite
/// verdict may become a [`ClaimFault::Fatal`] that takes the service down.
pub(crate) fn definite(e: &GiteaError) -> bool {
    match e {
        GiteaError::Refused { .. } => true,
        GiteaError::Status { status, .. } => (400..500).contains(status),
        GiteaError::Transport { .. } | GiteaError::Decode { .. } => false,
    }
}

/// Make sure `repo` defines the afkd-managed labels `names`, creating any it lacks
/// as **plain, non-exclusive** labels.
///
/// This exists because Gitea *silently drops* a label name the repository does not
/// define, answering success either way: without the ensure, a repo that never
/// created `afkd/claimed` never gets the re-pick gate set, so every poll re-claims
/// the same issue and opens another PR — forever.
///
/// Non-exclusive is not a preference but the rule. An **exclusive** label is removed
/// the moment another exclusive label in the same scope is added
/// (`RemoveDuplicateExclusiveIssueLabels`), so an exclusive `afkd/claimed` would be
/// stripped by a user's own `on_claim { label_add "afkd/inprogress" }` and the same
/// loop would come back in a repo where every label exists. An already-defined
/// exclusive `afkd/claimed` is therefore refused outright rather than worked around:
/// it is a repo-configuration fault only a human can fix, so it is [`Fatal`] — as is
/// a definite refusal of the create. Anything transient stays a retried poll error.
///
/// [`Fatal`]: ClaimFault::Fatal
fn ensure_labels(
    client: &dyn GiteaClient,
    repo: &Repo,
    names: &[&str],
) -> Result<(), ClaimFault<GiteaError>> {
    // A failed listing is the ordinary poll error it has always been (a 404 on the
    // repo is not this path's business), so it takes the blanket transient `?`.
    let defined = client.list_labels(repo)?;
    for name in names {
        match defined.iter().find(|l| l.name == *name) {
            Some(label) if label.exclusive => {
                return Err(ClaimFault::Fatal(format!(
                    "label “{name}” on {} is an exclusive scoped label, and afkd's own \
                     labels must not be: gitea strips an exclusive label as soon as another \
                     label in its scope is added, so the claim gate would vanish and the \
                     unit would be claimed again on every poll — recreate “{name}” without \
                     the exclusive flag",
                    repo.full_name()
                )));
            }
            Some(_) => {}
            None => {
                if let Err(e) = client.create_label(repo, name, AFKD_LABEL_COLOR, false) {
                    return Err(if definite(&e) {
                        ClaimFault::Fatal(format!(
                            "label “{name}” cannot be created on {}: {e}",
                            repo.full_name()
                        ))
                    } else {
                        ClaimFault::Transient(e)
                    });
                }
            }
        }
    }
    Ok(())
}

/// [`ensure_labels`] for the issue trigger: both labels it manages — the claim gate
/// and the park's awaiting-reply marker.
pub(crate) fn ensure_issue_labels(
    client: &dyn GiteaClient,
    repo: &Repo,
) -> Result<(), ClaimFault<GiteaError>> {
    ensure_labels(client, repo, &[CLAIMED_LABEL, AWAITING_LABEL])
}

/// [`ensure_labels`] for the PR trigger, which writes the claim's status label but
/// never parks.
pub(crate) fn ensure_claimed_label(
    client: &dyn GiteaClient,
    repo: &Repo,
) -> Result<(), ClaimFault<GiteaError>> {
    ensure_labels(client, repo, &[CLAIMED_LABEL])
}

/// Classify a failed **claim status-label** write, the one both triggers make on a
/// won claim.
///
/// That label is the re-pick gate, so a *definite* refusal is not a blemish on an
/// otherwise fine run: the unit would be claimed again on the next poll, and the one
/// after that. It fails the service with a sentence naming the repo, the unit and the
/// label. A transient failure is the swallowed, retried poll error it has always been.
pub(crate) fn claim_label_fault(
    repo: &Repo,
    index: u64,
    name: &str,
    e: GiteaError,
) -> ClaimFault<GiteaError> {
    if definite(&e) {
        ClaimFault::Fatal(format!(
            "label “{name}” cannot be applied to {}#{index}: {e} — without it the claim has \
             no re-pick gate, so the unit would be claimed again on every poll",
            repo.full_name()
        ))
    } else {
        ClaimFault::Transient(e)
    }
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
/// is a no-op (nothing to remove). `LabelAdd`, by contrast, is **not** forgiving of
/// an undefined name: Gitea drops it under a success status, and the client turns
/// that into an error — so a `label_add` naming a label the repository does not
/// define fails the moment rather than quietly doing nothing.
pub fn do_action(
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
    action: &LifecycleAction,
    me: &str,
    facts: &RunFacts,
) -> Result<(), GiteaError> {
    match action {
        // Both assignee verbs are self-scoped: Gitea has only a replace-set `PATCH`,
        // so a bare write would evict (or clear) a human's assignment. They
        // read-modify-write instead — the status afkd shows is its **own** row in
        // the assignee set, never the whole set.
        LifecycleAction::AssignMe => assign_me(client, repo, index, me),
        LifecycleAction::Unassign => unassign_me(client, repo, index, me),
        LifecycleAction::LabelAdd(name) => client.add_label(repo, index, name),
        LifecycleAction::LabelRemove(name) => match label_named(client, repo, name)? {
            Some(label) => client.remove_label(repo, index, &label.id.to_string()),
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

/// Add `me` to issue/PR `index`'s assignees, leaving every other assignee alone
/// (`assign_me`, and the status half of a won claim). A no-op write is still a
/// write — the re-read is what makes the union safe, and skipping the `PATCH` when
/// we are already there is only a saved round-trip.
fn assign_me(
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
    me: &str,
) -> Result<(), GiteaError> {
    let issue = client.get_issue(repo, index)?;
    if issue.assigned_to(me) {
        return Ok(());
    }
    let mut assignees: Vec<String> = issue.assignees.iter().map(|u| u.login.clone()).collect();
    assignees.push(me.to_string());
    client.patch_assignees(repo, index, &assignees).map(|_| ())
}

/// Remove `me` from issue/PR `index`'s assignees, leaving every human assignee in
/// place. The `unassign` action and the park's release both go through here: the
/// bare `PATCH …{"assignees":[]}` they used to write cleared a human's assignment
/// too, which is not afkd's to release.
pub(crate) fn unassign_me(
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
    me: &str,
) -> Result<(), GiteaError> {
    let issue = client.get_issue(repo, index)?;
    if !issue.assigned_to(me) {
        return Ok(());
    }
    let assignees: Vec<String> = issue
        .assignees
        .iter()
        .filter(|u| u.login != me)
        .map(|u| u.login.clone())
        .collect();
    client.patch_assignees(repo, index, &assignees).map(|_| ())
}

/// What one claim attempt decided.
///
/// Three outcomes, not two, because the candidate loops around this call must tell
/// them apart: a **lost** race means "this unit is someone else's, try the next
/// candidate", while an **abandoned** attempt means a stop landed before the claim
/// committed, so the poll must claim nothing further — posting and deleting a
/// marker on every remaining candidate of every repo during a drain is exactly the
/// commit-point contract this claim is porting from Trello.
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
/// contenders compute identically.
///
/// Every non-winning exit — a stop during the settle, a failed re-read, a stop at
/// the commit point, a lost race — deletes our marker on the way out, so a marker
/// never outlives the attempt that posted it. Those deletes are best-effort
/// (logged through `diag`): a leaked marker ages out after [`CLAIM_LIFETIME`].
///
/// The claim runs in the drive loop **before** the visible status (`afkd/claimed`,
/// then `on_claim`).
pub fn claim_issue(
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
    me: &str,
    clock: &dyn Clock,
    stop: &StopToken,
    diag: &Diagnostics,
) -> Result<Claimed, GiteaError> {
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
/// reads ([`won_claim`]): the comment id ties are broken on, the **creation** time
/// the order and the age are measured with, and the text the marker predicate
/// reads. Creation, not `updated_at`: editing an older comment must not reshuffle
/// who spoke first. The whole list is handed over unfiltered — the marker
/// predicate lives inside the decision.
fn claim_markers(comments: &[IssueComment]) -> Vec<ClaimMarker<u64>> {
    comments
        .iter()
        .map(|c| ClaimMarker {
            id: c.id,
            posted_at: c.created_at,
            text: c.body.clone(),
        })
        .collect()
}

/// Delete one claim marker, best-effort: a failure is diagnosed, never propagated
/// (a leaked marker ages out after [`CLAIM_LIFETIME`], and every caller is already
/// on its way out). Reached from outside the claim too — a fatal verdict raised
/// *after* a claim was won releases its marker on the way out, so a crash does not
/// leave one blocking the next claim for a whole [`CLAIM_LIFETIME`].
pub(crate) fn delete_marker(
    client: &dyn GiteaClient,
    repo: &Repo,
    marker_id: u64,
    diag: &Diagnostics,
) {
    if let Err(e) = client.delete_comment(repo, marker_id) {
        diag.err(&e);
    }
}

/// Release afkd's claim on an issue/PR: remove the `afkd/claimed` status label and
/// delete the claim marker. Best-effort (a partial release is no worse than the
/// leaked claim it undoes). **Assignees are not touched** — the claim never wrote
/// the whole set, so releasing must not clear a human's assignment.
///
/// The startup stale-claim reaper (ADR-0059) is what calls it: a crashed run's
/// leftover claim is released so the unit is retried from the top.
pub fn release_claim(
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
    marker_id: u64,
    diag: &Diagnostics,
) {
    match label_named(client, repo, CLAIMED_LABEL) {
        Ok(Some(label)) => {
            if let Err(e) = client.remove_label(repo, index, &label.id.to_string()) {
                diag.err(&e);
            }
        }
        Ok(None) => {}
        Err(e) => diag.err(&e),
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
    client: &dyn GiteaClient,
    key: &str,
    diag: &Diagnostics,
) -> Option<bool> {
    let (location, number, marker_id) = split_claim_key(key)?;
    // A location half with no `owner/name` shape cannot be reconstructed into a
    // call, but the key is well-formed — leave it to retry rather than dropping it.
    let Some(repo) = Repo::parse(location) else {
        return Some(false);
    };
    release_claim(client, &repo, number, marker_id, diag);
    Some(true)
}

/// Park issue/PR `index` awaiting human input: add [`AWAITING_LABEL`], remove
/// [`CLAIMED_LABEL`] (by id — never the all-clearing bare path), and unassign
/// **afkd only**. This releases the issue to a human **without closing it**.
/// Best-effort in order: the first error is returned for the caller to log. The
/// claim marker is released separately, at the end of the run like every other
/// terminal moment.
pub(crate) fn park_issue(
    client: &dyn GiteaClient,
    repo: &Repo,
    index: u64,
    me: &str,
) -> Result<(), GiteaError> {
    client.add_label(repo, index, AWAITING_LABEL)?;
    if let Some(label) = label_named(client, repo, CLAIMED_LABEL)? {
        client.remove_label(repo, index, &label.id.to_string())?;
    }
    unassign_me(client, repo, index, me)?;
    Ok(())
}

/// The watermark: the newest `updated_at` among the bot's **own** comments, or
/// `None` when the bot has said nothing yet (every human comment then counts as
/// new). The comment-only analogue of `afkd_forge::feedback::watermark`.
///
/// A claim marker is not afkd speaking: our own would otherwise suppress the reply
/// gate sitting beside it (a claim posted on a parked issue would read as the bot
/// having answered), so it is skipped here exactly as the shared decision skips it.
pub(crate) fn comment_watermark(comments: &[IssueComment], me: &str) -> Option<SystemTime> {
    comments
        .iter()
        .filter(|c| c.user.login == me && !is_claim(&c.body))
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
///
/// A claim marker is dropped whatever its author: a **rival's** carries a different
/// login and would otherwise be delivered to the brief as human feedback (and count
/// as the reply that unparks an issue).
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
                && !is_claim(&c.body)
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
    use crate::client::{Action, MockClient, User};
    use afkd_engine::testutil::{FakeClock, Tick};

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

    /// The decision is a pure function of the **re-read**: our own post succeeded and
    /// handed us an id, yet an earlier live rival that landed during the settle takes
    /// the unit. Nothing concludes "I won" from its own write, and the claim path
    /// records only a comment (no assignee write can be deciding it).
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
            !c.actions()
                .iter()
                .any(|a| matches!(a, Action::Assign { .. })),
            "the claim writes no assignee at all: {:?}",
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
        assert_eq!(
            c.comment_reads(),
            0,
            "an abandoned settle never reaches the re-read"
        );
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

    /// Releasing never clears an assignee it did not set. The reaper's release
    /// removes the status label and the crashed run's marker; a human's assignment
    /// (and afkd's own, which only `on_fail`/park take back) is left byte-identical.
    #[test]
    fn release_claim_drops_the_label_and_marker_but_no_assignee() {
        let c = MockClient::new("me");
        c.add_issue_assigned(7, "T", "B", &["afkd/claimed"], &["alice", "me"]);
        c.add_comment_body(7, 42, "me", &claim_text("me"), 100);
        c.add_comment_body(7, 43, "alice", "any progress?", 200);

        release_claim(&c, &repo(), 7, 42, &Diagnostics::new());

        assert!(!c.has_label(7, CLAIMED_LABEL));
        assert!(markers_on(&c, 7).is_empty());
        assert_eq!(
            c.assignees_of(7),
            vec!["alice".to_string(), "me".to_string()],
            "the assignee set is untouched"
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
            release_stale(&c, "acme/widgets#7#4242", &Diagnostics::new()),
            Some(true)
        );
        assert!(markers_on(&c, 7).is_empty(), "the marker was reaped");
        assert!(!c.has_label(7, CLAIMED_LABEL));

        // A location half with no `owner/name` shape: retried, not dropped.
        assert_eq!(
            release_stale(&c, "not-a-repo#7#4242", &Diagnostics::new()),
            Some(false)
        );
        // The pre-marker two-part key an older binary persisted: not read, not
        // migrated (ADR-0069) — it names nothing releasable, so it is dropped.
        assert_eq!(
            release_stale(&c, "acme/widgets#7", &Diagnostics::new()),
            None
        );
        assert_eq!(release_stale(&c, "garbage", &Diagnostics::new()), None);
    }

    /// `assign_me` is a union, not a replace: claiming an issue a human is already on
    /// keeps them there. `unassign` is its mirror, removing afkd alone.
    #[test]
    fn the_assignee_verbs_are_self_scoped() {
        let c = MockClient::new("me");
        c.add_issue_assigned(7, "T", "B", &[], &["alice"]);

        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::AssignMe,
            "me",
            &RunFacts::none(),
        )
        .unwrap();
        assert_eq!(
            c.assignees_of(7),
            vec!["alice".to_string(), "me".to_string()],
            "the human assignee survives the claim's status write"
        );

        // Assigning again is a no-op, not a duplicate row.
        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::AssignMe,
            "me",
            &RunFacts::none(),
        )
        .unwrap();
        assert_eq!(
            c.assignees_of(7),
            vec!["alice".to_string(), "me".to_string()]
        );

        do_action(
            &c,
            &repo(),
            7,
            &LifecycleAction::Unassign,
            "me",
            &RunFacts::none(),
        )
        .unwrap();
        assert_eq!(
            c.assignees_of(7),
            vec!["alice".to_string()],
            "unassign releases afkd's own row only"
        );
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

    /// A `label_add` naming a label the repository does not define is an
    /// error, not a quiet no-op: Gitea drops the name and answers success, the client
    /// reads the resulting list and refuses, and `apply_actions` abandons the rest of
    /// the moment. The `close` behind it never runs, so a half-applied moment is
    /// surfaced rather than finished.
    #[test]
    fn a_label_add_the_forge_did_not_apply_aborts_the_moment() {
        let c = MockClient::new("me");
        c.add_issue(7, "T", "B", &["afkd/ready"]);
        // `afkd/working` is never defined in this repo — the shape the docs' own
        // example config walks a user straight into.
        let err = apply_actions(
            &c,
            &repo(),
            7,
            &[
                LifecycleAction::LabelAdd("afkd/working".into()),
                LifecycleAction::Close,
            ],
            "me",
            &RunFacts::none(),
        )
        .expect_err("a dropped label add is a failed moment");
        assert_eq!(err.stage(), "add label");
        assert!(
            err.to_string().contains("afkd/working"),
            "the error names the label: {err}"
        );
        assert!(!c.has_label(7, "afkd/working"));
        assert!(
            !c.actions()
                .iter()
                .any(|a| matches!(a, Action::State { .. })),
            "the close after the failed add never ran: {:?}",
            c.actions()
        );
    }

    /// The ensure defines what is missing and leaves what is there: both managed
    /// labels are created **non-exclusive** in a repo that has neither, and a second
    /// pass over the now-complete set creates nothing.
    #[test]
    fn the_ensure_creates_both_managed_labels_non_exclusive() {
        let c = MockClient::new("me");
        // A repo mid-way: the awaiting label exists (the docs named it), the claim
        // gate does not.
        c.register_label(AWAITING_LABEL, false);

        ensure_issue_labels(&c, &repo()).expect("the ensure ran");
        assert_eq!(
            c.list_labels(&repo())
                .unwrap()
                .into_iter()
                .map(|l| (l.name, l.exclusive))
                .collect::<Vec<_>>(),
            vec![
                (AWAITING_LABEL.to_string(), false),
                (CLAIMED_LABEL.to_string(), false),
            ],
            "the missing gate was created, plain"
        );

        // Idempotent: a repo that already defines both is untouched.
        c.fail("create label");
        ensure_issue_labels(&c, &repo()).expect("nothing left to create");
    }

    /// The ensure's refusals, by kind. An **exclusive** managed label is fatal with a
    /// sentence naming repo, label and the exclusivity (a human must recreate it); a
    /// **definite** create failure is fatal naming repo and label; a **transient** one
    /// is the retried poll error it has always been. Both managed names are covered —
    /// the park's label is as much a gate as the claim's.
    #[test]
    fn the_ensure_refuses_an_exclusive_label_and_classifies_a_failed_create() {
        for name in [CLAIMED_LABEL, AWAITING_LABEL] {
            let c = MockClient::new("me");
            c.register_label(name, true);
            let Err(ClaimFault::Fatal(reason)) = ensure_issue_labels(&c, &repo()) else {
                panic!("an exclusive {name} must be fatal");
            };
            for needle in ["acme/widgets", name, "exclusive"] {
                assert!(reason.contains(needle), "{needle:?} missing from: {reason}");
            }
        }

        // A 403 on the create: definite, so fatal, and it says which label on which
        // repo could not be created.
        let c = MockClient::new("me");
        c.refuse("create label", 403);
        let Err(ClaimFault::Fatal(reason)) = ensure_issue_labels(&c, &repo()) else {
            panic!("a refused create must be fatal");
        };
        for needle in ["acme/widgets", CLAIMED_LABEL, "403"] {
            assert!(reason.contains(needle), "{needle:?} missing from: {reason}");
        }

        // A transport blip on the same call, and a 500 on the listing: transient.
        let c = MockClient::new("me");
        c.fail("create label");
        assert!(matches!(
            ensure_issue_labels(&c, &repo()),
            Err(ClaimFault::Transient(_))
        ));
        let c = MockClient::new("me");
        c.fail("list labels");
        assert!(matches!(
            ensure_issue_labels(&c, &repo()),
            Err(ClaimFault::Transient(_))
        ));
    }

    /// The claim's status-label write is classified by the same rule, and its fatal
    /// sentence names the unit it could not gate. A `Refused` (the forge's success
    /// that did nothing) and a 4xx are definite; a 5xx, a transport failure and an
    /// undecodable body are not.
    #[test]
    fn a_definite_claim_label_failure_is_fatal_and_names_the_unit() {
        let refused = GiteaError::Refused {
            stage: "add label",
            reason: "label “afkd/claimed” was not applied".into(),
        };
        let ClaimFault::Fatal(reason) = claim_label_fault(&repo(), 12, CLAIMED_LABEL, refused)
        else {
            panic!("a refused claim label is definite");
        };
        for needle in ["acme/widgets#12", CLAIMED_LABEL] {
            assert!(reason.contains(needle), "{needle:?} missing from: {reason}");
        }

        for definite_error in [
            GiteaError::Status {
                stage: "add label",
                status: 403,
            },
            GiteaError::Status {
                stage: "add label",
                status: 422,
            },
        ] {
            assert!(
                matches!(
                    claim_label_fault(&repo(), 12, CLAIMED_LABEL, definite_error),
                    ClaimFault::Fatal(_)
                ),
                "a 4xx is a definite verdict"
            );
        }
        for transient in [
            GiteaError::Status {
                stage: "add label",
                status: 502,
            },
            GiteaError::Transport {
                stage: "add label",
                reason: "connection reset".into(),
            },
            GiteaError::Decode {
                stage: "add label",
                reason: "not json".into(),
            },
        ] {
            assert!(
                matches!(
                    claim_label_fault(&repo(), 12, CLAIMED_LABEL, transient),
                    ClaimFault::Transient(_)
                ),
                "a blip must never take the service down"
            );
        }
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
    fn park_adds_awaiting_removes_claimed_and_unassigns_afkd_only() {
        let c = MockClient::new("me");
        // The repo defines the awaiting label (the claim path's ensure created it), so
        // the park's write really lands — `a_park_that_cannot_label_is_surfaced` is the
        // other case.
        c.register_label(AWAITING_LABEL, false);
        // A human is on the issue too — the park hands it back to *them*, so their
        // assignment must survive it.
        c.add_issue_assigned(
            7,
            "T",
            "B",
            &["afkd/ready", "afkd/claimed"],
            &["alice", "me"],
        );

        park_issue(&c, &repo(), 7, "me").unwrap();

        assert!(c.has_label(7, AWAITING_LABEL));
        assert!(!c.has_label(7, CLAIMED_LABEL));
        assert!(c.has_label(7, "afkd/ready"), "the source label is kept");
        assert_eq!(c.assignees_of(7), vec!["alice".to_string()]);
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

    /// A claim marker is never afkd speaking, and never a human's word either.
    ///
    /// Asserted as **parity**: the same reply-gate reads over one thread, computed
    /// with and without two markers interleaved into it, must agree — not two
    /// hand-written expectations that could drift. The markers sit exactly where
    /// they would do damage if counted: **ours** after the bot's last word (it would
    /// push the watermark past the reply and leave a parked issue waiting forever)
    /// and a **rival's** newest of all, authored by a different login (it would read
    /// as the human reply that unparks the issue, and be briefed back to the agent
    /// as feedback).
    ///
    /// The thread underneath is the adversarial one: an edited comment, multi-line
    /// prose with a code block, non-ASCII and wide handles.
    #[test]
    fn a_claim_marker_is_never_read_as_conversation() {
        let body = |id: u64, author: &str, text: &str, created: u64, updated: u64| IssueComment {
            id,
            body: text.to_string(),
            user: User {
                login: author.to_string(),
            },
            created_at: std::time::UNIX_EPOCH + std::time::Duration::from_secs(created),
            updated_at: std::time::UNIX_EPOCH + std::time::Duration::from_secs(updated),
        };
        let conversation = [
            body(1, "me", "Which backoff should I use?", 100, 100),
            body(
                2,
                "álvaro",
                "Exponential, please — see §4 of the RFC 🙏\n\n    max_backoff = 30\n",
                150,
                200,
            ),
            body(3, "陳大文", "看起来不对 🚨", 300, 300),
        ];
        let mut with_markers = conversation.to_vec();
        with_markers.push(body(4, "me", &claim_text("me"), 400, 400));
        with_markers.push(body(
            5,
            "björn-öst[bot]",
            &claim_text("björn-öst[bot]"),
            500,
            500,
        ));

        assert_eq!(
            comment_watermark(&with_markers, "me"),
            comment_watermark(&conversation, "me"),
            "a marker is not the bot's last word"
        );
        for allowed in ["álvaro", "陳大文", "björn-öst[bot]"] {
            assert_eq!(
                new_reply_comments(&with_markers, "me", |l| l == allowed),
                new_reply_comments(&conversation, "me", |l| l == allowed),
                "a marker is neither a reply nor a boundary (allowing {allowed})"
            );
        }
        assert_eq!(
            new_reply_comments(&with_markers, "me", |_| true),
            new_reply_comments(&conversation, "me", |_| true)
        );
        // Not vacuous: the marker-free read really does carry the two human replies,
        // and no marker text reaches the brief.
        assert_eq!(
            new_reply_comments(&with_markers, "me", |_| true)
                .iter()
                .map(|i| i.author.clone())
                .collect::<Vec<_>>(),
            vec!["álvaro", "陳大文"]
        );
        // …and the rival's marker allowed by name is still not a reply.
        assert!(new_reply_comments(&with_markers, "me", |l| l == "björn-öst[bot]").is_empty());
    }
}
