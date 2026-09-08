//! The Gitea **issue** trigger (`gitea`, ADR-0031 Capability 1): an effectful
//! provider adapter over the forge's shared unit-drive spine ([`UnitTrigger`]).
//!
//! It polls a repository (or an org's repositories) through the mockable
//! [`GiteaClient`] seam for issues that are **open** and either **assigned to the
//! bot** (the seamless signal — assigning the bot's own user *is* the queue) or
//! carrying the optional **source label** (the classic fallback gate), claims one
//! with a `[afkd-claim]` marker comment (the post → settle → re-read → decide runs
//! here, before the `afkd/claimed` status label and `on_claim`), and runs it to
//! completion inline before polling again — strictly one issue at a time, no
//! fan-out. Its
//! logic — eligibility, the claim, lifecycle reflection — is unit-tested with **no
//! network** by driving it against [`MockClient`](crate::client::MockClient) and a
//! fake clock.
//!
//! Only the vendor half lives here, as [`GiteaIssueUnits`]; the
//! poll/attempt/lifecycle drive around it is `afkd_forge`'s, shared with the other
//! five forge triggers. This is the one trigger that overrides the spine's
//! [`classify`](ForgeUnits::classify), because it is the one with a clarification
//! gate — the third [`UnitOutcome::Park`] disposition.
//!
//! Work is only ever claimed from the assigned-or-labelled, unclaimed set; an
//! issue already carrying `afkd/claimed` is never re-picked (a human's or a
//! crashed run's). To retry such an issue, a human removes the label / re-opens it.
//! That gate only works if the repository *defines* the label — Gitea drops a write
//! naming a label it does not know, under a success status — so the trigger creates
//! `afkd/claimed` (and `afkd/awaiting-reply`) itself when they are missing,
//! **non-exclusive**, before the first claim of each poll.
//!
//! The optional `discuss_with` key turns that intake into a **conversation**: the
//! candidate must additionally pass the comment-tail gate ([`tail_decision`]) — it
//! fires on first sight, then goes quiet once afkd has spoken, and re-fires only on
//! an allowed author's reply — and every turn ends with a backstop comment so afkd
//! is always the last speaker. Unset, none of that machinery runs and the
//! **candidate scan** reads no comments at all (the claim itself always costs one
//! post and one read, whatever the gate says).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use afkd_engine::clock::Clock;
use afkd_engine::step::RunFacts;
use afkd_engine::sync::StopToken;
use afkd_forge::claim::is_claim;
use afkd_forge::watch::{ClaimMemory, WatchSpec};
use afkd_forge::{ClaimFault, Diagnostics, ForgeUnits, SpineSettings, UnitOutcome, UnitTrigger};

use crate::client::{GiteaClient, GiteaError, Issue, IssueComment, Repo};
use crate::common::{
    apply_actions, claim_issue, claim_key_for, claim_label_fault, comment_watermark, creds_env,
    delete_marker, ensure_issue_labels, new_reply_comments, park_issue, release_stale,
    render_feedback_section, renew_marker, unit_key, Claimed, FeedbackItem, AWAITING_LABEL,
    CLAIMED_LABEL, ENV_ISSUE_NUMBER, ENV_REPO, ISSUE_DIR, NUMBER_FILE, PARK_FILE, TASK_FILE,
};
use crate::settings::{DiscussWith, GiteaConfig, LifecycleAction};

/// Where the trigger draws issues from: one repo, or every repo of an org.
enum Target {
    /// A single `owner/name` repository.
    Single(Repo),
    /// Every repository of the named org (resolved each poll).
    Org(String),
}

/// One issue taken on as a unit of work.
pub struct Unit {
    repo: Repo,
    number: u64,
    /// The id of the `[afkd-claim]` marker comment this claim won on — released at
    /// run end, and the tail of the in-flight journal key so a crashed run's marker
    /// is reaped rather than left to block the next claim.
    claim_id: u64,
    title: String,
    body: String,
    /// The comments that unparked this issue (oldest-first, each authored), so the
    /// regenerated brief shows the answer to the question the run parked on. Empty
    /// for a first claim, which reads no comments at all.
    feedback: Vec<FeedbackItem>,
    /// The ids of every comment on the issue at claim time — the "before" half of
    /// the `discuss_with` backstop's last-speaker diff. Empty when the claim read no
    /// comments (the default path), where no backstop runs either.
    before_comments: Vec<u64>,
    /// The login this issue was claimed as. Carried on the unit because the mid-run
    /// watch (`crate::watch_issue`) needs it to tell afkd's own comments from a
    /// human's, and the watch is opened from the spine, which holds no identity —
    /// the claim did, so the claim records it.
    claimed_as: String,
}

/// The `discuss_with` gate resolved for one poll: afkd's own login (the tail
/// boundary and the never-allowed author), whether any author is allowed, and —
/// when not — the allow-list of logins. Resolution is **pure**: a Gitea comment
/// author *is* a login, so unlike Trello's member ids nothing resolves over the
/// network. Resolved once per poll and reused across the candidate scan.
struct DiscussGate {
    self_login: String,
    anyone: bool,
    allowed: HashSet<String>,
}

impl DiscussGate {
    /// Resolve `dw` against the claim identity `me`.
    fn resolve(dw: &DiscussWith, me: &str) -> Self {
        let (anyone, mut allowed) = match dw {
            DiscussWith::Anyone => (true, HashSet::new()),
            DiscussWith::Logins(logins) => (false, logins.iter().cloned().collect()),
        };
        // Self is never an allowed author, however it was named — afkd must not
        // answer itself.
        allowed.remove(me);
        Self {
            self_login: me.to_string(),
            anyone,
            allowed,
        }
    }

    /// Whether a comment by `login` counts as a reply.
    fn allows(&self, login: &str) -> bool {
        login != self.self_login && (self.anyone || self.allowed.contains(login))
    }
}

/// The Gitea issue trigger's vendor half: the target, the intake gates (source
/// label, assignment, the awaiting-reply re-arm and the optional `discuss_with`
/// tail), the claim, and the four lifecycle action lists.
pub struct GiteaIssueUnits {
    /// `Arc`, not `Box`: the mid-run watch (`crate::watch_issue`) polls the same forge
    /// from its own thread for the extent of a run, so the client is shared rather
    /// than owned outright. Every existing call site reads through `&*self.client`
    /// exactly as it did.
    client: Arc<dyn GiteaClient>,
    target: Target,
    source_label: String,
    on_claim: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
    /// Actions run when a unit **parks** awaiting human input (the clarification
    /// gate). Optional extras; the trigger manages the `afkd/awaiting-reply` label.
    on_park: Vec<LifecycleAction>,
    /// The comment-tail claim gate (`discuss_with`): whose reply re-fires an issue
    /// afkd has already spoken on. `None` leaves the claim path reading no comments
    /// outside the awaiting-reply re-arm.
    discuss_with: Option<DiscussWith>,
}

/// The Gitea issue trigger: [`GiteaIssueUnits`] over the forge's unit-drive spine.
pub type GiteaIssueTrigger = UnitTrigger<GiteaIssueUnits>;

impl GiteaIssueUnits {
    /// The repositories to poll this round (one, or the org's current set).
    fn repos(&self) -> Result<Vec<Repo>, GiteaError> {
        match &self.target {
            Target::Single(repo) => Ok(vec![repo.clone()]),
            Target::Org(org) if org.is_empty() => Ok(Vec::new()),
            Target::Org(org) => self.client.org_repos(org),
        }
    }

    /// The candidate issues to consider this poll for one repo: the open issues
    /// that are **assigned to the bot** (`me` among the assignees — the seamless
    /// signal: assigning the bot's user *is* the queue), those carrying the
    /// optional **source label** (the classic fallback gate), or those carrying
    /// **`afkd/awaiting-reply`** (parked work due for re-arm). Any one signal
    /// suffices.
    ///
    /// One `list_issues(.., "open", "")` (an empty `labels` query returns every
    /// open issue) plus a client-side predicate does the whole job: Gitea's repo
    /// issues endpoint has no dependable per-assignee filter, and each `Issue`
    /// already carries its `assignees`. The awaiting label is kept as its own
    /// signal because the source label may not survive the claim (a config may
    /// drop it, or a human may) — re-arm must not depend on it.
    fn candidates(&self, repo: &Repo, me: &str) -> Result<Vec<Issue>, GiteaError> {
        Ok(self
            .client
            .list_issues(repo, "open", "")?
            .into_iter()
            .filter(|issue| {
                issue.assigned_to(me)
                    || (!self.source_label.is_empty() && issue.has_label(&self.source_label))
                    || issue.has_label(AWAITING_LABEL)
            })
            .collect())
    }

    /// Whether `issue` is claimable: open and not already `afkd/claimed`. (The
    /// `open` state is also filtered server-side, but the mock returns the seeded
    /// set, so the guard is enforced here too; the assignment/label eligibility is
    /// decided in [`candidates`](Self::candidates).)
    ///
    /// The whole re-pick gate rests on that label actually landing after a claim,
    /// which is why the claim path both *ensures the repository defines it* and
    /// treats a definite refusal of the write as fatal.
    fn eligible(&self, issue: &Issue) -> bool {
        issue.state == "open" && !issue.has_label(CLAIMED_LABEL)
    }

    /// Apply a lifecycle moment's actions, logging the first failure (the moment
    /// "did not fully apply"). The single place the terminal moments and the claim
    /// funnel through. `facts` carry what the run produced for the terminal moments;
    /// the pre-run claim/park moments pass [`RunFacts::none`].
    ///
    /// Returns whether the moment fully applied — the terminal moments' half of the
    /// [`ForgeUnits::finish`](afkd_forge::ForgeUnits::finish) delivery verdict.
    fn apply(
        &self,
        repo: &Repo,
        index: u64,
        actions: &[LifecycleAction],
        me: &str,
        facts: &RunFacts,
        diag: &Diagnostics,
    ) -> bool {
        if let Err(e) = apply_actions(&*self.client, repo, index, actions, me, facts) {
            diag.err(&e);
            return false;
        }
        true
    }

    /// On the `discuss_with` path, guarantee afkd is the last speaker after a turn.
    /// Re-read the issue's comments (the "after") and compare against the claim-time
    /// snapshot (the "before"): if no comment authored by afkd is new, the agent said
    /// nothing, so post one backstop comment to reclaim last-speaker — without it a
    /// silent turn leaves the human's reply newest and the issue re-fires every poll.
    /// The diff keys on comment **id + author**, never a timestamp, so a lifecycle
    /// comment afkd posted counts as speaking and a human straggler that landed during
    /// the run does not. Our own **claim marker** is new and self-authored but is not
    /// speech, so it is excluded — otherwise every gated turn would look talkative and
    /// the backstop would never fire. If the after-read fails, post anyway: a rare
    /// redundant comment beats risking the re-fire loop.
    fn post_backstop_if_silent(
        &self,
        unit: &Unit,
        me: &str,
        outcome: UnitOutcome,
        facts: &RunFacts,
        diag: &Diagnostics,
    ) {
        let spoke = match self.client.list_issue_comments(&unit.repo, unit.number) {
            Ok(after) => {
                let before: HashSet<u64> = unit.before_comments.iter().copied().collect();
                after
                    .iter()
                    .any(|c| c.user.login == me && !is_claim(&c.body) && !before.contains(&c.id))
            }
            Err(e) => {
                diag.err(&e);
                false
            }
        };
        if !spoke {
            if let Err(e) =
                self.client
                    .post_comment(&unit.repo, unit.number, &backstop_text(outcome, facts))
            {
                diag.err(&e);
            }
        }
    }
}

impl ForgeUnits for GiteaIssueUnits {
    type Client = Box<dyn GiteaClient>;
    type Config = GiteaConfig;
    type Identity = String;
    type Unit = Unit;
    type Error = GiteaError;

    /// The kind label this trigger stamps into a run name (ADR-0050 §5).
    const RUN_KIND: &'static str = "issue";
    const VENDOR: &'static str = "gitea";

    /// Exactly one of `cfg.repo`/`cfg.org` is set (the settings layer enforces it); a
    /// malformed `repo` degrades to an org-less, repo-less target that simply claims
    /// nothing.
    fn new(client: Box<dyn GiteaClient>, cfg: &GiteaConfig) -> Self {
        let client: Arc<dyn GiteaClient> = Arc::from(client);
        let target = if !cfg.org.is_empty() {
            Target::Org(cfg.org.clone())
        } else {
            // A non-parseable repo yields an org with no repos: it claims nothing
            // rather than panicking (settings already validated the shape).
            match Repo::parse(&cfg.repo) {
                Some(repo) => Target::Single(repo),
                None => Target::Org(String::new()),
            }
        };
        Self {
            client,
            target,
            source_label: cfg.source_label.clone(),
            on_claim: cfg.on_claim.clone(),
            on_done: cfg.on_done.clone(),
            on_fail: cfg.on_fail.clone(),
            on_park: cfg.on_park.clone(),
            discuss_with: cfg.discuss_with.clone(),
        }
    }

    fn spine(cfg: &GiteaConfig) -> SpineSettings {
        SpineSettings {
            poll_interval: cfg.poll_interval,
            max_attempts: cfg.max_attempts,
            creds_env: creds_env(cfg),
            watch_interval: cfg.follow_comments,
        }
    }

    /// Resolve the authenticated user (the claim identity).
    fn resolve_me(&self) -> Result<String, GiteaError> {
        Ok(self.client.current_user()?.login)
    }

    /// Find the first eligible issue across the polled repos and claim it.
    fn try_claim_next(
        &self,
        me: &String,
        diag: &Diagnostics,
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> Result<Option<Unit>, ClaimFault<GiteaError>> {
        // Resolve the `discuss_with` gate once per poll, never per issue. `None`
        // (the unset key) reads no comments outside the awaiting-reply re-arm.
        let gate = self
            .discuss_with
            .as_ref()
            .map(|dw| DiscussGate::resolve(dw, me));
        for repo in self.repos()? {
            // The managed labels are ensured lazily, once per repo per **claiming**
            // poll: an idle poll pays nothing, a claiming one pays a single
            // `GET …/labels` — and the ensure runs *before* the first claim, so a
            // repo whose `afkd/claimed` is exclusive posts no marker and starts no
            // run.
            let mut ensured = false;
            for issue in self.candidates(&repo, me)? {
                if !self.eligible(&issue) {
                    continue;
                }
                // The tail check, last among the predicates because it is the one
                // that costs a per-issue read. Two gates share it: a parked
                // (awaiting-reply) issue is the back half of the clarification gate
                // — re-claim it only once a human replied newer than the bot's last
                // word — and `discuss_with` applies that same rule to *every*
                // candidate, so an issue afkd already answered does not re-fire.
                // The unparking replies are retained, not just counted: they are
                // what the regenerated brief delivers back to the agent.
                let parked = issue.has_label(AWAITING_LABEL);
                let mut feedback = Vec::new();
                let mut before_comments = Vec::new();
                if gate.is_some() || parked {
                    let comments = self.client.list_issue_comments(&repo, issue.number)?;
                    let (fires, replies) = tail_decision(&comments, me, gate.as_ref());
                    if !fires {
                        continue;
                    }
                    feedback = replies;
                    before_comments = comments.iter().map(|c| c.id).collect();
                }
                if !ensured {
                    ensure_issue_labels(&*self.client, &repo)?;
                    ensured = true;
                }
                match claim_issue(&*self.client, &repo, issue.number, me, clock, stop, diag)? {
                    Claimed::Won(claim_id) => {
                        // The claim is the marker; the label is the **status** it
                        // shows — and the re-pick gate `eligible` reads, so the
                        // trigger adds it itself rather than trusting a user's
                        // `on_claim` list to spell it. A definite refusal here is
                        // fatal: the gate is what stops this issue being claimed
                        // again on the next poll, and the one after that. The marker
                        // goes with us, so the crash leaves nothing blocking the
                        // claim a human's fix makes possible.
                        if let Err(e) = self.client.add_label(&repo, issue.number, CLAIMED_LABEL) {
                            match claim_label_fault(&repo, issue.number, CLAIMED_LABEL, e) {
                                fatal @ ClaimFault::Fatal(_) => {
                                    delete_marker(&*self.client, &repo, claim_id, diag);
                                    return Err(fatal);
                                }
                                ClaimFault::Transient(e) => diag.err(&e),
                            }
                        }
                        // Re-claim of a parked issue: drop the awaiting-reply marker
                        // so the gate is clean for the next round.
                        if parked {
                            self.apply(
                                &repo,
                                issue.number,
                                &[LifecycleAction::LabelRemove(AWAITING_LABEL.to_string())],
                                me,
                                &RunFacts::none(),
                                diag,
                            );
                        }
                        // First claim of this issue: on_claim runs now (no run yet,
                        // so neutral facts).
                        self.apply(
                            &repo,
                            issue.number,
                            &self.on_claim,
                            me,
                            &RunFacts::none(),
                            diag,
                        );
                        return Ok(Some(Unit {
                            repo,
                            number: issue.number,
                            claim_id,
                            title: issue.title,
                            body: issue.body,
                            feedback,
                            before_comments,
                            claimed_as: me.clone(),
                        }));
                    }
                    // Lost the race for this issue; try the next one.
                    Claimed::Lost => continue,
                    // A stop landed before the claim committed: claim nothing at all,
                    // so no further candidate is even posted to (the commit-point
                    // contract). `drive` leaves on the same stop.
                    Claimed::Abandoned => return Ok(None),
                }
            }
        }
        Ok(None)
    }

    /// Release one stale claim named by the whole journal key (ADR-0059): remove the
    /// `afkd/claimed` status label and delete the crashed run's claim marker, so the
    /// issue is re-pickable and its marker cannot out-order the next claim.
    ///
    /// The whole-key override rather than the halves seam: the key carries a third
    /// component (the marker id) the spine's `<location>#<number>` split cannot see.
    fn release_stale(&self, key: &str, _me: &String, diag: &Diagnostics) -> Option<bool> {
        release_stale(&*self.client, key, diag)
    }

    /// Never called: [`release_stale`](Self::release_stale) is overridden, because
    /// the journal key's third component has no place in this seam's two halves.
    fn release_stale_claim(&self, _location: &str, _number: u64, _me: &String) -> bool {
        false
    }

    /// Keep this unit's claim marker alive for as long as the fire holds it, so a
    /// run outliving `CLAIM_LIFETIME` is not double-claimed by a sibling instance.
    fn renew_claim(&self, unit: &Unit, renewal: u64, diag: &Diagnostics) {
        renew_marker(
            &*self.client,
            &unit.repo,
            unit.claim_id,
            &unit.claimed_as,
            renewal,
            diag,
        );
    }

    fn unit_key(&self, unit: &Unit) -> String {
        claim_key_for(&unit.repo, unit.number, unit.claim_id)
    }

    /// The issue's stable coordinate, `<full-name>#<number>` (ADR-0067): the same
    /// across every claim of the same issue, so an agent session resumes per issue.
    /// Deliberately **not** the [`unit_key`](Self::unit_key), which carries the
    /// per-claim marker id and so changes on every claim.
    fn unit_thread(&self, unit: &Unit) -> String {
        unit_key(&unit.repo, unit.number)
    }

    fn unit_id(&self, unit: &Unit) -> String {
        unit.number.to_string()
    }

    fn unit_env(&self, unit: &Unit) -> BTreeMap<String, String> {
        BTreeMap::from([
            (ENV_REPO.to_string(), unit.repo.full_name()),
            (ENV_ISSUE_NUMBER.to_string(), unit.number.to_string()),
        ])
    }

    fn scratch_layout(&self, unit: &Unit) -> Vec<(PathBuf, String)> {
        vec![
            (
                PathBuf::from(TASK_FILE),
                brief_text(&unit.title, &unit.body, &unit.feedback),
            ),
            (
                PathBuf::from(ISSUE_DIR).join(NUMBER_FILE),
                unit.number.to_string(),
            ),
        ]
    }

    /// Open the mid-run watch over this claimed issue (`crate::watch_issue`): the
    /// live re-read that lets a comment posted *after* the brief was written reach the
    /// agent already working on it. `follow_comments` unset ⇒ `None`, and the spine
    /// then runs no watcher at all.
    ///
    /// The watcher is seeded with the comment ids the claim already read, so the
    /// thread the brief was built from is never re-delivered as though it were new.
    fn watch_unit(
        &self,
        unit: &Unit,
        scratch: &Path,
        memory: ClaimMemory,
    ) -> Option<Box<dyn afkd_forge::watch::UnitWatcher>> {
        Some(Box::new(crate::watch_issue::watcher(
            Arc::clone(&self.client),
            unit.repo.clone(),
            unit.number,
            unit.before_comments.clone(),
            WatchSpec {
                me: unit.claimed_as.clone(),
                scratch,
                memory,
                noun: "this issue",
            },
        )))
    }

    /// The clarification gate's read: a [`PARK_FILE`] marker under the attempt's
    /// scratch root means the agent asked for human input (the `gitea` skill's ask
    /// action wrote it and the workflow gate then `fail`ed to stop the run), so that
    /// fault is reclassified as a **park**, not a failure. The marker is
    /// authoritative; otherwise the engine signal maps to clean or failed.
    fn classify(&self, _unit: &Unit, scratch: &Path, facts: &RunFacts) -> UnitOutcome {
        if scratch.join(PARK_FILE).is_file() {
            return UnitOutcome::Park;
        }
        UnitOutcome::from_facts(facts)
    }

    /// The terminal lifecycle: `on_done` (clean), `on_fail` (exhausted), or the
    /// **park** (a run asked for human input) — then the claim marker's release and,
    /// on the `discuss_with` path, the backstop that keeps afkd the last speaker.
    ///
    /// The verdict (ADR-0059) is whether the moment reached the remote. The park needs
    /// **both** halves: a park whose label swap failed leaves `afkd/claimed` standing,
    /// so the issue is neither parked nor re-pickable.
    fn finish(
        &self,
        unit: &Unit,
        me: &String,
        outcome: UnitOutcome,
        facts: &RunFacts,
        diag: &Diagnostics,
    ) -> bool {
        let delivered = match outcome {
            UnitOutcome::Clean => {
                self.apply(&unit.repo, unit.number, &self.on_done, me, facts, diag)
            }
            UnitOutcome::Failed => {
                self.apply(&unit.repo, unit.number, &self.on_fail, me, facts, diag)
            }
            UnitOutcome::Park => {
                // Park the issue (awaiting-reply label, claim dropped, unassigned),
                // then run any user-configured extras. The trigger owns the awaiting
                // label so the gate holds even with an empty block. Both are evaluated
                // into locals first: the extras must run whether or not the park
                // landed, so the verdict's `&&` never short-circuits the second half.
                let parked = match park_issue(&*self.client, &unit.repo, unit.number, me) {
                    Ok(()) => true,
                    Err(e) => {
                        diag.err(&e);
                        false
                    }
                };
                let extras = self.apply(&unit.repo, unit.number, &self.on_park, me, facts, diag);
                parked && extras
            }
        };
        // The claim is over however it ended, so its marker goes — unconditionally,
        // unlike Trello's success-gated release: a finished unit must leave no marker
        // to out-order the next claim, and the re-pick guard here is the
        // `afkd/claimed` label, not the marker. Best-effort, like every other
        // wind-down step (a leaked marker ages out after `CLAIM_LIFETIME`), so it
        // stays outside the delivery verdict: the lock is the label.
        if let Err(e) = self.client.delete_comment(&unit.repo, unit.claim_id) {
            diag.err(&e);
        }
        // Last, after the terminal lifecycle: a `comment` action there counts as afkd
        // speaking, so a configured on_done/on_fail/on_park comment suppresses the
        // backstop (afkd *is* then the last speaker).
        if self.discuss_with.is_some() {
            self.post_backstop_if_silent(unit, me, outcome, facts, diag);
        }
        delivered
    }
}

/// The tail decision for one candidate issue: whether it fires, and the replies to
/// retain for the brief — computed together so the fire rule and the delivered
/// delta cannot drift apart.
///
/// `gate` `None` is the awaiting-reply re-arm path: today's rule, fire iff a human
/// replied newer than the bot's last word. `Some` is `discuss_with`: the boundary is
/// afkd's own last comment (keyed on **author**, so any comment afkd wrote bounds
/// it), and on **first sight** — afkd never commented — the issue fires
/// unconditionally, because the assignment or the source label *is* the opt-in, even
/// if the only comment so far is from a disallowed author. Once afkd has spoken it
/// fires iff some comment after that boundary is from an allowed, non-self author.
/// The **whole tail** is scanned, not just the newest comment, so a disallowed author
/// commenting after an allowed one cannot mask the still-unanswered allowed one.
fn tail_decision(
    comments: &[IssueComment],
    me: &str,
    gate: Option<&DiscussGate>,
) -> (bool, Vec<FeedbackItem>) {
    let replies = new_reply_comments(comments, me, |login| gate.is_none_or(|g| g.allows(login)));
    let fires = match gate {
        Some(_) => comment_watermark(comments, me).is_none() || !replies.is_empty(),
        None => !replies.is_empty(),
    };
    (fires, replies)
}

/// The backstop comment posted at the end of a silent `discuss_with` turn. It
/// carries no marker: afkd posts it, so it is author=self, which is what the tail
/// boundary and the feedback delta key on — it counts as afkd speaking and is never
/// fed back as a human reply. Each outcome states what happened: a clean turn that
/// added nothing, a park that asked nothing, or a run that did not finish (with the
/// last attempt's fault reason when it carries one).
fn backstop_text(outcome: UnitOutcome, facts: &RunFacts) -> String {
    match outcome {
        UnitOutcome::Clean => "reviewed, nothing to add".to_string(),
        UnitOutcome::Park => "awaiting a human reply".to_string(),
        UnitOutcome::Failed => match &facts.outcome {
            afkd_engine::signal::Signal::Fault(reason) => {
                format!("run did not complete: {reason}")
            }
            _ => "run did not complete".to_string(),
        },
    }
}

/// The brief written to `task.md`: the title, or the title, a blank line, then the
/// body — then, for a re-claimed (unparked) issue, the human replies that unparked
/// it, each attributed. A first claim has no replies and so is byte-identical to
/// the title/body brief. Parallel to the Trello trigger's `task_text`.
fn brief_text(title: &str, body: &str, feedback: &[FeedbackItem]) -> String {
    let mut s = if body.trim().is_empty() {
        title.to_string()
    } else {
        format!("{title}\n\n{body}")
    };
    s.push_str(&render_feedback_section("New comments", feedback));
    s
}

#[cfg(test)]
mod tests {
    //! No network: every test drives the in-memory `MockClient` and a fake clock.
    //!
    //! What is proven here is the **vendor half** — eligibility, the claim, the
    //! `discuss_with` tail gate, the clarification gate's park/backstop, the brief and
    //! the env. The drive around it (attempt counting, the caught panic, the claim
    //! journal, the run-name mint, the cadence) is proven once in `afkd_forge::drive`,
    //! over a scripted `ForgeUnits` double.

    use super::*;
    use crate::client::{Action, MockClient};
    use crate::common::lock;
    use afkd_config::DurationSpec;
    use afkd_engine::context::RunContext;
    use afkd_engine::log::LogSink;
    use afkd_engine::signal::Signal;
    use afkd_engine::step::StepsRunner;
    use afkd_engine::sync::StopToken;
    use afkd_engine::testutil::{FakeClock, RecordingReporter, RecordingSink, ScriptRunner, Tick};
    use afkd_engine::trigger::{DriveOutcome, Trigger};
    use afkd_forge::brief::framed;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tempfile::TempDir;

    // --- Test doubles: the shared ones come from `afkd_engine::testutil`; the two
    // below stay local because each *acts* on the run's directories mid-fire, which
    // the shared (deliberately passive) `ScriptRunner` does not do. ---

    /// A runner that simulates the bundled `gitea` skill's ask action: it writes the
    /// `park` marker into the attempt's scratch dir, then returns cleanly — the
    /// run that asks for human input. Counts its runs so a test can prove a park never
    /// burns the remaining attempts.
    struct MarkerRunner {
        runs: Mutex<u32>,
    }
    impl MarkerRunner {
        fn new() -> Self {
            Self {
                runs: Mutex::new(0),
            }
        }
        fn runs(&self) -> u32 {
            *lock(&self.runs)
        }
    }
    impl StepsRunner for MarkerRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            *lock(&self.runs) += 1;
            // Stand in for the ask action: write the marker into the attempt's scratch
            // dir, which `prepare_scratch` already created — as the real skill does.
            std::fs::write(base.scratch_dir.join(PARK_FILE), b"").unwrap();
            Signal::Proceed
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
        }
    }

    /// A runner that models an ask made **inside an `in_worktree` body**: it writes
    /// the marker into the attempt's scratch dir, destroys the working dir (the
    /// engine's `worktrees.teardown` removing the copy the agent ran in), then faults
    /// as the workflow's `if … { fail }` gate does.
    struct WorktreeRunner;
    impl StepsRunner for WorktreeRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            std::fs::write(base.scratch_dir.join(PARK_FILE), b"").unwrap();
            std::fs::create_dir_all(&base.working_dir).unwrap();
            std::fs::remove_dir_all(&base.working_dir).unwrap();
            Signal::Fault("parked: awaiting a human reply".into())
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
        }
    }

    fn cfg(
        repo: &str,
        max_attempts: u32,
        on_claim: Vec<LifecycleAction>,
        on_done: Vec<LifecycleAction>,
        on_fail: Vec<LifecycleAction>,
    ) -> GiteaConfig {
        GiteaConfig {
            base_url: "https://gitea.example.com".into(),
            repo: repo.into(),
            org: String::new(),
            token: "PAT".into(),
            source_label: "afkd/ready".into(),
            author_me: false,
            max_attempts,
            poll_interval: DurationSpec::Fixed(Duration::from_secs(30)),
            on_claim,
            on_done,
            on_fail,
            on_park: Vec::new(),
            discuss_with: None,
            follow_comments: None,
        }
    }

    /// A trigger over a shared [`MockClient`] whose own diagnostics route into a
    /// capture sink + recorder.
    struct Harness {
        _tmp: TempDir,
        client: Arc<MockClient>,
        /// Installed so the trigger's diagnostic lines stay off the real stderr; the
        /// assertions read them back through `recorder`'s `service_error` events.
        _capture: Arc<RecordingSink>,
        recorder: Arc<RecordingReporter>,
        trigger: GiteaIssueTrigger,
    }
    impl Harness {
        fn new(cfg: GiteaConfig, me: &str) -> Self {
            let tmp = TempDir::new().unwrap();
            let client = Arc::new(MockClient::new(me));
            let capture = RecordingSink::shared();
            let recorder = RecordingReporter::shared();
            let trigger = GiteaIssueTrigger::new(
                Box::new(Arc::clone(&client)),
                &cfg,
                tmp.path().join("work"),
                tmp.path().join("scratch"),
            )
            .with_sink(Arc::clone(&capture) as Arc<dyn LogSink>)
            .with_report(recorder.handle("svc"));
            Self {
                _tmp: tmp,
                client,
                _capture: capture,
                recorder,
                trigger,
            }
        }
        fn events(&self) -> Vec<String> {
            self.recorder.snapshot()
        }
        /// Define the two afkd-managed labels in the repo, as a repository afkd has
        /// already claimed in once has them. The claim path creates them itself, so
        /// this is for the tests that drive `run_unit` **without** polling — a park
        /// there would otherwise be labelling a name the repo never defined (which is
        /// its own test, `a_park_that_cannot_label_is_surfaced`).
        fn defines_the_afkd_labels(&self) {
            self.client.register_label(CLAIMED_LABEL, false);
            self.client.register_label(AWAITING_LABEL, false);
        }
    }

    fn repo() -> Repo {
        Repo {
            owner: "acme".into(),
            name: "widgets".into(),
        }
    }

    /// The claim identity every test drives with (the spine takes it by reference).
    fn me() -> String {
        "me".to_string()
    }

    /// The clock a poll that makes **one** claim attempt needs: one `Elapsed` for
    /// the claim's settle, then interrupted forever.
    ///
    /// The budget is exact. Each claim attempt costs exactly one `Elapsed`, a *lost*
    /// attempt continues the candidate loop (so an earlier loser makes the next
    /// candidate settle too — [`settling_n`]), and an *abandoned* attempt ends the
    /// poll, so no test needs a tick for a candidate after a stop. A missing tick is
    /// loud rather than subtle: the claim abandons and the poll returns `None`.
    fn settling() -> FakeClock {
        settling_n(1)
    }

    /// The second a claim race is staged in, frozen on the mock's post clock so a
    /// rival marker can be placed a known distance either side of our own.
    const T: u64 = 1_700_000_000;

    /// [`settling`] for a poll that makes `k` claim attempts (an earlier candidate
    /// lost the race before the claimed one).
    fn settling_n(k: usize) -> FakeClock {
        FakeClock::interrupting(vec![Tick::Elapsed; k])
    }

    /// The `[afkd-claim]` marker bodies on issue `index`, read through the trait's
    /// own list call — the same thing the claim reads, so no test-only accessor can
    /// disagree with production about what is on the thread.
    fn claim_markers_on(h: &Harness, index: u64) -> Vec<String> {
        h.client
            .list_issue_comments(&repo(), index)
            .expect("read the thread")
            .into_iter()
            .filter(|c| is_claim(&c.body))
            .map(|c| c.body)
            .collect()
    }

    fn unit(number: u64) -> Unit {
        Unit {
            repo: repo(),
            number,
            claim_id: 1,
            title: "T".into(),
            body: "B".into(),
            feedback: Vec::new(),
            before_comments: Vec::new(),
            claimed_as: "afkd-bot".into(),
        }
    }

    // --- Eligibility + the claim ---

    /// The vendor's two constants, which the scripted spine suite cannot speak for:
    /// each trigger names its own vendor word (the scratch diagnostic) and its own
    /// run kind (the ADR-0050 §5 name).
    #[test]
    fn the_units_name_their_vendor_and_kind() {
        assert_eq!(<GiteaIssueUnits as ForgeUnits>::VENDOR, "gitea");
        assert_eq!(<GiteaIssueUnits as ForgeUnits>::RUN_KIND, "issue");
    }

    #[test]
    fn only_open_source_labelled_unclaimed_issues_are_eligible() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        // Eligible.
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        // Already claimed → never re-picked.
        h.client
            .add_issue(2, "Other", "", &["afkd/ready", "afkd/claimed"]);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.number, 1);
        // The claimed issue (2) is never picked even on a second poll.
        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
    }

    #[test]
    fn an_issue_assigned_to_the_bot_is_eligible_without_the_source_label() {
        // The seamless signal: a human assigns the bot's own user (no label), and
        // the issue is up for grabs. Here #1 carries no `afkd/ready` but is
        // assigned to `me`.
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue_assigned(1, "Fix", "do it", &[], &["me"]);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed via assignment");
        assert_eq!(unit.number, 1);
    }

    #[test]
    fn without_a_source_label_an_unassigned_unlabelled_issue_is_not_picked() {
        // Guard against the empty-label trap: `list_issues(.., "")` returns every
        // open issue, so `candidates` must still filter. With no `source_label`,
        // only assignment (or the awaiting marker) makes an issue eligible — a bare
        // open issue is left alone.
        let mut c = cfg("acme/widgets", 1, vec![], vec![], vec![]);
        c.source_label = String::new();
        let h = Harness::new(c, "me");
        // Neither assigned nor labelled → ignored.
        h.client.add_issue(1, "Bare", "not mine", &[]);
        // Assigned to the bot → the one that gets claimed.
        h.client
            .add_issue_assigned(2, "Mine", "do it", &[], &["me"]);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed the assigned one");
        assert_eq!(unit.number, 2);
    }

    #[test]
    fn claim_runs_on_claim_assign_and_label() {
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![
                    LifecycleAction::AssignMe,
                    LifecycleAction::LabelAdd("afkd/claimed".into()),
                ],
                vec![],
                vec![],
            ),
            "me",
        );
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);

        h.trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        // `on_claim` assigned us and added the claimed label (recorded actions).
        assert!(h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::Assign { assignees, .. } if assignees == &vec!["me".to_string()])));
        assert!(h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::Label { name, .. } if name == "afkd/claimed")));
    }

    /// The claim never removes a human's assignee. An issue a human already
    /// assigned to themselves, claimed with `on_claim { assign_me }`, ends up
    /// carrying **both** of them: the old replace-set write evicted `alice`.
    #[test]
    fn claiming_an_issue_a_human_is_assigned_to_keeps_them_assigned() {
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![LifecycleAction::AssignMe],
                vec![],
                vec![],
            ),
            "me",
        );
        h.client
            .add_issue_assigned(1, "Fix", "do it", &["afkd/ready"], &["alice"]);

        h.trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");

        assert_eq!(
            h.client.assignees_of(1),
            vec!["alice".to_string(), "me".to_string()]
        );
    }

    /// The claim's status half is the trigger's own: a won claim adds
    /// `afkd/claimed` (the re-pick gate) even when no `on_claim` block spells it —
    /// the gate cannot be disarmed by a config that names a different label.
    #[test]
    fn a_won_claim_labels_the_issue_even_with_an_empty_on_claim() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);

        h.trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert!(h.client.has_label(1, "afkd/claimed"));
    }

    // --- The claim label the re-pick gate rests on ---

    /// The claim markers this run posted, in order — the count that tells "claimed
    /// once" from "claimed once per poll".
    fn claims_posted(h: &Harness) -> Vec<String> {
        h.client
            .actions()
            .into_iter()
            .filter_map(|a| match a {
                Action::Comment { body, .. } if is_claim(&body) => Some(body),
                _ => None,
            })
            .collect()
    }

    /// A repository that never defined `afkd/claimed`. Gitea drops a label name it does
    /// not know and answers success anyway, so a gate that is only added never lands:
    /// a finished run would leave the issue open and still eligible, and every later
    /// poll would claim it again and open one more pull request.
    ///
    /// The repo here holds exactly the label set the docs led that user to: their
    /// own `afkd/inprogress` and the documented `afkd/awaiting-reply` — no
    /// `afkd/claimed`. The trigger creates it (non-exclusive), the issue is claimed
    /// **once**, and the second poll finds nothing.
    #[test]
    fn an_undefined_claim_label_is_created_and_the_issue_claimed_once() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.register_label("afkd/inprogress", false);
        h.client.register_label(AWAITING_LABEL, false);
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.number, 1);
        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &unit,
            &me(),
        );

        // The gate is on the issue, and the label the trigger minted for it is a
        // plain one — an exclusive one would be stripped by the next label add.
        assert!(h.client.has_label(1, CLAIMED_LABEL), "the gate landed");
        assert_eq!(
            h.client
                .list_labels(&repo())
                .unwrap()
                .into_iter()
                .find(|l| l.name == CLAIMED_LABEL)
                .map(|l| l.exclusive),
            Some(false),
            "the created gate label is non-exclusive"
        );
        // The second poll is the whole point: the issue is still open and still
        // assigned, and it is not claimed again.
        assert!(
            h.trigger
                .poll(&me(), &settling(), &StopToken::new())
                .expect("no fatal claim verdict")
                .is_none(),
            "the labelled issue is not re-picked"
        );
        assert_eq!(
            claims_posted(&h),
            vec![afkd_forge::claim::claim_text("me")],
            "one claim, not one per poll"
        );
    }

    /// Their
    /// `on_claim { label_add "afkd/inprogress" }` names an **exclusive** label in
    /// the `afkd` scope, which strips every other exclusive label in that scope off
    /// the issue. The gate afkd created is not exclusive, so it survives — while the
    /// exclusive `afkd/triage` sitting beside it does not, which is what makes this
    /// assertion mean something.
    #[test]
    fn the_claim_label_survives_an_exclusive_on_claim_label() {
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![LifecycleAction::LabelAdd("afkd/inprogress".into())],
                vec![],
                vec![],
            ),
            "me",
        );
        h.client.register_label("afkd/inprogress", true);
        h.client.register_label("afkd/triage", true);
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        h.client.add_label(&repo(), 1, "afkd/triage").unwrap();

        h.trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");

        assert!(h.client.has_label(1, "afkd/inprogress"), "on_claim ran");
        assert!(
            !h.client.has_label(1, "afkd/triage"),
            "the exclusive add really does strip its scope siblings"
        );
        assert!(
            h.client.has_label(1, CLAIMED_LABEL),
            "…and the non-exclusive gate is not one of them"
        );
    }

    /// An `afkd/claimed` that already exists as an **exclusive** label cannot hold the
    /// gate (the next add in its scope would take it off again), and it is not afkd's
    /// to redefine. The poll refuses with a sentence naming the repo, the label and the
    /// exclusivity — and refuses *before* the claim, so nothing is posted, nothing is
    /// labelled, and no run starts.
    #[test]
    fn an_exclusive_claim_label_is_refused_and_starts_no_run() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.register_label(CLAIMED_LABEL, true);
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);

        let Err(reason) = h.trigger.poll(&me(), &settling(), &StopToken::new()) else {
            panic!("an exclusive claim label must refuse the poll");
        };
        for needle in ["acme/widgets", CLAIMED_LABEL, "exclusive"] {
            assert!(reason.contains(needle), "{needle:?} missing from: {reason}");
        }
        assert!(
            h.client.actions().is_empty(),
            "the refusal precedes the claim: {:?}",
            h.client.actions()
        );
        assert!(claim_markers_on(&h, 1).is_empty());
    }

    /// The two halves of the split, at the service boundary. The same stage
    /// fails twice: a **definite** 403 on the label create fails the service with a
    /// reason naming repo and label, while a **transient** transport blip on the very
    /// same call is the swallowed, retried poll error it has always been.
    #[test]
    fn a_definite_label_failure_crashes_the_service_but_a_transient_one_does_not() {
        // (a) definite: the forge answered, and the answer will not change on the
        // next beat.
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        h.client.refuse("create label", 403);

        let outcome = h.trigger.drive(
            &ScriptRunner::new([]),
            &FakeClock::interrupting([Tick::Elapsed]),
            &StopToken::new(),
        );
        let DriveOutcome::Faulted(reason) = outcome else {
            panic!("a refused label create must fail the service, got {outcome:?}");
        };
        for needle in ["acme/widgets", CLAIMED_LABEL, "403"] {
            assert!(reason.contains(needle), "{needle:?} missing from: {reason}");
        }
        assert!(
            h.client.actions().is_empty(),
            "the crash claimed nothing: {:?}",
            h.client.actions()
        );

        // (b) transient: a blip on the same call keeps the service alive, reported.
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        h.client.fail("create label");

        assert_eq!(
            h.trigger.drive(
                &ScriptRunner::new([]),
                &FakeClock::interrupting([Tick::Elapsed]),
                &StopToken::new(),
            ),
            DriveOutcome::Drained,
            "a transport failure is not a crash"
        );
        assert!(h
            .events()
            .iter()
            .any(|e| e.starts_with("service_error:svc:")));
    }

    /// The definite case that strikes **after** the claim is won: the repo
    /// defines the label, the marker is posted and the race won, and only then does
    /// the forge refuse the write. The service still fails (an unlabelled issue would
    /// be claimed again on every poll), and the claim marker is released on the way
    /// out — a crash must not leave one blocking the retry a human's fix enables for
    /// a whole claim lifetime.
    #[test]
    fn a_definite_claim_label_refusal_crashes_and_releases_the_marker() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.defines_the_afkd_labels();
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        h.client.refuse("add label", 403);

        let outcome = h.trigger.drive(
            &ScriptRunner::new([]),
            // One tick to arm the poll, one for the claim's settle: the fault lands
            // after the claim is won.
            &FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]),
            &StopToken::new(),
        );
        let DriveOutcome::Faulted(reason) = outcome else {
            panic!("a refused claim label must fail the service, got {outcome:?}");
        };
        for needle in ["acme/widgets#1", CLAIMED_LABEL, "403"] {
            assert!(reason.contains(needle), "{needle:?} missing from: {reason}");
        }
        assert!(
            claim_markers_on(&h, 1).is_empty(),
            "the fatal verdict released its marker: {:?}",
            claim_markers_on(&h, 1)
        );
    }

    /// A user's `label_add` for a name Gitea would drop is an **error**, not a
    /// success, and per `apply_actions` it abandons the rest of that moment: the
    /// `assign_me` behind it never runs, and the failure is reported. The claim
    /// itself stands (a lifecycle failure never rolls it back), gate and all.
    #[test]
    fn a_label_add_gitea_would_drop_is_an_error_and_abandons_the_moment() {
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![
                    LifecycleAction::LabelAdd("afkd/working".into()),
                    LifecycleAction::AssignMe,
                ],
                vec![],
                vec![],
            ),
            "me",
        );
        // `afkd/working` is what the docs' own example spells — and this repository
        // never created it.
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("a user's lifecycle failure does not undo the claim");
        assert_eq!(unit.number, 1);
        assert!(!h.client.has_label(1, "afkd/working"), "nothing landed");
        assert!(
            h.client.assignees_of(1).is_empty(),
            "the action after the failing one was abandoned"
        );
        assert!(
            h.events()
                .iter()
                .any(|e| e.starts_with("service_error:svc:") && e.contains("afkd/working")),
            "the drop was surfaced by name: {:?}",
            h.events()
        );
        assert!(
            h.client.has_label(1, CLAIMED_LABEL),
            "the gate still landed"
        );
    }

    /// A park that cannot place `afkd/awaiting-reply` is **surfaced**, not silently
    /// parked. The re-arm gate reads that label, so an issue that quietly lost it would
    /// sit unclaimed forever with nobody the wiser; here the label is absent, the claim
    /// is not dropped, and the failure names the label.
    #[test]
    fn a_park_that_cannot_label_is_surfaced() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        // The claim gate is defined; the awaiting label deliberately is not (a human
        // deleted it after the claim, say).
        h.client.register_label(CLAIMED_LABEL, false);
        h.client
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);

        h.trigger
            .run_unit(&MarkerRunner::new(), &StopToken::new(), &unit(1), &me());

        assert!(
            !h.client.has_label(1, AWAITING_LABEL),
            "the label really did not land"
        );
        assert!(
            h.client.has_label(1, CLAIMED_LABEL),
            "and the park stopped at the first failure rather than half-applying"
        );
        assert!(
            h.events()
                .iter()
                .any(|e| e.starts_with("service_error:svc:") && e.contains(AWAITING_LABEL)),
            "the failed park was reported by name: {:?}",
            h.events()
        );
    }

    #[test]
    fn lost_claim_race_releases_the_marker_and_skips() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        // A rival's marker lands between our post and our re-read, one second ahead
        // of ours in the order and well inside the claim lifetime.
        h.client.set_clock(T);
        h.client.rival_claims_next("rival", 42, T - 1);

        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
        // The status label was never applied, and our marker went with the loss.
        assert!(!h.client.has_label(1, "afkd/claimed"));
        assert_eq!(
            claim_markers_on(&h, 1),
            vec![afkd_forge::claim::claim_text("rival")],
            "only the winner's marker is left"
        );
    }

    // Two fires must never work one issue and each open a pull request. A human may
    // take `afkd/claimed` off mid-run, and a marker nobody renews reads as stale once
    // it is older than `CLAIM_LIFETIME`, so a second fire would win a unit somebody is
    // actively working. The marker is renewed for the life of the run, so the second
    // fire loses the race instead.

    #[test]
    fn a_renewed_rival_marker_loses_us_the_claim_with_no_label() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        // The issue: open, source-labelled, and with **no**
        // `afkd/claimed` — a human took it off — so it is fully eligible.
        h.client
            .add_issue(1048, "Fix", "the retry storm", &["afkd/ready"]);
        // The holder's marker: posted eleven hours ago, renewed a minute ago.
        h.client.add_comment_edited(
            1048,
            42,
            "workerbot",
            &afkd_forge::claim::claim_renewal_text("workerbot", 132),
            T - 40_000,
            T - 60,
        );
        h.client.set_clock(T);

        let issue = h
            .client
            .list_issues(&repo(), "open", "")
            .expect("read the issues")
            .into_iter()
            .find(|i| i.number == 1048)
            .expect("the seeded issue");
        assert!(
            h.trigger.units().eligible(&issue),
            "the label gate is open — that is the whole premise"
        );

        assert!(
            h.trigger
                .poll(&me(), &settling(), &StopToken::new())
                .expect("no fatal claim verdict")
                .is_none(),
            "we claimed an issue a live run is holding"
        );

        // The holder's marker is the only one left: ours was posted and taken back.
        assert_eq!(
            claim_markers_on(&h, 1048),
            vec![afkd_forge::claim::claim_renewal_text("workerbot", 132)],
            "only the holder's marker is left"
        );
        assert!(
            !h.client.has_label(1048, CLAIMED_LABEL),
            "nothing was claimed"
        );
        let posted: Vec<u64> = h
            .client
            .actions()
            .into_iter()
            .filter_map(|a| match a {
                Action::Comment { .. } => Some(0),
                Action::DeleteComment { id } => Some(id),
                _ => None,
            })
            .collect();
        assert_eq!(
            posted.len(),
            2,
            "exactly one marker posted and one deleted: {:?}",
            h.client.actions()
        );
        assert_eq!(posted[0], 0, "the post came first");
        assert!(posted[1] >= 1_000_000, "the delete named our own marker");
    }

    /// The renewal itself, over the real `renew_marker`: the claim comment is edited
    /// **in place** — same id, a body that still reads as a claim — and the forge's
    /// `updated_at` moves with it, which is the whole liveness signal.
    #[test]
    fn renewing_a_claim_edits_the_marker_in_place() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        h.client.add_comment_body(
            1,
            7,
            "afkd-bot",
            &afkd_forge::claim::claim_text("afkd-bot"),
            100,
        );
        let mut unit = unit(1);
        unit.claim_id = 7;

        h.trigger.units().renew_claim(&unit, 3, &Diagnostics::new());

        let renewed = afkd_forge::claim::claim_renewal_text("afkd-bot", 3);
        assert_eq!(
            h.client.actions(),
            vec![Action::EditComment {
                id: 7,
                body: renewed.clone(),
            }],
            "the marker was not edited by its own id"
        );
        let thread = h
            .client
            .list_issue_comments(&repo(), 1)
            .expect("read the thread");
        assert_eq!(thread.len(), 1, "a renewal minted a second comment");
        assert_eq!(thread[0].id, 7, "the comment id moved");
        assert_eq!(thread[0].body, renewed);
        assert!(is_claim(&thread[0].body), "a renewal stopped being a claim");
        assert!(
            thread[0].updated_at > thread[0].created_at,
            "the liveness half did not move"
        );
    }

    /// A renewal the forge refuses is one diagnostic line and nothing else: the hook
    /// returns normally, the marker is untouched, and no fire ever learns of it.
    #[test]
    fn a_failing_renewal_raises_one_diagnostic_and_nothing_else() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        let claim = afkd_forge::claim::claim_text("afkd-bot");
        h.client.add_comment_body(1, 7, "afkd-bot", &claim, 100);
        h.client.fail("edit comment");
        let capture = RecordingSink::shared();
        let mut diag = Diagnostics::new();
        diag.set_sink(Arc::clone(&capture) as Arc<dyn LogSink>);
        let mut unit = unit(1);
        unit.claim_id = 7;

        h.trigger.units().renew_claim(&unit, 1, &diag);

        let lines = capture.texts();
        assert_eq!(lines.len(), 1, "not exactly one diagnostic: {lines:?}");
        assert!(
            lines[0].contains("edit comment"),
            "the diagnostic does not name the stage: {lines:?}"
        );
        let thread = h
            .client
            .list_issue_comments(&repo(), 1)
            .expect("read the thread");
        assert_eq!(thread[0].body, claim, "a failed renewal changed the marker");
    }

    /// The `Lost` arm continues the candidate loop rather than ending the poll: the
    /// rival takes the first issue, so the *second* eligible one is claimed — and
    /// the first is left with neither our marker nor the claimed label.
    #[test]
    fn a_lost_claim_moves_on_to_the_next_candidate() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        h.client.add_issue(2, "Other", "do that", &["afkd/ready"]);
        // Armed for the next comment read, which is issue #1's claim re-read.
        h.client.set_clock(T);
        h.client.rival_claims_next("rival", 42, T - 1);

        let unit = h
            .trigger
            .poll(&me(), &settling_n(2), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("the second issue is claimed");
        assert_eq!(unit.number, 2);
        assert_eq!(
            claim_markers_on(&h, 1),
            vec![afkd_forge::claim::claim_text("rival")],
            "issue #1 keeps only the rival's marker"
        );
        assert!(!h.client.has_label(1, "afkd/claimed"), "#1 was left alone");
        assert!(h.client.has_label(2, "afkd/claimed"));
    }

    /// Two eligible issues, an all-interrupting clock: exactly one marker is
    /// posted and immediately taken back, so a drain cannot spray a marker across
    /// every issue of every repo.
    ///
    /// This is the test a two-valued claim fails: collapsing `Abandoned` into `Lost`
    /// would post-and-delete on issue #2 as well.
    #[test]
    fn a_stop_during_the_settle_claims_nothing_further() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        h.client.add_issue(2, "Other", "do that", &["afkd/ready"]);

        assert!(h
            .trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());

        let posted: Vec<u64> = h
            .client
            .actions()
            .iter()
            .filter_map(|a| match a {
                Action::Comment { index, .. } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(
            posted,
            vec![1],
            "only the first candidate was ever posted to: {:?}",
            h.client.actions()
        );
        assert_eq!(
            h.client
                .actions()
                .iter()
                .filter(|a| matches!(a, Action::DeleteComment { .. }))
                .count(),
            1,
            "and its marker was taken back"
        );
        assert!(claim_markers_on(&h, 1).is_empty());
        assert!(claim_markers_on(&h, 2).is_empty());
    }

    /// The journal key carries the claim, the session thread does not: two successive
    /// claims of the same issue give two different `unit_key`s (each naming its own
    /// marker) and one identical `unit_thread`, so an ADR-0067 agent session resumes
    /// per issue rather than restarting on every claim.
    #[test]
    fn the_journal_key_carries_the_claim_but_the_thread_does_not() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(7, "Fix", "do it", &["afkd/ready"]);

        let first = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        // Wind the claim down as a finished run does, so the issue is claimable
        // again (the marker released, the status label dropped).
        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &first,
            &me(),
        );
        let claimed = h
            .client
            .list_labels(&repo())
            .unwrap()
            .into_iter()
            .find(|l| l.name == CLAIMED_LABEL)
            .expect("the claim created its status label");
        h.client
            .remove_label(&repo(), 7, &claimed.id.to_string())
            .unwrap();
        let second = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("re-claimed");

        let units = h.trigger.units();
        let (key_a, key_b) = (units.unit_key(&first), units.unit_key(&second));
        assert_ne!(key_a, key_b, "a fresh claim is a fresh journal key");
        assert_eq!(
            units.unit_thread(&first),
            units.unit_thread(&second),
            "the session thread is the issue, not the claim"
        );
        assert_eq!(units.unit_thread(&first), "acme/widgets#7");
        // Each key round-trips to the coordinate + the marker the reaper deletes.
        for (key, unit) in [(&key_a, &first), (&key_b, &second)] {
            assert_eq!(
                afkd_forge::claim::split_claim_key(key),
                Some(("acme/widgets", 7, unit.claim_id))
            );
        }
    }

    /// A finished unit leaves no marker: the run-end release runs whatever the terminal
    /// moment did, so the next claim of this issue is not out-ordered by a marker
    /// nobody is acting on.
    #[test]
    fn a_finished_unit_leaves_no_claim_marker() {
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![],
                vec![LifecycleAction::Close],
                vec![],
            ),
            "me",
        );
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(claim_markers_on(&h, 1).len(), 1, "the claim is held");

        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &unit,
            &me(),
        );
        assert!(
            claim_markers_on(&h, 1).is_empty(),
            "the finished run released its marker: {:?}",
            claim_markers_on(&h, 1)
        );
    }

    #[test]
    fn org_wide_lists_repos_and_claims_the_eligible_issue() {
        let mut config = cfg("", 1, vec![], vec![], vec![]);
        config.org = "acme".into();
        let h = Harness::new(config, "me");
        h.client.set_org_repos(
            "acme",
            &[
                Repo {
                    owner: "acme".into(),
                    name: "widgets".into(),
                },
                Repo {
                    owner: "acme".into(),
                    name: "gadgets".into(),
                },
            ],
        );
        h.client.add_issue(5, "Fix", "do it", &["afkd/ready"]);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.number, 5);
        // The unit is keyed under the first org repo it was found in.
        assert_eq!(unit.repo.name, "widgets");
    }

    // --- Lifecycle on terminal outcomes (run_unit) ---

    #[test]
    fn clean_run_applies_on_done_close() {
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![],
                vec![LifecycleAction::Close],
                vec![],
            ),
            "me",
        );
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        let runner = ScriptRunner::new([Signal::Proceed]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), &me());

        assert!(h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::State { state, .. } if state == "closed")));
    }

    #[test]
    fn failed_run_applies_on_fail_label_remove_by_id_and_unassign() {
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![],
                vec![],
                vec![
                    LifecycleAction::LabelRemove("afkd/claimed".into()),
                    LifecycleAction::Unassign,
                ],
            ),
            "me",
        );
        h.client
            .add_issue_assigned(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"], &["me"]);
        let runner = ScriptRunner::new([Signal::Fault("boom".into())]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), &me());

        // on_fail removed the claimed label BY ID (not the all-clearing path) and
        // released afkd's own assignment (here the only one, so the set empties).
        assert!(h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::Unlabel { .. })));
        assert!(h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::Assign { assignees, .. } if assignees.is_empty())));
        assert!(!h.client.has_label(1, "afkd/claimed"));
    }

    // --- The clarification gate (the `park` marker → park → re-arm on reply) ---

    #[test]
    fn a_park_marker_parks_the_issue_without_burning_attempts() {
        // max_attempts = 3, on_done would close — neither should happen on a park.
        let h = Harness::new(
            cfg(
                "acme/widgets",
                3,
                vec![],
                vec![LifecycleAction::Close],
                vec![],
            ),
            "me",
        );
        h.defines_the_afkd_labels();
        h.client
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);
        h.client
            .patch_assignees(&repo(), 1, &["me".into()])
            .unwrap();
        let runner = MarkerRunner::new();

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), &me());

        // Parked: awaiting added, claim dropped, unassigned — and NOT closed.
        assert!(h.client.has_label(1, "afkd/awaiting-reply"));
        assert!(!h.client.has_label(1, "afkd/claimed"));
        assert!(h.client.assignees_of(1).is_empty());
        assert!(!h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::State { state, .. } if state == "closed")));
        // The park is terminal like a clean run: it ran once, not three times.
        assert_eq!(runner.runs(), 1);
    }

    #[test]
    fn on_park_extras_run_after_the_park() {
        let mut config = cfg("acme/widgets", 1, vec![], vec![], vec![]);
        config.on_park = vec![LifecycleAction::LabelAdd("needs-triage".into())];
        let h = Harness::new(config, "me");
        h.defines_the_afkd_labels();
        // The user's own extra is a label the repository defines — an undefined one
        // is an error now, which is `a_label_add_gitea_would_drop_is_an_error`.
        h.client.register_label("needs-triage", false);
        h.client
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);
        let runner = MarkerRunner::new();

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), &me());

        // The trigger-managed awaiting label AND the user's extra both landed.
        assert!(h.client.has_label(1, "afkd/awaiting-reply"));
        assert!(h.client.has_label(1, "needs-triage"));
    }

    #[test]
    fn a_park_delivers_only_when_both_halves_land() {
        // The delivery verdict (ADR-0059) for the one terminal arm with real
        // composition. A park is two writes — the trigger-managed label swap that the
        // re-arm gate reads, and the user's `on_park` extras — and the claim is
        // finished only if BOTH reached the forge: a park whose label swap failed
        // leaves `afkd/claimed` standing, so the issue is neither parked nor re-picked.
        //
        // The two halves also have to be *evaluated* independently. A naive
        // `park_issue(…).is_ok() && self.apply(…)` short-circuits, silently dropping
        // the user's extras whenever the park failed; the third leg pins that they run
        // anyway.
        let park_harness = || {
            let mut config = cfg("acme/widgets", 1, vec![], vec![], vec![]);
            config.on_park = vec![LifecycleAction::Comment(
                "parked — 看起来 the token expiry needs a human call 🙏\n\n\
                 which of the two backoffs should it take?"
                    .into(),
            )];
            let h = Harness::new(config, "me");
            h.defines_the_afkd_labels();
            h.client
                .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);
            h
        };
        // A `Diagnostics` of our own, so the swallowed errors stay off the real stderr.
        let diag = || {
            let mut diag = Diagnostics::new();
            diag.set_sink(RecordingSink::shared() as Arc<dyn LogSink>);
            diag
        };
        let park = |h: &Harness| {
            h.trigger.units().finish(
                &unit(1),
                &me(),
                UnitOutcome::Park,
                &RunFacts::none(),
                &diag(),
            )
        };
        let commented = |h: &Harness| {
            h.client
                .list_issue_comments(&repo(), 1)
                .expect("read the thread")
                .iter()
                .any(|c| c.body.contains("which of the two backoffs"))
        };

        // Both halves land ⇒ delivered.
        let clean = park_harness();
        assert!(park(&clean), "a whole park is delivered");
        assert!(clean.client.has_label(1, AWAITING_LABEL));
        assert!(commented(&clean));

        // The extras cannot post ⇒ undelivered, even though the park itself landed.
        let no_extras = park_harness();
        no_extras.client.fail("post comment");
        assert!(!park(&no_extras), "a half-applied park is not delivered");
        assert!(no_extras.client.has_label(1, AWAITING_LABEL));

        // The park's own first call fails ⇒ undelivered, `afkd/claimed` still
        // standing — AND the extras still ran, which is the short-circuit trap.
        let no_park = park_harness();
        no_park.client.fail("add label");
        assert!(!park(&no_park), "an unparked issue is not delivered");
        assert!(!no_park.client.has_label(1, AWAITING_LABEL));
        assert!(
            no_park.client.has_label(1, CLAIMED_LABEL),
            "the failed swap left the re-pick guard on the issue",
        );
        assert!(
            commented(&no_park),
            "the extras must not be short-circuited away by the failed park",
        );
    }

    #[test]
    fn a_worktree_teardown_does_not_lose_the_park_marker() {
        // Regression: the ask ran inside an `in_worktree` body, so the working dir it
        // saw was a copy the engine tore down before the trigger read the disposition.
        // The marker lives in scratch, which is outside the copy — so the fault the
        // gate raised is still reclassified into a park. Before the fix the trigger
        // probed the (now-deleted) working dir and ran `on_fail` instead.
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![],
                vec![LifecycleAction::Close],
                vec![],
            ),
            "me",
        );
        h.defines_the_afkd_labels();
        h.client
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);
        h.client
            .patch_assignees(&repo(), 1, &["me".into()])
            .unwrap();

        h.trigger
            .run_unit(&WorktreeRunner, &StopToken::new(), &unit(1), &me());

        assert!(h.client.has_label(1, "afkd/awaiting-reply"));
        assert!(!h.client.has_label(1, "afkd/claimed"));
        assert!(h.client.assignees_of(1).is_empty());
        assert!(!h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::State { state, .. } if state == "closed")));
    }

    #[test]
    fn a_second_run_of_the_same_issue_does_not_reuse_the_first_parks_marker() {
        // Regression: the marker used to live at a path shared by every run of the
        // service, and nothing ever removed it. A parked issue that a human answered
        // then parked again on the very next run — having done the work — so `on_done`
        // was never reached. Scratch is minted per attempt, so the second run cannot
        // see the first's marker. Both runs share this trigger's working dir.
        let h = Harness::new(
            cfg(
                "acme/widgets",
                3,
                vec![],
                vec![LifecycleAction::Close],
                vec![],
            ),
            "me",
        );
        h.defines_the_afkd_labels();
        h.client
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);

        // The run that asks: parked, not closed.
        h.trigger
            .run_unit(&MarkerRunner::new(), &StopToken::new(), &unit(1), &me());
        assert!(h.client.has_label(1, "afkd/awaiting-reply"));
        assert!(!h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::State { state, .. } if state == "closed")));

        // The re-armed run, which asks nothing: clean, so `on_done` closes the issue.
        let runner = ScriptRunner::new([Signal::Proceed]);
        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), &me());
        assert_eq!(runner.seen().len(), 1, "the clean run took one attempt");
        assert!(h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::State { state, .. } if state == "closed")));
    }

    #[test]
    fn a_park_does_not_leak_into_a_later_issues_run() {
        // The sibling of the above across issues: issue #1 parks, then issue #2 runs
        // cleanly on the same service. #2 must be closed, not parked by #1's marker.
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![],
                vec![LifecycleAction::Close],
                vec![],
            ),
            "me",
        );
        h.defines_the_afkd_labels();
        h.client
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);
        h.client
            .add_issue(2, "Other", "do that", &["afkd/ready", "afkd/claimed"]);

        h.trigger
            .run_unit(&MarkerRunner::new(), &StopToken::new(), &unit(1), &me());
        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &unit(2),
            &me(),
        );

        assert!(h.client.has_label(1, "afkd/awaiting-reply"), "#1 parked");
        assert!(
            !h.client.has_label(2, "afkd/awaiting-reply"),
            "#2 was not parked by #1's marker"
        );
        assert!(
            h.client.actions().iter().any(
                |a| matches!(a, Action::State { index, state } if *index == 2 && state == "closed")
            ),
            "#2 reached on_done and was closed"
        );
    }

    #[test]
    fn a_parked_issue_is_reclaimed_only_after_a_human_replies() {
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![
                    LifecycleAction::AssignMe,
                    LifecycleAction::LabelAdd("afkd/claimed".into()),
                ],
                vec![],
                vec![],
            ),
            "me",
        );
        // A parked issue: source + awaiting labels; the bot's question is the last word.
        h.client
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/awaiting-reply"]);
        h.client.add_comment(1, 10, "me", 100);

        // No human reply yet → skipped.
        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());

        // A human replies after the question → re-claimable.
        h.client.add_comment(1, 11, "human", 200);
        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("re-claimed");
        assert_eq!(unit.number, 1);
        // The awaiting marker is cleared on re-claim and the claim re-applied.
        assert!(!h.client.has_label(1, "afkd/awaiting-reply"));
        assert!(h.client.has_label(1, "afkd/claimed"));
        // The reply that unparked it survives the claim: who answered, and what
        // they said — the bool this gate used to be delivered neither.
        assert_eq!(
            unit.feedback,
            vec![FeedbackItem {
                author: "human".into(),
                body: "comment 11".into(),
            }]
        );
    }

    /// The park's round trip end to end: a parked issue, two humans answering with real
    /// prose (multi-line, non-ASCII, a code block), re-claimed and re-briefed. The
    /// regenerated `task.md` carries the standing title/body *and* a `## New
    /// comments` section naming each replier — the answer to the parked question,
    /// not a re-derivation of it.
    #[test]
    fn an_unparked_issues_brief_carries_the_replies_and_their_authors() {
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![LifecycleAction::LabelAdd("afkd/claimed".into())],
                vec![],
                vec![],
            ),
            "me",
        );
        h.client.add_issue(
            1,
            "Retry storm on token expiry",
            "The client retries forever once the token expires.",
            &["afkd/ready", "afkd/awaiting-reply"],
        );
        // The bot's parking question is the last word until the humans answer.
        h.client
            .add_comment_body(1, 10, "me", "Which backoff should I use?", 100);
        h.client.add_comment_body(
            1,
            12,
            "bob",
            "…and cap it at 30s.\n\n    max_backoff = 30\n",
            300,
        );
        h.client.add_comment_body(
            1,
            11,
            "álvaro",
            "Exponential, please — see §4 of the RFC 🙏",
            200,
        );

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("re-claimed");
        let runner = ScriptRunner::new([Signal::Proceed]);
        h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &unit,
            1,
            &ClaimMemory::default(),
        );

        let brief = std::fs::read_to_string(runner.seen()[0].scratch_dir.join(TASK_FILE)).unwrap();
        assert_eq!(
            brief,
            framed(
                "gitea",
                "issue",
                &unit_key(&unit.repo, unit.number),
                "Retry storm on token expiry\n\n\
                 The client retries forever once the token expires.\n\n## New comments\n\
                 \n**álvaro:** Exponential, please — see §4 of the RFC 🙏\n\
                 \n**bob:** …and cap it at 30s.\n\n    max_backoff = 30\n"
            )
        );
        // The bot's own parking question is not fed back to it as new input.
        assert!(!brief.contains("Which backoff should I use?"), "{brief}");
    }

    /// The other half: a **first** claim reads no comments at all, so its brief is
    /// byte-identical to the pre-attribution title/body shape — no empty heading.
    #[test]
    fn a_first_claims_brief_gains_no_comments_section() {
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![LifecycleAction::LabelAdd("afkd/claimed".into())],
                vec![],
                vec![],
            ),
            "me",
        );
        h.client
            .add_issue(1, "Fix the flag", "It is spelled wrong.", &["afkd/ready"]);
        // A human comment exists, but a non-parked issue never reads them.
        h.client.add_comment_body(1, 10, "alice", "bump", 100);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert!(unit.feedback.is_empty());
        let runner = ScriptRunner::new([Signal::Proceed]);
        h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &unit,
            1,
            &ClaimMemory::default(),
        );

        let brief = std::fs::read_to_string(runner.seen()[0].scratch_dir.join(TASK_FILE)).unwrap();
        assert_eq!(
            brief,
            framed(
                "gitea",
                "issue",
                &unit_key(&unit.repo, unit.number),
                "Fix the flag\n\nIt is spelled wrong."
            )
        );
    }

    #[test]
    fn a_parked_issue_is_found_for_rearm_without_the_source_label() {
        // Regression: a parked issue that lost the source label (dropped on claim, or
        // by a human) is still discovered via `afkd/awaiting-reply` and re-claimed
        // once a human replies. Before the fix it was invisible to the poll (the
        // trigger only listed source-labelled issues) and re-arm never fired.
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![LifecycleAction::LabelAdd("afkd/claimed".into())],
                vec![],
                vec![],
            ),
            "me",
        );
        // ONLY the awaiting label — no `afkd/ready`.
        h.client
            .add_issue(1, "Fix", "do it", &["afkd/awaiting-reply"]);
        h.client.add_comment(1, 10, "me", 100); // the bot's question

        // Bot's question is the last word → still skipped.
        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());

        // Human replies → found via the awaiting-reply query and re-claimed.
        h.client.add_comment(1, 11, "human", 200);
        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("re-claimed without source label");
        assert_eq!(unit.number, 1);
        assert!(!h.client.has_label(1, "afkd/awaiting-reply"));
    }

    // --- The `discuss_with` tail gate (the grooming loop) ---

    /// The base config with the tail gate set, and the claim's own label add as
    /// `on_claim` so a claim is visible in the recorded actions.
    fn discuss_cfg(dw: DiscussWith) -> GiteaConfig {
        GiteaConfig {
            discuss_with: Some(dw),
            ..cfg("acme/widgets", 1, vec![], vec![], vec![])
        }
    }

    /// A real reply: multi-line, non-ASCII, and carrying an indented code block —
    /// what the retained delta actually renders into the brief.
    const REPLY: &str = "Exponential, please — see §4 of the RFC 🙏\n\n    max_backoff = 30\n";

    /// The bot's own last word, the tail boundary every re-fire is measured from.
    const ASKED: &str = "Which backoff should I use?";

    #[test]
    fn discuss_with_fires_on_first_sight() {
        // afkd has never commented, so assignment IS the opt-in: the issue fires
        // unconditionally — with no comments at all…
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        h.client.add_issue_assigned(
            1,
            "Retry storm on token expiry",
            "It retries forever.",
            &[],
            &["me"],
        );
        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("first sight fires");
        assert_eq!(unit.number, 1);
        assert!(unit.feedback.is_empty(), "no comments, no delta");

        // …and even when the only comment so far is from an author the allow-list
        // does not accept (the allow-list gates re-firing, not first sight).
        let h = Harness::new(discuss_cfg(DiscussWith::Logins(vec!["alice".into()])), "me");
        h.client
            .add_issue_assigned(2, "Flag is misspelled", "", &[], &["me"]);
        h.client.add_comment_body(2, 20, "mallory", "bump", 100);
        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("first sight fires regardless");
        assert_eq!(unit.number, 2);
        assert!(
            unit.feedback.is_empty(),
            "the disallowed author is not briefed either: {:?}",
            unit.feedback
        );
    }

    #[test]
    fn discuss_with_does_not_refire_when_the_bot_spoke_last() {
        // An assigned, NOT parked issue whose last word is the bot's. The ungated path
        // re-claims it every poll and the bot answers itself.
        let seed = |h: &Harness| {
            h.client.add_issue_assigned(
                1,
                "Retry storm on token expiry",
                "It retries forever.",
                &[],
                &["me"],
            );
            h.client.add_comment_body(1, 10, "álvaro", "Any idea?", 100);
            h.client.add_comment_body(1, 11, "me", ASKED, 200);
        };

        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        seed(&h);
        assert!(
            h.trigger
                .poll(&me(), &settling(), &StopToken::new())
                .expect("no fatal claim verdict")
                .is_none(),
            "afkd had the last word — it must not answer itself"
        );

        // The contrast: the same fixture with the gate unset is claimed on the spot, no
        // last-speaker test at all.
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        seed(&h);
        assert!(
            h.trigger
                .poll(&me(), &settling(), &StopToken::new())
                .expect("no fatal claim verdict")
                .is_some(),
            "unset = today's behaviour"
        );
    }

    #[test]
    fn discuss_with_refires_on_an_allowed_reply() {
        // afkd asked; an allowed author answered after it. The issue re-fires, and
        // the answer — not a re-derivation of the question — is what the brief gets.
        let h = Harness::new(discuss_cfg(DiscussWith::Logins(vec!["alice".into()])), "me");
        h.client
            .add_issue_assigned(1, "Retry storm", "It retries forever.", &[], &["me"]);
        h.client.add_comment_body(1, 10, "me", ASKED, 100);
        h.client.add_comment_body(1, 11, "alice", REPLY, 200);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("the allowed reply re-fires it");
        assert_eq!(
            unit.feedback,
            vec![FeedbackItem {
                author: "alice".into(),
                body: REPLY.into(),
            }]
        );
        // The claim landed, and afkd's own question is never fed back as new input.
        assert!(h.client.has_label(1, "afkd/claimed"));
    }

    #[test]
    fn discuss_with_ignores_a_disallowed_reply() {
        // A reply from outside the allow-list is not an answer: the issue stays quiet.
        let h = Harness::new(discuss_cfg(DiscussWith::Logins(vec!["alice".into()])), "me");
        h.client
            .add_issue_assigned(1, "Retry storm", "It retries forever.", &[], &["me"]);
        h.client.add_comment_body(1, 10, "me", ASKED, 100);
        h.client.add_comment_body(1, 11, "mallory", REPLY, 200);

        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
        assert!(
            !h.client.has_label(1, "afkd/claimed"),
            "nothing was claimed"
        );
    }

    #[test]
    fn discuss_with_scans_the_whole_tail() {
        // The WHOLE tail is scanned, not just the newest comment: a disallowed
        // author commenting after an allowed one cannot mask the still-unanswered
        // allowed one — and only the allowed reply reaches the brief.
        let h = Harness::new(discuss_cfg(DiscussWith::Logins(vec!["alice".into()])), "me");
        h.client
            .add_issue_assigned(1, "Retry storm", "It retries forever.", &[], &["me"]);
        h.client.add_comment_body(1, 10, "me", ASKED, 100);
        h.client.add_comment_body(1, 11, "alice", REPLY, 200);
        h.client
            .add_comment_body(1, 12, "mallory", "+1 (drive-by)", 300);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("the buried allowed reply fires");
        assert_eq!(
            unit.feedback,
            vec![FeedbackItem {
                author: "alice".into(),
                body: REPLY.into(),
            }],
            "the allow-list filters the delta, not only the fire decision"
        );
    }

    #[test]
    fn discuss_with_never_allows_the_bot_itself() {
        // Self is struck from the allow-list however it is named, so naming the bot
        // allows nobody — afkd must not answer itself. Its own comment is the tail
        // boundary, never a reply on it.
        let h = Harness::new(
            discuss_cfg(DiscussWith::Logins(vec!["me".into(), "alice".into()])),
            "me",
        );
        h.client
            .add_issue_assigned(1, "Retry storm", "It retries forever.", &[], &["me"]);
        h.client.add_comment_body(1, 10, "me", ASKED, 100);
        h.client
            .add_comment_body(1, 11, "me", "…still thinking about it.", 200);

        assert!(
            h.trigger
                .poll(&me(), &settling(), &StopToken::new())
                .expect("no fatal claim verdict")
                .is_none(),
            "`me` allows nobody"
        );

        // The other named login still counts.
        h.client.add_comment_body(1, 12, "alice", REPLY, 300);
        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_some());
    }

    #[test]
    fn discuss_with_still_clears_the_awaiting_label_on_reclaim() {
        // The park mechanism is untouched by the gate: a parked issue whose question
        // an allowed author answered is re-claimed AND un-parked, so the awaiting
        // marker never survives into the next round.
        let h = Harness::new(discuss_cfg(DiscussWith::Logins(vec!["alice".into()])), "me");
        h.client.add_issue(
            1,
            "Retry storm",
            "It retries forever.",
            &["afkd/ready", "afkd/awaiting-reply"],
        );
        h.client.add_comment_body(1, 10, "me", ASKED, 100);
        h.client.add_comment_body(1, 11, "alice", REPLY, 200);

        h.trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("re-claimed");
        assert!(!h.client.has_label(1, "afkd/awaiting-reply"));
        assert!(h.client.has_label(1, "afkd/claimed"));
    }

    #[test]
    fn an_unset_discuss_with_scans_candidates_without_reading_comments() {
        // The default path's forge traffic is pinned: with the gate unset, the
        // **candidate scan** reads no comments at all — the one read a claimed
        // candidate costs is the claim's own re-read, which every claim pays.
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client
            .add_issue_assigned(1, "Fix the flag", "It is spelled wrong.", &[], &["me"]);
        h.client.add_comment_body(1, 10, "alice", REPLY, 100);

        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_some());
        assert_eq!(
            h.client.comment_reads(),
            1,
            "the claim's re-read, and nothing else"
        );

        // Not a vacuous counter: the awaiting-reply re-arm path reads the tail
        // *before* claiming, so it costs a second one.
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(
            2,
            "Fix the flag",
            "It is spelled wrong.",
            &["afkd/awaiting-reply"],
        );
        h.client.add_comment_body(2, 20, "alice", REPLY, 100);

        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_some());
        assert_eq!(h.client.comment_reads(), 2);

        // …and a candidate the scan *rejects* is never claimed, so it costs the tail
        // read alone (no marker is posted on an issue we then skip).
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        h.client
            .add_issue_assigned(3, "Fix the flag", "", &[], &["me"]);
        h.client.add_comment_body(3, 30, "me", ASKED, 100);

        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
        assert_eq!(h.client.comment_reads(), 1, "the tail read, no claim");
    }

    // --- The backstop: every gated turn ends with afkd as the last speaker ---

    /// The comment bodies afkd **said** on `index`, in order — the claim marker is
    /// excluded, since it is the lock's bookkeeping and not a word in the thread
    /// (the same exclusion the last-speaker diff makes).
    fn comments_posted(h: &Harness, index: u64) -> Vec<String> {
        h.client
            .actions()
            .iter()
            .filter_map(|a| match a {
                Action::Comment { index: i, body } if *i == index && !is_claim(body) => {
                    Some(body.clone())
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_silent_turn_posts_exactly_one_backstop() {
        // A turn where the agent posts nothing would leave the human's reply newest
        // and re-fire every poll. One terse backstop reclaims last-speaker.
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        h.client
            .add_issue_assigned(1, "Retry storm", "It retries forever.", &[], &["me"]);
        h.client.add_comment_body(1, 10, "álvaro", REPLY, 100);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &unit,
            &me(),
        );

        assert_eq!(comments_posted(&h, 1), vec!["reviewed, nothing to add"]);
        // And the issue is quiet on the next poll: afkd now has the last word.
        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
    }

    /// A claim marker is not afkd speaking, so a silent turn still backstops.
    ///
    /// The run-end release normally takes the marker away before the last-speaker
    /// diff reads the thread; here that delete **fails** (the realistic case the
    /// guard exists for), so the marker is still sitting there, self-authored and
    /// new since the claim-time snapshot. Without the marker exclusion it would read
    /// as afkd having spoken, the backstop would stand down, and the human's reply
    /// would stay newest — the re-fire loop the gate exists to stop.
    #[test]
    fn a_silent_turn_backstops_even_when_its_claim_marker_is_still_on_the_thread() {
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        h.client
            .add_issue_assigned(1, "Retry storm", "It retries forever.", &[], &["me"]);
        h.client.add_comment_body(1, 10, "álvaro", REPLY, 100);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        h.client.fail("delete comment");
        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &unit,
            &me(),
        );

        assert_eq!(
            claim_markers_on(&h, 1).len(),
            1,
            "the release failed, so the marker is still there"
        );
        assert_eq!(comments_posted(&h, 1), vec!["reviewed, nothing to add"]);
    }

    /// The tail gate reads a thread with markers exactly as it reads one without. Both
    /// halves over one fixture: an answered issue whose only word after the bot's is
    /// a **rival's** marker stays quiet (the marker is not a reply), and first sight
    /// with a marker already on the thread still fires (the marker is not afkd's
    /// word either).
    #[test]
    fn a_claim_marker_changes_neither_half_of_the_tail_gate() {
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        h.client
            .add_issue_assigned(1, "Retry storm", "It retries forever.", &[], &["me"]);
        h.client.add_comment_body(1, 10, "álvaro", REPLY, 100);
        h.client.add_comment_body(1, 11, "me", ASKED, 200);
        h.client.add_comment_body(
            1,
            12,
            "björn-öst[bot]",
            &afkd_forge::claim::claim_text("björn-öst[bot]"),
            300,
        );

        assert!(
            h.trigger
                .poll(&me(), &settling(), &StopToken::new())
                .expect("no fatal claim verdict")
                .is_none(),
            "a rival's marker is not the reply that re-fires an answered issue"
        );

        // First sight, with a rival's marker already sitting on the thread: the
        // issue still fires, and the marker is not briefed back as feedback.
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        h.client
            .add_issue_assigned(2, "Flag is misspelled", "", &[], &["me"]);
        h.client.add_comment_body(
            2,
            20,
            "björn-öst[bot]",
            &afkd_forge::claim::claim_text("björn-öst[bot]"),
            100,
        );
        h.client.add_comment_body(2, 21, "álvaro", REPLY, 200);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("first sight still fires");
        assert_eq!(
            unit.feedback,
            vec![FeedbackItem {
                author: "álvaro".into(),
                body: REPLY.into(),
            }],
            "the marker is not conversation: {:?}",
            unit.feedback
        );
    }

    #[test]
    fn a_speaking_turn_posts_no_backstop() {
        // The diff really keys on a NEW self-authored comment: a lifecycle `comment`
        // is afkd speaking, so the backstop stands down and the turn posts once.
        let config = GiteaConfig {
            on_done: vec![LifecycleAction::Comment("Fixed in @{run:duration}.".into())],
            ..discuss_cfg(DiscussWith::Anyone)
        };
        let h = Harness::new(config, "me");
        h.client
            .add_issue_assigned(1, "Retry storm", "It retries forever.", &[], &["me"]);
        h.client.add_comment_body(1, 10, "álvaro", REPLY, 100);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &unit,
            &me(),
        );

        assert_eq!(comments_posted(&h, 1), vec!["Fixed in 0ms."]);
    }

    #[test]
    fn a_silent_park_posts_a_backstop() {
        // A park that asked nothing must still leave afkd as the last speaker, or the
        // awaiting issue re-fires every poll. The park itself is unchanged.
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        h.client
            .add_issue_assigned(1, "Retry storm", "It retries forever.", &[], &["me"]);
        h.client.add_comment_body(1, 10, "álvaro", REPLY, 100);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        h.trigger
            .run_unit(&MarkerRunner::new(), &StopToken::new(), &unit, &me());

        assert!(h.client.has_label(1, "afkd/awaiting-reply"), "still parked");
        assert_eq!(comments_posted(&h, 1), vec!["awaiting a human reply"]);
    }

    #[test]
    fn an_exhausted_turn_backstops_with_the_fault_reason() {
        // A failing turn is the loop the gate exists to stop: without a last word the
        // issue re-fires forever. The backstop states why the run did not finish.
        let h = Harness::new(discuss_cfg(DiscussWith::Anyone), "me");
        h.client
            .add_issue_assigned(1, "Retry storm", "It retries forever.", &[], &["me"]);
        h.client.add_comment_body(1, 10, "álvaro", REPLY, 100);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Fault("cargo test: 3 failed".into())]),
            &StopToken::new(),
            &unit,
            &me(),
        );

        assert_eq!(
            comments_posted(&h, 1),
            vec!["run did not complete: cargo test: 3 failed"]
        );
    }

    // --- Env + scratch threading ---

    #[test]
    fn run_env_carries_number_creds_and_writes_the_scratch_number() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let (outcome, _facts, _) = h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &unit(4),
            1,
            &ClaimMemory::default(),
        );
        assert_eq!(outcome, UnitOutcome::Clean);

        let base = &runner.seen()[0];
        // task.md, framed for this issue's own thread, + the issue number
        // sub-location, which is written verbatim.
        assert_eq!(
            std::fs::read_to_string(base.scratch_dir.join(TASK_FILE)).unwrap(),
            framed("gitea", "issue", &unit_key(&repo(), 4), "T\n\nB")
        );
        assert_eq!(
            std::fs::read_to_string(base.scratch_dir.join(ISSUE_DIR).join(NUMBER_FILE)).unwrap(),
            "4"
        );
        // The number + repo + creds reach the run environment.
        assert_eq!(
            base.extra_env.get(ENV_ISSUE_NUMBER).map(String::as_str),
            Some("4")
        );
        assert_eq!(
            base.extra_env.get(ENV_REPO).map(String::as_str),
            Some("acme/widgets")
        );
        assert_eq!(
            base.extra_env
                .get(crate::common::ENV_TOKEN)
                .map(String::as_str),
            Some("PAT")
        );
        // The pre-run thread (ADR-0067) is the stable `unit_key` (`<full-name>#<number>`).
        assert_eq!(base.thread.as_deref(), Some("acme/widgets#4"));
        // `AFKD_SCRATCH_DIR` is no longer set by the vendor trigger — the recording
        // double bypasses `ServiceRunner::context_for`, which now owns that export for
        // every trigger kind (proven in `crates/system` unit tests + e2e).
    }

    // --- Error swallowing + the drive loop ---

    #[test]
    fn a_poll_forge_error_is_swallowed_and_logged() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        h.client.fail("list issues");

        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
        h.client.clear_failure();
        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_some());
        assert!(h
            .events()
            .iter()
            .any(|e| e.starts_with("service_error:svc:")));
    }

    #[test]
    fn drive_claims_runs_and_finishes_one_issue_end_to_end() {
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![
                    LifecycleAction::AssignMe,
                    LifecycleAction::LabelAdd("afkd/claimed".into()),
                ],
                vec![LifecycleAction::Close],
                vec![],
            ),
            "me",
        );
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        let runner = ScriptRunner::new([Signal::Proceed]);
        // poll (Elapsed) -> claim + run; next poll Interrupt.
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.seen().len(), 1);
        assert!(h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::State { state, .. } if state == "closed")));
    }

    #[test]
    fn an_unparseable_repo_claims_nothing() {
        // A `repo` with no `owner/name` shape and no `org` degrades to an empty org
        // target: a poll resolves no repos and claims nothing (rather than panicking).
        let h = Harness::new(cfg("not-a-repo", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
    }

    #[test]
    fn an_on_claim_failure_is_logged_but_the_issue_is_still_taken_on() {
        // `on_claim` runs after a won claim; a failure there is logged and swallowed,
        // and the unit is still returned (the claim is not rolled back). Use a
        // `close` on_claim the claim itself does not perform and fail that stage.
        let h = Harness::new(
            cfg(
                "acme/widgets",
                1,
                vec![LifecycleAction::Close],
                vec![],
                vec![],
            ),
            "me",
        );
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        h.client.fail("set state");

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed anyway");
        assert_eq!(unit.number, 1);
        assert!(h
            .events()
            .iter()
            .any(|e| e.starts_with("service_error:svc:")));
    }

    #[test]
    fn a_bodyless_issue_briefs_with_just_the_title() {
        // An issue whose body is blank writes the title alone as the brief (no
        // trailing blank line + empty body).
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let bare = Unit {
            repo: repo(),
            number: 9,
            claim_id: 1,
            title: "Just a title".into(),
            body: "   ".into(),
            feedback: Vec::new(),
            before_comments: Vec::new(),
            claimed_as: "afkd-bot".into(),
        };
        h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &bare,
            1,
            &ClaimMemory::default(),
        );
        let base = &runner.seen()[0];
        assert_eq!(
            std::fs::read_to_string(base.scratch_dir.join(TASK_FILE)).unwrap(),
            framed(
                "gitea",
                "issue",
                &unit_key(&bare.repo, bare.number),
                "Just a title"
            )
        );
    }
}
