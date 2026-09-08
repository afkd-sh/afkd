//! The GitLab **MR-review** trigger (`gitlab_mr_review`, ADR-0041): a second
//! effectful provider adapter over the forge's shared unit-drive spine
//! ([`UnitTrigger`]).
//!
//! It polls the bot's own open merge requests through the mockable [`GitlabClient`]
//! seam, treats an MR as eligible when it carries a **note newer than the bot's
//! last word** (the watermark is the newest of the bot's own notes, claim markers
//! excepted — the agent's reply is what advances it), claims one with the same
//! `[afkd-claim]` marker note as the issue trigger, and drives an
//! address/respond/push run, looping across polls until a human merges/closes the
//! MR (a closed MR leaves the `state=opened` set and drops out — no special "until
//! closed" case). There is **no `on_done close`** — the human's merge ends the
//! loop.
//!
//! Only the vendor half lives here — the project target, the eligibility rule, the
//! claim, the brief and the env vocabulary, as [`GitlabMrUnits`]; the
//! poll/attempt/lifecycle drive around it is `afkd_forge`'s, shared with the other
//! five forge triggers.
//!
//! GitLab has no Gitea-style review list, so MR feedback is **notes** only. The
//! watermark/feedback-delta decision is in pure, unit-tested helpers
//! ([`mr_watermark`]/[`mr_has_new_feedback`]/[`mr_feedback_delta`]); all
//! eligibility/claim/lifecycle logic is unit-tested with **no network** by driving
//! the [`MockClient`](crate::client::MockClient) and a fake clock.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use afkd_engine::clock::Clock;
use afkd_engine::step::RunFacts;
use afkd_engine::sync::StopToken;
use afkd_forge::claim::is_claim;
use afkd_forge::watch::{ClaimMemory, WatchSpec};
use afkd_forge::{ClaimFault, Diagnostics, ForgeUnits, SpineSettings, UnitOutcome, UnitTrigger};

use crate::client::{GitlabClient, GitlabError, ItemKind, Note, Project, User};
use crate::common::{
    apply_actions, claim_item, claim_key_for, creds_env, release_stale, render_feedback_section,
    renew_marker, unit_key, Claimed, FeedbackItem, CLAIMED_LABEL, ENV_MR_BRANCH, ENV_MR_NUMBER,
    ENV_PROJECT, MR_DIR, NUMBER_FILE, TASK_FILE,
};
use crate::settings::{GitlabConfig, LifecycleAction};

/// One MR taken on as a unit of work.
pub struct Unit {
    iid: u64,
    /// The note id of the `[afkd-claim]` marker this claim holds the MR with —
    /// released at run end, and named by the journal key so a crashed run's marker
    /// can be reaped.
    claim_id: u64,
    source_branch: String,
    /// The human-feedback delta delivered in this run's brief (oldest-first),
    /// each item carrying its author so the brief reads as a thread with speakers.
    feedback: Vec<FeedbackItem>,
    /// The username this item was claimed as — what the mid-run watch tells afkd's own
    /// notes from a human's by. Carried on the unit because the watch is opened from
    /// the spine, which holds no identity; the claim did.
    claimed_as: String,
    /// The note ids present at claim time: the mid-run watch's baseline, so the thread
    /// the brief was built from is never re-delivered as though it were new.
    before_notes: Vec<u64>,
}

/// The GitLab MR-review trigger's vendor half: the single-project target, the
/// `author_me` filter, the claim, and the three lifecycle action lists.
pub struct GitlabMrUnits {
    /// `Arc`, not `Box`: the mid-run watch polls the same forge from its own thread
    /// for the extent of a run, so the client is shared rather than owned outright.
    client: Arc<dyn GitlabClient>,
    project: Project,
    /// Restrict to the bot's own MRs (the `author_me` flag).
    author_me: bool,
    on_claim: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
}

/// The GitLab MR-review trigger: [`GitlabMrUnits`] over the forge's unit-drive spine.
pub type GitlabMrReviewTrigger = UnitTrigger<GitlabMrUnits>;

impl ForgeUnits for GitlabMrUnits {
    type Client = Box<dyn GitlabClient>;
    type Config = GitlabConfig;
    type Identity = User;
    type Unit = Unit;
    type Error = GitlabError;

    /// The kind label this trigger stamps into a run name (ADR-0050 §5).
    const RUN_KIND: &'static str = "mr";
    const VENDOR: &'static str = "gitlab";

    fn new(client: Box<dyn GitlabClient>, cfg: &GitlabConfig) -> Self {
        let client: Arc<dyn GitlabClient> = Arc::from(client);
        Self {
            client,
            project: Project::new(cfg.project.clone()),
            author_me: cfg.author_me,
            on_claim: cfg.on_claim.clone(),
            on_done: cfg.on_done.clone(),
            on_fail: cfg.on_fail.clone(),
        }
    }

    fn spine(cfg: &GitlabConfig) -> SpineSettings {
        SpineSettings {
            poll_interval: cfg.poll_interval,
            max_attempts: cfg.max_attempts,
            creds_env: creds_env(cfg),
            watch_interval: cfg.follow_comments,
        }
    }

    /// Resolve the authenticated user (the claim identity + `author_me` filter).
    /// GitLab assignment writes numeric ids, so the whole record is the identity.
    fn resolve_me(&self) -> Result<User, GitlabError> {
        self.client.current_user()
    }

    /// Claim the next MR with a note newer than the bot's last word.
    fn try_claim_next(
        &self,
        me: &User,
        diag: &Diagnostics,
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> Result<Option<Unit>, ClaimFault<GitlabError>> {
        for mr in self.client.list_open_mrs(&self.project)? {
            if self.author_me && mr.author.username != me.username {
                continue;
            }
            let notes = self
                .client
                .list_notes(&self.project, ItemKind::MergeRequest, mr.iid)?;
            if !mr_has_new_feedback(&notes, &me.username) {
                continue;
            }
            match claim_item(
                &*self.client,
                &self.project,
                ItemKind::MergeRequest,
                mr.iid,
                me,
                clock,
                stop,
                diag,
            )? {
                Claimed::Won(claim_id) => {
                    // The claim is the marker; the label is the status it shows.
                    if let Err(e) = self.client.add_label(
                        &self.project,
                        ItemKind::MergeRequest,
                        mr.iid,
                        CLAIMED_LABEL,
                    ) {
                        diag.err(&e);
                    }
                    // on_claim runs before any fire, so neutral facts.
                    if let Err(e) = apply_actions(
                        &*self.client,
                        &self.project,
                        ItemKind::MergeRequest,
                        mr.iid,
                        &self.on_claim,
                        me,
                        &RunFacts::none(),
                    ) {
                        diag.err(&e);
                    }
                    return Ok(Some(Unit {
                        iid: mr.iid,
                        claim_id,
                        source_branch: mr.source_branch,
                        feedback: mr_feedback_delta(&notes, &me.username),
                        claimed_as: me.username.clone(),
                        before_notes: notes.iter().map(|n| n.id).collect(),
                    }));
                }
                // Lost the race for this MR; try the next one.
                Claimed::Lost => continue,
                // A stop landed before the claim committed: claim nothing at all, so
                // no further candidate is even posted to.
                Claimed::Abandoned => return Ok(None),
            }
        }
        Ok(None)
    }

    /// Release one stale claim named by the whole journal key (ADR-0059): remove the
    /// `afkd::claimed` status label, take back only the bot's own assignee row, and
    /// delete the crashed run's claim marker. GitLab is single-project, so the
    /// release targets this trigger's own project and fixed kind.
    fn release_stale(&self, key: &str, me: &User, diag: &Diagnostics) -> Option<bool> {
        release_stale(
            &*self.client,
            &self.project,
            ItemKind::MergeRequest,
            key,
            me,
            diag,
        )
    }

    /// Never called: [`release_stale`](Self::release_stale) is overridden, because
    /// the journal key's third component has no place in this seam's two halves.
    fn release_stale_claim(&self, _location: &str, _iid: u64, _me: &User) -> bool {
        false
    }

    /// Keep this unit's claim marker alive for as long as the fire holds it, so a
    /// run outliving `CLAIM_LIFETIME` is not double-claimed by a sibling instance.
    fn renew_claim(&self, unit: &Unit, renewal: u64, diag: &Diagnostics) {
        renew_marker(
            &*self.client,
            &self.project,
            ItemKind::MergeRequest,
            unit.iid,
            unit.claim_id,
            &unit.claimed_as,
            renewal,
            diag,
        );
    }

    fn unit_key(&self, unit: &Unit) -> String {
        claim_key_for(&self.project, unit.iid, unit.claim_id)
    }

    /// The MR's stable coordinate, `<project>#<iid>` (ADR-0067): the same across
    /// every claim of the same MR, so an agent session resumes per MR across review
    /// rounds rather than restarting on each claim. Deliberately **not** the
    /// [`unit_key`](Self::unit_key), which carries the per-claim marker id.
    fn unit_thread(&self, unit: &Unit) -> String {
        unit_key(&self.project, unit.iid)
    }

    fn unit_id(&self, unit: &Unit) -> String {
        unit.iid.to_string()
    }

    /// The MR iid + source branch are threaded so a prompted `git fetch`/checkout
    /// reconstructs the branch.
    fn unit_env(&self, unit: &Unit) -> BTreeMap<String, String> {
        BTreeMap::from([
            (ENV_PROJECT.to_string(), self.project.raw().to_string()),
            (ENV_MR_NUMBER.to_string(), unit.iid.to_string()),
            (ENV_MR_BRANCH.to_string(), unit.source_branch.clone()),
        ])
    }

    fn scratch_layout(&self, unit: &Unit) -> Vec<(PathBuf, String)> {
        vec![
            (
                PathBuf::from(TASK_FILE),
                brief_text(unit.iid, &unit.feedback),
            ),
            (
                PathBuf::from(MR_DIR).join(NUMBER_FILE),
                unit.iid.to_string(),
            ),
        ]
    }

    /// Open the mid-run watch over this claimed item (`crate::watch_unit`).
    /// The spine calls this only when `follow_comments` is set, so there is no
    /// gate here: a vendor answers whether it *can* watch, never whether it should.
    fn watch_unit(
        &self,
        unit: &Unit,
        scratch: &Path,
        memory: ClaimMemory,
    ) -> Option<Box<dyn afkd_forge::watch::UnitWatcher>> {
        Some(Box::new(crate::watch_unit::watcher(
            Arc::clone(&self.client),
            self.project.clone(),
            ItemKind::MergeRequest,
            unit.iid,
            unit.before_notes.clone(),
            WatchSpec {
                me: unit.claimed_as.clone(),
                scratch,
                memory,
                noun: "this merge request",
            },
        )))
    }

    /// The terminal lifecycle. There is no `on_done close` here — a human's merge ends
    /// the loop by dropping the MR from the `state=opened` set. This trigger has no
    /// clarification gate, so the spine's default `classify` never parks it and the
    /// disposition is the original clean/failed pair.
    fn finish(
        &self,
        unit: &Unit,
        me: &User,
        outcome: UnitOutcome,
        facts: &RunFacts,
        diag: &Diagnostics,
    ) -> bool {
        let actions = match outcome {
            UnitOutcome::Clean => &self.on_done,
            UnitOutcome::Park | UnitOutcome::Failed => &self.on_fail,
        };
        // Whether the moment reached the remote (ADR-0059): an undelivered terminal
        // state holds the claim, so the spine's reaper retries the recovery.
        let delivered = match apply_actions(
            &*self.client,
            &self.project,
            ItemKind::MergeRequest,
            unit.iid,
            actions,
            me,
            facts,
        ) {
            Ok(()) => true,
            Err(e) => {
                diag.err(&e);
                false
            }
        };
        // The claim is over however this round ended, so its marker goes — a
        // finished round must leave no marker to out-order the next claim (nor one
        // for its own watermark to trip over). Best-effort: a leaked marker ages out
        // after `CLAIM_LIFETIME`.
        if let Err(e) = self.client.delete_comment(
            &self.project,
            ItemKind::MergeRequest,
            unit.iid,
            unit.claim_id,
        ) {
            diag.err(&e);
        }
        delivered
    }
}

// --- Pure watermark/feedback helpers (no seam). ------------------------------

/// The watermark: the newest `updated_at` among the bot's **own** notes (matched by
/// username). `None` when the bot has said nothing yet — every human note then
/// counts as new feedback (first round).
///
/// A claim marker ([`is_claim`]) is skipped whatever its author: ours is
/// bookkeeping, not a word to measure a reply against, and a *rival's* — authored by
/// a different username — must not read as feedback and re-fire the MR forever. The
/// same skip the shared `afkd_forge::feedback` watermark makes for the two forges
/// whose review threads it folds.
pub(crate) fn mr_watermark(notes: &[Note], me: &str) -> Option<SystemTime> {
    notes
        .iter()
        .filter(|n| n.author.username == me && !is_claim(&n.body))
        .map(|n| n.updated_at)
        .max()
}

/// The human-feedback delta to deliver this run: others' notes with a timestamp
/// strictly after the watermark (or all of them, first round), each carrying its
/// author, **oldest-first** so a review thread reads chronologically. Claim markers
/// are dropped on the same grounds as in [`mr_watermark`]: they are the lock's
/// bookkeeping, never conversation.
pub(crate) fn mr_feedback_delta(notes: &[Note], me: &str) -> Vec<FeedbackItem> {
    let watermark = mr_watermark(notes, me);
    let after = |t: SystemTime| watermark.is_none_or(|w| t > w);
    let mut items: Vec<(SystemTime, FeedbackItem)> = Vec::new();
    for n in notes {
        if n.author.username != me && !is_claim(&n.body) && after(n.updated_at) {
            items.push((
                n.updated_at,
                FeedbackItem {
                    author: n.author.username.clone(),
                    body: n.body.clone(),
                },
            ));
        }
    }
    items.sort_by_key(|(t, _)| *t);
    items.into_iter().map(|(_, item)| item).collect()
}

/// Whether an MR carries human feedback newer than the bot's last word.
pub(crate) fn mr_has_new_feedback(notes: &[Note], me: &str) -> bool {
    !mr_feedback_delta(notes, me).is_empty()
}

/// The brief written to `task.md`: a header naming the MR, then the feedback delta
/// (oldest-first, each line attributed to its author). Empty feedback (claimed
/// mid-race) still writes the header.
fn brief_text(iid: u64, feedback: &[FeedbackItem]) -> String {
    let mut s = format!("Address review feedback on MR !{iid}.");
    s.push_str(&render_feedback_section("New feedback", feedback));
    s
}

#[cfg(test)]
mod tests {
    //! No network: every test drives the in-memory `MockClient` and a fake clock.
    //!
    //! What is proven here is the **vendor half** — eligibility, the claim, the brief,
    //! the env, the terminal lifecycle. The drive around it (attempt counting, the
    //! caught panic, the claim journal, the run-name mint, the scratch-prep diagnostic,
    //! the cadence) is proven once in `afkd_forge::drive`, over a scripted `ForgeUnits`
    //! double.

    use super::*;
    use crate::client::{Action, MockClient};
    use afkd_config::DurationSpec;
    use afkd_engine::log::LogSink;
    use afkd_engine::signal::Signal;
    use afkd_engine::sync::StopToken;
    use afkd_engine::testutil::{FakeClock, RecordingSink, ScriptRunner, Tick};
    use afkd_engine::trigger::Trigger;
    use afkd_forge::brief::framed;
    use afkd_forge::claim::claim_text;
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};
    use tempfile::TempDir;

    fn cfg(project: &str) -> GitlabConfig {
        GitlabConfig {
            base_url: "https://gitlab.example.com".into(),
            project: project.into(),
            token: "PAT".into(),
            source_label: String::new(),
            author_me: true,
            max_attempts: 1,
            poll_interval: DurationSpec::Fixed(Duration::from_secs(60)),
            on_claim: vec![
                LifecycleAction::AssignMe,
                LifecycleAction::LabelAdd("afkd::claimed".into()),
            ],
            on_done: vec![],
            on_fail: vec![LifecycleAction::Unassign],
            follow_comments: None,
        }
    }

    struct Harness {
        _tmp: TempDir,
        client: Arc<MockClient>,
        trigger: GitlabMrReviewTrigger,
    }
    impl Harness {
        fn new(cfg: GitlabConfig, me_id: u64, me_name: &str) -> Self {
            Self::recording(cfg, me_id, me_name).0
        }

        /// The harness plus the sink its trigger's diagnostics route into — installed
        /// at construction, since the spine's sink is private behind `with_sink`.
        fn recording(cfg: GitlabConfig, me_id: u64, me_name: &str) -> (Self, Arc<RecordingSink>) {
            let tmp = TempDir::new().unwrap();
            let client = Arc::new(MockClient::new(me_id, me_name));
            let sink = RecordingSink::shared();
            let trigger = GitlabMrReviewTrigger::new(
                Box::new(Arc::clone(&client)),
                &cfg,
                tmp.path().join("work"),
                tmp.path().join("scratch"),
            )
            .with_sink(Arc::clone(&sink) as Arc<dyn LogSink>);
            (
                Self {
                    _tmp: tmp,
                    client,
                    trigger,
                },
                sink,
            )
        }
    }

    fn me() -> User {
        User {
            id: 1,
            username: "me".into(),
        }
    }

    /// The delta's bodies alone — lets the ordering/exclusion assertions that
    /// predate attribution keep their exact meaning while the element type widens.
    fn bodies(delta: &[FeedbackItem]) -> Vec<String> {
        delta.iter().map(|i| i.body.clone()).collect()
    }

    fn authors(delta: &[FeedbackItem]) -> Vec<String> {
        delta.iter().map(|i| i.author.clone()).collect()
    }

    /// An unedited note: written and last touched at the same instant.
    fn note(id: u64, author: &str, secs: u64) -> Note {
        edited_note(id, author, secs, secs)
    }

    /// A note written at `created` and last edited at `updated` — the shape that
    /// tells the watermark's two times apart.
    fn edited_note(id: u64, author: &str, created: u64, updated: u64) -> Note {
        body_note(id, author, &format!("note {id}"), created, updated)
    }

    /// A note with an explicit body — the shape a claim marker and a real,
    /// multi-line review comment both need.
    fn body_note(id: u64, author: &str, body: &str, created: u64, updated: u64) -> Note {
        Note {
            id,
            body: body.into(),
            author: User {
                id: if author == "me" { 1 } else { 99 },
                username: author.into(),
            },
            created_at: UNIX_EPOCH + Duration::from_secs(created),
            updated_at: UNIX_EPOCH + Duration::from_secs(updated),
        }
    }

    /// The second a claim race is staged in, frozen on the mock's post clock so a
    /// rival marker can be placed a known distance either side of our own.
    const T: u64 = 1_700_000_000;

    /// The clock a poll that makes **one** claim attempt needs: one `Elapsed` for the
    /// claim's settle, then interrupted forever. A poll that claims nothing (nothing
    /// eligible) needs none, so those tests keep the all-interrupting clock.
    fn settling() -> FakeClock {
        FakeClock::interrupting([Tick::Elapsed])
    }

    /// The `[afkd-claim]` marker bodies on MR `iid`, read through the trait's own
    /// list call — the same thing the claim reads, so no test-only accessor can
    /// disagree with production about what is on the thread.
    fn claim_markers_on(h: &Harness, iid: u64) -> Vec<String> {
        h.client
            .list_notes(&Project::new("group/widgets"), ItemKind::MergeRequest, iid)
            .expect("read the thread")
            .into_iter()
            .filter(|n| is_claim(&n.body))
            .map(|n| n.body)
            .collect()
    }

    // --- Pure helpers ---

    #[test]
    fn watermark_is_the_newest_of_the_bots_own_notes() {
        let notes = [
            note(1, "human", 100),
            note(2, "me", 200),
            note(3, "me", 150),
        ];
        assert_eq!(
            mr_watermark(&notes, "me"),
            Some(UNIX_EPOCH + Duration::from_secs(200))
        );
        // With nothing said by the bot, there is no watermark.
        assert_eq!(mr_watermark(&[note(1, "human", 100)], "me"), None);
    }

    #[test]
    fn new_feedback_only_after_the_bots_last_word() {
        // bot@200; a human note at 300 is new, one at 150 is already addressed.
        let notes = [
            note(1, "human", 150),
            note(2, "me", 200),
            note(3, "human", 300),
        ];
        assert!(mr_has_new_feedback(&notes, "me"));
        let delta = mr_feedback_delta(&notes, "me");
        assert_eq!(bodies(&delta), vec!["note 3".to_string()]);

        // No human note newer than the bot's last word ⇒ idle.
        let addressed = [note(1, "human", 150), note(2, "me", 200)];
        assert!(!mr_has_new_feedback(&addressed, "me"));
    }

    #[test]
    fn feedback_delta_is_oldest_first_and_excludes_the_bots_own() {
        let notes = [
            note(2, "human", 300),
            note(1, "human", 100),
            note(9, "me", 50),
        ];
        let delta = mr_feedback_delta(&notes, "me");
        // Oldest-first; the bot's own note is dropped.
        assert_eq!(
            bodies(&delta),
            vec!["note 1".to_string(), "note 2".to_string()]
        );
    }

    #[test]
    fn first_round_keeps_all_human_feedback() {
        // No prior bot note: every human note is new.
        let notes = [note(1, "human", 100), note(2, "human", 200)];
        let delta = mr_feedback_delta(&notes, "me");
        assert_eq!(
            bodies(&delta),
            vec!["note 1".to_string(), "note 2".to_string()]
        );
    }

    /// Two distinct humans in one thread, out of order, with the bot interleaved:
    /// the delta keeps each speaker's name attached to their own body, stays
    /// oldest-first, and still excludes the bot's own word.
    #[test]
    fn the_feedback_delta_carries_each_notes_author() {
        let notes = [
            note(2, "bob", 300),
            note(9, "me", 50),
            note(1, "alice", 100),
        ];
        let delta = mr_feedback_delta(&notes, "me");
        assert_eq!(authors(&delta), vec!["alice", "bob"]);
        assert_eq!(
            bodies(&delta),
            vec!["note 1", "note 2"],
            "each author keeps their own body"
        );
        assert!(!authors(&delta).contains(&"me".to_string()));
    }

    /// Now that a note carries **both** times, the MR watermark and delta must keep
    /// reading `updated_at`: the question is "has this been touched since the bot
    /// last spoke", and an edit *is* something new to answer. The fixture flips
    /// under the other key — the bot wrote first but edited last, one human wrote
    /// before the bot's word and edited after it, one wrote after the bot's word but
    /// has not touched it since, and the two survivors sort in opposite orders.
    #[test]
    fn the_note_watermark_reads_updated_at_not_created_at() {
        let notes = [
            edited_note(1, "me", 100, 500),
            edited_note(2, "robertreviewer", 200, 600),
            edited_note(3, "björn-öst", 300, 400),
            edited_note(4, "陳大文", 550, 560),
        ];

        // The watermark is the bot's *edit* (500), not when it wrote (100).
        assert_eq!(
            mr_watermark(&notes, "me"),
            Some(UNIX_EPOCH + Duration::from_secs(500))
        );
        assert!(mr_has_new_feedback(&notes, "me"));
        // Only the two touched since t=500, oldest *edit* first. Under `created_at`
        // this would be all three humans, ordered 2, 3, 4.
        assert_eq!(
            authors(&mr_feedback_delta(&notes, "me")),
            vec!["陳大文", "robertreviewer"]
        );

        // And the note written after the bot but not touched since is not new
        // feedback on its own — under `created_at` (300 > 100) it would be.
        let stale = [notes[0].clone(), notes[2].clone()];
        assert!(!mr_has_new_feedback(&stale, "me"));
    }

    /// The vendor's two constants, which the scripted spine suite cannot speak for:
    /// each trigger names its own vendor word (the scratch diagnostic) and its own
    /// run kind (the ADR-0050 §5 name).
    #[test]
    fn the_units_name_their_vendor_and_kind() {
        assert_eq!(<GitlabMrUnits as ForgeUnits>::VENDOR, "gitlab");
        assert_eq!(<GitlabMrUnits as ForgeUnits>::RUN_KIND, "mr");
    }

    /// The brief a two-human thread produces: each line is attributed by name, over
    /// a multi-line body with trailing whitespace and non-ASCII text — the shapes a
    /// real review thread carries.
    #[test]
    fn the_brief_attributes_each_note_to_its_author() {
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let unit = Unit {
            iid: 7,
            claim_id: 1,
            source_branch: "feature/x".into(),
            feedback: vec![
                FeedbackItem {
                    author: "alice".into(),
                    body: "this breaks the retry path when the token expires\n\n    let x = 1;\n  "
                        .into(),
                },
                FeedbackItem {
                    author: "bob-döner".into(),
                    body: "disagree — the retry path already handles that, see !412".into(),
                },
            ],
            claimed_as: "me".into(),
            before_notes: Vec::new(),
        };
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
                "gitlab",
                "mr",
                &unit_key(&Project::new("group/widgets"), unit.iid),
                "Address review feedback on MR !7.\n\n## New feedback\n\
                 \n**alice:** this breaks the retry path when the token expires\n\n    let x = 1;\n\
                 \n**bob-döner:** disagree — the retry path already handles that, see !412\n"
            )
        );
    }

    // --- Eligibility + claim ---

    #[test]
    fn polls_only_author_me_open_mrs_and_claims_one_with_new_feedback() {
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        // Mine, with new human feedback → eligible.
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client
            .add_note(ItemKind::MergeRequest, 7, 1, 99, "human", 100);
        // Someone else's MR → filtered out by author_me.
        h.client.add_mr(8, 2, "other", "feature/y");
        h.client
            .add_note(ItemKind::MergeRequest, 8, 2, 99, "human", 100);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.iid, 7);
        assert_eq!(unit.source_branch, "feature/x");
        // The claim assigned us + labelled (on_claim), on the MR path.
        assert!(h.client.actions().iter().any(|a| matches!(
            a,
            Action::Label { kind: ItemKind::MergeRequest, name, .. } if name == "afkd::claimed"
        )));
    }

    #[test]
    fn an_mr_with_no_new_feedback_is_idle() {
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        // The bot already replied last (t=200) and nothing newer arrived.
        h.client
            .add_note(ItemKind::MergeRequest, 7, 1, 99, "human", 100);
        h.client
            .add_note(ItemKind::MergeRequest, 7, 2, 1, "me", 200);
        assert!(h
            .trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
    }

    #[test]
    fn a_merged_or_closed_mr_drops_out_of_the_open_set() {
        // Modelled by the MR simply not being in `list_open_mrs`: a poll over an
        // empty open set claims nothing (no special "until closed" case).
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        assert!(h
            .trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
    }

    // --- Run threading + terminal lifecycle ---

    #[test]
    fn run_env_carries_mr_number_and_branch_and_writes_the_feedback_brief() {
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let unit = Unit {
            iid: 7,
            claim_id: 1,
            source_branch: "feature/x".into(),
            feedback: vec![FeedbackItem {
                author: "alice".into(),
                body: "please rename the flag".into(),
            }],
            claimed_as: "me".into(),
            before_notes: Vec::new(),
        };
        h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &unit,
            1,
            &ClaimMemory::default(),
        );

        let base = &runner.seen()[0];
        assert_eq!(
            base.extra_env.get(ENV_MR_NUMBER).map(String::as_str),
            Some("7")
        );
        assert_eq!(
            base.extra_env.get(ENV_MR_BRANCH).map(String::as_str),
            Some("feature/x")
        );
        // The feedback delta reaches the brief and the number reaches scratch.
        let brief = std::fs::read_to_string(base.scratch_dir.join(TASK_FILE)).unwrap();
        assert!(brief.contains("**alice:** please rename the flag"));
        assert_eq!(
            std::fs::read_to_string(base.scratch_dir.join(MR_DIR).join(NUMBER_FILE)).unwrap(),
            "7"
        );
        // The pre-run thread (ADR-0067) is the stable `unit_key` (`<project>#<iid>`).
        assert_eq!(base.thread.as_deref(), Some("group/widgets#7"));
    }

    #[test]
    fn a_clean_run_emits_no_on_done_close() {
        // The MR-review service configures no `on_done` — a human's merge ends
        // the loop — so a clean run records no state change (no `close`).
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let unit = Unit {
            iid: 7,
            claim_id: 1,
            source_branch: "feature/x".into(),
            feedback: vec![],
            claimed_as: "me".into(),
            before_notes: Vec::new(),
        };

        h.trigger.run_unit(&runner, &StopToken::new(), &unit, &me());

        assert!(!h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::State { .. })));
    }

    #[test]
    fn drive_claims_and_runs_one_mr_end_to_end() {
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client
            .add_note(ItemKind::MergeRequest, 7, 1, 99, "human", 100);
        let runner = ScriptRunner::new([Signal::Proceed]);
        // poll (Elapsed) -> the claim's settle (Elapsed) -> claim + run; next poll
        // Interrupt.
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);
        assert_eq!(runner.seen().len(), 1);
    }

    #[test]
    fn a_not_me_mr_is_skipped_without_claiming() {
        // Only a foreign-authored MR is open: the `author_me` filter skips it, so the
        // poll walks the whole list and claims nothing (no assign/label posted).
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(8, 2, "other", "feature/y");
        h.client
            .add_note(ItemKind::MergeRequest, 8, 2, 99, "human", 100);
        assert!(h
            .trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
        assert!(
            h.client.actions().is_empty(),
            "a filtered-out MR is never claimed"
        );
    }

    #[test]
    fn a_lost_claim_releases_the_marker_and_claims_no_unit() {
        // A rival's marker lands between our post and our re-read, one second ahead
        // of ours in the order and well inside the claim lifetime, so `claim_item`
        // loses the race: the poll returns no unit, our marker is taken back, and the
        // status label is never applied.
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client
            .add_note(ItemKind::MergeRequest, 7, 1, 99, "human", 100);
        h.client.set_clock(T);
        h.client.rival_claims_next(99, "rival", 42, T - 1);

        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
        assert_eq!(
            claim_markers_on(&h, 7),
            vec![afkd_forge::claim::claim_text("rival")],
            "only the winner's marker is left"
        );
        assert!(
            !h.client
                .has_label(ItemKind::MergeRequest, 7, "afkd::claimed"),
            "a lost claim shows no status"
        );
    }

    /// The run-end release runs whatever the
    /// terminal moment did, so the next round's claim is not out-ordered by a marker
    /// nobody is acting on (and the MR's own watermark never meets one).
    #[test]
    fn a_finished_round_leaves_no_claim_marker() {
        for outcome in [Signal::Proceed, Signal::Fault("boom".into())] {
            let h = Harness::new(cfg("group/widgets"), 1, "me");
            h.client.add_mr(7, 1, "me", "feature/x");
            h.client
                .add_note(ItemKind::MergeRequest, 7, 1, 99, "human", 100);

            let unit = h
                .trigger
                .poll(&me(), &settling(), &StopToken::new())
                .expect("no fatal claim verdict")
                .expect("claimed");
            assert_eq!(claim_markers_on(&h, 7).len(), 1, "the claim is held");

            h.trigger.run_unit(
                &ScriptRunner::new([outcome.clone()]),
                &StopToken::new(),
                &unit,
                &me(),
            );
            assert!(
                claim_markers_on(&h, 7).is_empty(),
                "a run ending in {outcome:?} released its marker: {:?}",
                claim_markers_on(&h, 7)
            );
        }
    }

    /// The journal key carries the claim, the session thread does not: two
    /// successive claims of the same MR give two different `unit_key`s (each naming
    /// its own marker) and one identical `unit_thread`, so an ADR-0067 agent session
    /// resumes per MR across review rounds.
    #[test]
    fn the_journal_key_carries_the_claim_but_the_thread_does_not() {
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client
            .add_note(ItemKind::MergeRequest, 7, 1, 99, "human", 100);

        let first = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        // Wind the round down as a finished run does (marker released), then let the
        // human speak again so the MR is eligible for a second round.
        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &first,
            &me(),
        );
        h.client
            .add_note(ItemKind::MergeRequest, 7, 2, 99, "human", 300);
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
            "the session thread is the MR, not the claim"
        );
        assert_eq!(units.unit_thread(&first), "group/widgets#7");
        // Each key round-trips to the coordinate + the marker the reaper deletes.
        for (key, unit) in [(&key_a, &first), (&key_b, &second)] {
            assert_eq!(
                afkd_forge::claim::split_claim_key(key),
                Some(("group/widgets", 7, unit.claim_id))
            );
        }
    }

    /// A claim marker is never read as conversation, asserted as **parity**:
    /// the same thread read with and without a pair of markers interleaved must give
    /// the *same* watermark, the *same* delta and the *same* `has_new` — one fixture
    /// through the shared helpers, not two hand-written expectations that could
    /// drift. The markers sit exactly where they would do damage if counted: **ours**
    /// newest after the bot's last word (it would push the watermark past the human's
    /// reply and leave the MR idle forever) and a **rival's** newest of all, authored
    /// by a different username (it would be delivered to the agent as fresh feedback
    /// and re-fire the MR every poll).
    ///
    /// The thread underneath is the adversarial one: an edited note, multi-line prose
    /// with a code block, non-ASCII and wide handles, a bot reply.
    ///
    /// *The reduced surface:* this vendor has no `discuss_with`, no awaiting-reply
    /// re-arm and no last-speaker backstop — its only "counts afkd's own comments"
    /// surface is this watermark/delta pair, so that is where the criterion lands.
    #[test]
    fn a_claim_marker_is_not_feedback() {
        let conversation = [
            edited_note(1, "me", 100, 500),
            body_note(2, "bob-döner", "still broken\n\n    retry(1);\n", 510, 600),
            body_note(3, "陳大文", "看起来不对 🚨 — §2 的说法是错的", 700, 700),
        ];

        let mut with_markers = conversation.to_vec();
        // Ours, newest of the bot's own words…
        with_markers.push(body_note(4, "me", &claim_text("me"), 900, 900));
        // …and a rival's, newest of all.
        with_markers.push(body_note(
            5,
            "björn-öst[bot]",
            &claim_text("björn-öst[bot]"),
            1000,
            1000,
        ));

        assert_eq!(
            mr_watermark(&with_markers, "me"),
            mr_watermark(&conversation, "me"),
            "a marker is not the bot's last word"
        );
        assert_eq!(
            mr_feedback_delta(&with_markers, "me"),
            mr_feedback_delta(&conversation, "me"),
            "a marker is neither delivered nor a boundary"
        );
        assert_eq!(
            mr_has_new_feedback(&with_markers, "me"),
            mr_has_new_feedback(&conversation, "me")
        );
        // Not vacuous: the marker-free read really does carry the thread, and no
        // marker text reaches the delta.
        assert_eq!(
            authors(&mr_feedback_delta(&with_markers, "me")),
            vec!["bob-döner", "陳大文"]
        );
        assert!(!bodies(&mr_feedback_delta(&with_markers, "me"))
            .iter()
            .any(|b| b.contains(afkd_forge::claim::CLAIM_MARKER)));
    }

    /// An MR whose only note newer than the bot's
    /// last word is a **rival's** claim marker stays idle. A marker is bookkeeping,
    /// not feedback, so it must not re-fire a review round on every poll.
    #[test]
    fn an_mr_whose_only_new_note_is_a_claim_marker_is_idle() {
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client
            .add_note(ItemKind::MergeRequest, 7, 1, 99, "human", 100);
        h.client
            .add_note(ItemKind::MergeRequest, 7, 2, 1, "me", 200);
        h.client.add_note_body(
            ItemKind::MergeRequest,
            7,
            3,
            99,
            "björn-öst[bot]",
            &claim_text("björn-öst[bot]"),
            300,
        );

        assert!(
            h.trigger
                .poll(&me(), &settling(), &StopToken::new())
                .expect("no fatal claim verdict")
                .is_none(),
            "the marker is not an answer to the bot's last word"
        );
        assert!(
            h.client.actions().is_empty(),
            "an idle MR is never claimed: {:?}",
            h.client.actions()
        );
    }

    #[test]
    fn an_on_claim_failure_is_logged_but_the_claim_proceeds() {
        // `on_claim` runs after a won claim; a failure there is logged and swallowed —
        // the unit is still taken on. Use an `on_claim` the claim itself does not
        // perform (`close`) and fail that stage.
        let mut cfg = cfg("group/widgets");
        cfg.on_claim = vec![LifecycleAction::Close];
        let (h, sink) = Harness::recording(cfg, 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client
            .add_note(ItemKind::MergeRequest, 7, 1, 99, "human", 100);
        h.client.fail("set state");

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed anyway");
        assert_eq!(unit.iid, 7);
        assert!(
            sink.text().contains("mock failure"),
            "the on_claim failure was diagnosed"
        );
    }

    #[test]
    fn a_claim_forge_error_propagates_out_of_the_poll() {
        // A forge failure *during the claim itself* (the marker post errors) is not a
        // lost race but a transport fault: it propagates out of `try_claim_next` (the
        // `?` on `claim_item`) and is logged and swallowed by `poll`, which claims
        // nothing.
        let (h, sink) = Harness::recording(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client
            .add_note(ItemKind::MergeRequest, 7, 1, 99, "human", 100);
        h.client.fail("post comment");

        assert!(
            h.trigger
                .poll(&me(), &settling(), &StopToken::new())
                .expect("no fatal claim verdict")
                .is_none(),
            "a claim fault claims nothing"
        );
        assert!(
            sink.text().contains("post comment"),
            "the claim transport error names its stage, got {:?}",
            sink.text(),
        );
    }

    #[test]
    fn a_forge_error_during_poll_is_logged_and_swallowed() {
        let (h, sink) = Harness::recording(cfg("group/widgets"), 1, "me");
        h.client.fail("list merge requests");

        assert!(h
            .trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
        assert!(
            sink.text().contains("list merge requests"),
            "the forge error names its stage"
        );
    }

    #[test]
    fn a_terminal_lifecycle_failure_is_logged() {
        // A faulting run drives the `on_fail` lifecycle; a transport error there is
        // logged rather than propagated (the unit still winds down cleanly). This is
        // the vendor's `finish` seam, which the spine's scripted double cannot cover.
        let (h, sink) = Harness::recording(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        let runner = ScriptRunner::new([Signal::Fault("nope".into())]);
        // `unassign` reads the set before replacing it, so the read is where a
        // transport fault strikes first.
        h.client.fail("get item");
        let unit = Unit {
            iid: 7,
            claim_id: 1,
            source_branch: "feature/x".into(),
            feedback: vec![],
            claimed_as: "me".into(),
            before_notes: Vec::new(),
        };

        h.trigger.run_unit(&runner, &StopToken::new(), &unit, &me());
        assert!(
            sink.text().contains("get item"),
            "the on_fail failure names its stage, got {:?}",
            sink.text()
        );
    }

    /// The renewal over the real `renew_marker`: the claim marker is edited **in
    /// place** — same id, a body that still reads as a claim — and the forge's
    /// last-touched stamp moves with it, which is the whole liveness signal.
    #[test]
    fn renewing_a_claim_edits_the_marker_in_place() {
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client.add_note_body(
            ItemKind::MergeRequest,
            7,
            9,
            1,
            "me",
            &claim_text("me"),
            100,
        );
        let unit = Unit {
            iid: 7,
            claim_id: 9,
            source_branch: "feature/x".into(),
            feedback: Vec::new(),
            claimed_as: "me".into(),
            before_notes: Vec::new(),
        };

        h.trigger.units().renew_claim(&unit, 3, &Diagnostics::new());

        let renewed = afkd_forge::claim::claim_renewal_text("me", 3);
        assert_eq!(
            h.client.actions(),
            vec![Action::EditComment {
                kind: ItemKind::MergeRequest,
                iid: 7,
                id: 9,
                body: renewed.clone(),
            }],
            "the marker was not edited by its own id, on its own item"
        );
        let thread = h
            .client
            .list_notes(&Project::new("group/widgets"), ItemKind::MergeRequest, 7)
            .expect("read the thread");
        assert_eq!(thread.len(), 1, "a renewal minted a second note");
        assert_eq!(thread[0].id, 9, "the note id moved");
        assert_eq!(thread[0].body, renewed);
        assert!(
            thread[0].updated_at > thread[0].created_at,
            "the liveness half did not move"
        );
    }
}
