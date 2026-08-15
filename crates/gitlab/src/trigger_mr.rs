//! The GitLab **MR-review** trigger (`gitlab_mr_review`, ADR-0041): a second
//! effectful provider adapter over the forge's shared unit-drive spine
//! ([`UnitTrigger`]).
//!
//! It polls the bot's own open merge requests through the mockable [`GitlabClient`]
//! seam, treats an MR as eligible when it carries a **note newer than the bot's
//! last word** (the watermark is the newest of the bot's own notes — the trigger
//! posts no separate marker; the agent's reply is what advances it), claims one with
//! the same native assignee + `afkd::claimed` claim as the issue trigger, and drives
//! an address/respond/push run, looping across polls until a human merges/closes the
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
use std::path::PathBuf;
use std::time::SystemTime;

use afkd_engine::clock::Clock;
use afkd_engine::step::RunFacts;
use afkd_engine::sync::StopToken;
use afkd_forge::{Diagnostics, ForgeUnits, SpineSettings, UnitOutcome, UnitTrigger};

use crate::client::{GitlabClient, GitlabError, ItemKind, Note, Project, User};
use crate::common::{
    apply_actions, claim_item, creds_env, release_claim, render_feedback_section, unit_key,
    FeedbackItem, ENV_MR_BRANCH, ENV_MR_NUMBER, ENV_PROJECT, MR_DIR, NUMBER_FILE, TASK_FILE,
};
use crate::settings::{GitlabConfig, LifecycleAction};

/// One MR taken on as a unit of work.
pub struct Unit {
    iid: u64,
    source_branch: String,
    /// The human-feedback delta delivered in this run's brief (oldest-first),
    /// each item carrying its author so the brief reads as a thread with speakers.
    feedback: Vec<FeedbackItem>,
}

/// The GitLab MR-review trigger's vendor half: the single-project target, the
/// `author_me` filter, the claim, and the three lifecycle action lists.
pub struct GitlabMrUnits {
    client: Box<dyn GitlabClient>,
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
        _clock: &dyn Clock,
        _stop: &StopToken,
    ) -> Result<Option<Unit>, GitlabError> {
        for mr in self.client.list_open_mrs(&self.project)? {
            if self.author_me && mr.author.username != me.username {
                continue;
            }
            let notes = self.client.list_mr_notes(&self.project, mr.iid)?;
            if !mr_has_new_feedback(&notes, &me.username) {
                continue;
            }
            if claim_item(
                &*self.client,
                &self.project,
                ItemKind::MergeRequest,
                mr.iid,
                me,
            )? {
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
                    source_branch: mr.source_branch,
                    feedback: mr_feedback_delta(&notes, &me.username),
                }));
            }
        }
        Ok(None)
    }

    /// Remove the `afkd::claimed` label + clear the assignees on the remote so the
    /// unit is retried from the top. GitLab is single-project: the release targets this
    /// trigger's own project and fixed kind, so the key's project half is not
    /// reconstructed and the release always lands.
    fn release_stale_claim(&self, _location: &str, iid: u64, _me: &User) -> bool {
        release_claim(&*self.client, &self.project, ItemKind::MergeRequest, iid);
        true
    }

    fn unit_key(&self, unit: &Unit) -> String {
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
    ) {
        let actions = match outcome {
            UnitOutcome::Clean => &self.on_done,
            UnitOutcome::NeedsInput | UnitOutcome::Failed => &self.on_fail,
        };
        if let Err(e) = apply_actions(
            &*self.client,
            &self.project,
            ItemKind::MergeRequest,
            unit.iid,
            actions,
            me,
            facts,
        ) {
            diag.err(&e);
        }
    }
}

// --- Pure watermark/feedback helpers (no seam). ------------------------------

/// The watermark: the newest `updated_at` among the bot's **own** notes (matched by
/// username). `None` when the bot has said nothing yet — every human note then
/// counts as new feedback (first round).
pub(crate) fn mr_watermark(notes: &[Note], me: &str) -> Option<SystemTime> {
    notes
        .iter()
        .filter(|n| n.author.username == me)
        .map(|n| n.updated_at)
        .max()
}

/// The human-feedback delta to deliver this run: others' notes with a timestamp
/// strictly after the watermark (or all of them, first round), each carrying its
/// author, **oldest-first** so a review thread reads chronologically.
pub(crate) fn mr_feedback_delta(notes: &[Note], me: &str) -> Vec<FeedbackItem> {
    let watermark = mr_watermark(notes, me);
    let after = |t: SystemTime| watermark.is_none_or(|w| t > w);
    let mut items: Vec<(SystemTime, FeedbackItem)> = Vec::new();
    for n in notes {
        if n.author.username != me && after(n.updated_at) {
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
        Note {
            id,
            body: format!("note {id}"),
            author: User {
                id: if author == "me" { 1 } else { 99 },
                username: author.into(),
            },
            created_at: UNIX_EPOCH + Duration::from_secs(created),
            updated_at: UNIX_EPOCH + Duration::from_secs(updated),
        }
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
        };
        h.trigger
            .run_one_attempt(&runner, &StopToken::new(), &unit, 1);

        let brief = std::fs::read_to_string(runner.seen()[0].scratch_dir.join(TASK_FILE)).unwrap();
        assert_eq!(
            brief,
            "Address review feedback on MR !7.\n\n## New feedback\n\
             \n**alice:** this breaks the retry path when the token expires\n\n    let x = 1;\n\
             \n**bob-döner:** disagree — the retry path already handles that, see !412\n"
        );
    }

    // --- Eligibility + claim ---

    #[test]
    fn polls_only_author_me_open_mrs_and_claims_one_with_new_feedback() {
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        // Mine, with new human feedback → eligible.
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client.add_note(7, 1, 99, "human", 100);
        // Someone else's MR → filtered out by author_me.
        h.client.add_mr(8, 2, "other", "feature/y");
        h.client.add_note(8, 2, 99, "human", 100);

        let unit = h
            .trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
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
        h.client.add_note(7, 1, 99, "human", 100);
        h.client.add_note(7, 2, 1, "me", 200);
        assert!(h
            .trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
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
            .is_none());
    }

    // --- Run threading + terminal lifecycle ---

    #[test]
    fn run_env_carries_mr_number_and_branch_and_writes_the_feedback_brief() {
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let unit = Unit {
            iid: 7,
            source_branch: "feature/x".into(),
            feedback: vec![FeedbackItem {
                author: "alice".into(),
                body: "please rename the flag".into(),
            }],
        };
        h.trigger
            .run_one_attempt(&runner, &StopToken::new(), &unit, 1);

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
            source_branch: "feature/x".into(),
            feedback: vec![],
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
        h.client.add_note(7, 1, 99, "human", 100);
        let runner = ScriptRunner::new([Signal::Proceed]);
        let clock = FakeClock::interrupting([Tick::Elapsed]);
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
        h.client.add_note(8, 2, 99, "human", 100);
        assert!(h
            .trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .is_none());
        assert!(
            h.client.actions().is_empty(),
            "a filtered-out MR is never claimed"
        );
    }

    #[test]
    fn a_lost_claim_releases_and_claims_no_unit() {
        // A rival overwrites our assignee between the claim and the re-read, so
        // `claim_item` loses the race: the poll returns no unit and the claim is
        // released (the `afkd::claimed` label is removed — the Unlabel action).
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client.add_note(7, 1, 99, "human", 100);
        h.client.rival_claims_next(99);

        assert!(h
            .trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .is_none());
        assert!(
            h.client
                .actions()
                .iter()
                .any(|a| matches!(a, Action::Unlabel { .. })),
            "a lost claim releases the claimed label"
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
        h.client.add_note(7, 1, 99, "human", 100);
        h.client.fail("set state");

        let unit = h
            .trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("claimed anyway");
        assert_eq!(unit.iid, 7);
        assert!(
            sink.text().contains("mock failure"),
            "the on_claim failure was diagnosed"
        );
    }

    #[test]
    fn a_claim_forge_error_propagates_out_of_the_poll() {
        // A forge failure *during the claim itself* (the assignee PUT errors) is not a lost
        // race but a transport fault: it propagates out of `try_claim_next` (the `?` on
        // `claim_item`) and is logged and swallowed by `poll`, which claims nothing.
        let (h, sink) = Harness::recording(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client.add_note(7, 1, 99, "human", 100);
        h.client.fail("set assignees");

        assert!(
            h.trigger
                .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
                .is_none(),
            "a claim fault claims nothing"
        );
        assert!(
            sink.text().contains("set assignees"),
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
        h.client.fail("set assignees");
        let unit = Unit {
            iid: 7,
            source_branch: "feature/x".into(),
            feedback: vec![],
        };

        h.trigger.run_unit(&runner, &StopToken::new(), &unit, &me());
        assert!(
            sink.text().contains("set assignees"),
            "the on_fail failure names its stage"
        );
    }
}
