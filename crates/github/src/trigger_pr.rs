//! The GitHub **PR-review** trigger (`github_pr_review`, ADR-0041): a second
//! effectful provider adapter over the forge's shared unit-drive spine
//! ([`UnitTrigger`]).
//!
//! It polls the bot's own open pull requests through the mockable [`GithubClient`]
//! seam, treats a PR as eligible when it carries **feedback newer than the bot's
//! last word** (the watermark is the newest of the bot's own comments/reviews —
//! the trigger posts no separate marker; the agent's reply is what advances it, and
//! a `[afkd-claim]` marker is bookkeeping the watermark skips), claims one with the
//! same marker-comment claim as the issue trigger — the `afkd/claimed` label and the
//! assignee are the status it shows afterwards — and drives an address/respond/push
//! run, looping across polls until a
//! human merges/closes the PR (a closed PR leaves the `state=open` set and drops
//! out — no special "until closed" case). There is **no `on_done close`** — the
//! human's merge ends the loop.
//!
//! Only the vendor half lives here — the target, the eligibility rule, the claim,
//! the brief and the env vocabulary, as [`GithubPrUnits`]; the poll/attempt/lifecycle
//! drive around it is `afkd_forge`'s, shared with the other five forge triggers.
//!
//! The watermark/feedback-delta decision is `afkd_forge::feedback`'s, shared with
//! the sibling forge whose API models a review thread the same way; all
//! eligibility/claim/lifecycle logic is unit-tested with **no network** by driving
//! the [`MockClient`](crate::client::MockClient) and a fake clock.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use afkd_engine::clock::Clock;
use afkd_engine::step::RunFacts;
use afkd_engine::sync::StopToken;
use afkd_forge::watch::{ClaimMemory, WatchSpec};
use afkd_forge::{
    feedback, ClaimFault, Diagnostics, ForgeUnits, SpineSettings, UnitOutcome, UnitTrigger,
};

use crate::client::{GithubClient, GithubError, Repo};
use crate::common::{
    apply_actions, claim_issue, claim_key_for, creds_env, release_stale, renew_marker, unit_key,
    Claimed, FeedbackItem, CLAIMED_LABEL, ENV_PR_BRANCH, ENV_PR_NUMBER, ENV_REPO, NUMBER_FILE,
    PR_DIR, TASK_FILE,
};
use crate::settings::{GithubConfig, LifecycleAction};

/// One PR taken on as a unit of work.
pub struct Unit {
    repo: Repo,
    number: u64,
    /// The comment id of the `[afkd-claim]` marker this claim holds the PR with —
    /// released at run end, and named by the journal key so a crashed run's marker
    /// can be reaped.
    claim_id: u64,
    head_branch: String,
    /// The human-feedback delta delivered in this run's brief (oldest-first),
    /// each item carrying its author so the brief reads as a thread with speakers.
    feedback: Vec<FeedbackItem>,
    /// The login this unit was claimed as — what the mid-run watch tells afkd's own
    /// comments from a human's by. Carried on the unit because the watch is opened
    /// from the spine, which holds no identity; the claim did.
    claimed_as: String,
    /// The comment ids present at claim time: the mid-run watch's baseline, so the
    /// thread the brief was built from is never re-delivered as though it were new.
    before_comments: Vec<u64>,
}

/// The GitHub PR-review trigger's vendor half: the single-repo target, the
/// `author_me` filter, the claim, and the three lifecycle action lists.
pub struct GithubPrUnits {
    /// `Arc`, not `Box`: the mid-run watch polls the same forge from its own thread
    /// for the extent of a run, so the client is shared rather than owned outright.
    client: Arc<dyn GithubClient>,
    /// The single repository polled, or `None` when the `repo` setting was malformed.
    repo: Option<Repo>,
    /// Restrict to the bot's own PRs (the `author_me` flag).
    author_me: bool,
    on_claim: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
}

/// The GitHub PR-review trigger: [`GithubPrUnits`] over the forge's unit-drive spine.
pub type GithubPrReviewTrigger = UnitTrigger<GithubPrUnits>;

impl GithubPrUnits {
    /// The repository to poll this round (the single target, or none).
    fn repos(&self) -> Vec<Repo> {
        self.repo.clone().into_iter().collect()
    }
}

impl ForgeUnits for GithubPrUnits {
    type Client = Box<dyn GithubClient>;
    type Config = GithubConfig;
    type Identity = String;
    type Unit = Unit;
    type Error = GithubError;

    /// The kind label this trigger stamps into a run name (ADR-0050 §5).
    const RUN_KIND: &'static str = "pr";
    const VENDOR: &'static str = "github";

    fn new(client: Box<dyn GithubClient>, cfg: &GithubConfig) -> Self {
        let client: Arc<dyn GithubClient> = Arc::from(client);
        Self {
            client,
            repo: Repo::parse(&cfg.repo),
            author_me: cfg.author_me,
            on_claim: cfg.on_claim.clone(),
            on_done: cfg.on_done.clone(),
            on_fail: cfg.on_fail.clone(),
        }
    }

    fn spine(cfg: &GithubConfig) -> SpineSettings {
        SpineSettings {
            poll_interval: cfg.poll_interval,
            max_attempts: cfg.max_attempts,
            creds_env: creds_env(cfg),
            watch_interval: cfg.follow_comments,
        }
    }

    /// Resolve the authenticated user (the claim identity + `author_me` filter).
    fn resolve_me(&self) -> Result<String, GithubError> {
        Ok(self.client.current_user()?.login)
    }

    /// Claim the next PR with feedback newer than the bot's last word.
    fn try_claim_next(
        &self,
        me: &String,
        diag: &Diagnostics,
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> Result<Option<Unit>, ClaimFault<GithubError>> {
        for repo in self.repos() {
            for pr in self.client.list_open_pulls(&repo)? {
                if self.author_me && pr.user.login != *me {
                    continue;
                }
                let comments = self.client.list_issue_comments(&repo, pr.number)?;
                let reviews = self.client.list_pull_reviews(&repo, pr.number)?;
                if !feedback::has_new(&comments, &reviews, me) {
                    continue;
                }
                match claim_issue(&*self.client, &repo, pr.number, me, clock, stop, diag)? {
                    Claimed::Won(claim_id) => {
                        // The claim is the marker; the label is the status it shows.
                        if let Err(e) = self.client.add_label(&repo, pr.number, CLAIMED_LABEL) {
                            diag.err(&e);
                        }
                        // on_claim runs before any fire, so neutral facts.
                        if let Err(e) = apply_actions(
                            &*self.client,
                            &repo,
                            pr.number,
                            &self.on_claim,
                            me,
                            &RunFacts::none(),
                        ) {
                            diag.err(&e);
                        }
                        return Ok(Some(Unit {
                            repo,
                            number: pr.number,
                            claim_id,
                            head_branch: pr.head_branch,
                            feedback: feedback::delta(&comments, &reviews, me),
                            claimed_as: me.clone(),
                            before_comments: comments.iter().map(|c| c.id).collect(),
                        }));
                    }
                    // Lost the race for this PR; try the next one.
                    Claimed::Lost => continue,
                    // A stop landed before the claim committed: claim nothing at all,
                    // so no further candidate is even posted to.
                    Claimed::Abandoned => return Ok(None),
                }
            }
        }
        Ok(None)
    }

    /// Release one stale claim named by the whole journal key (ADR-0059): remove the
    /// `afkd/claimed` status label, take back only the bot's own assignee row, and
    /// delete the crashed run's claim marker, so the PR is re-claimable and its
    /// marker cannot out-order the next claim.
    fn release_stale(&self, key: &str, me: &String, diag: &Diagnostics) -> Option<bool> {
        release_stale(&*self.client, key, me, diag)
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

    /// The PR's stable coordinate, `<full-name>#<number>` (ADR-0067): the same across
    /// every claim of the same PR, so an agent session resumes per PR across the
    /// review rounds. Deliberately **not** the [`unit_key`](Self::unit_key), which
    /// carries the per-claim marker id.
    fn unit_thread(&self, unit: &Unit) -> String {
        unit_key(&unit.repo, unit.number)
    }

    fn unit_id(&self, unit: &Unit) -> String {
        unit.number.to_string()
    }

    /// The PR number + head branch are threaded so a prompted `git fetch`/checkout
    /// reconstructs the branch (no engine seam).
    fn unit_env(&self, unit: &Unit) -> BTreeMap<String, String> {
        BTreeMap::from([
            (ENV_REPO.to_string(), unit.repo.full_name()),
            (ENV_PR_NUMBER.to_string(), unit.number.to_string()),
            (ENV_PR_BRANCH.to_string(), unit.head_branch.clone()),
        ])
    }

    fn scratch_layout(&self, unit: &Unit) -> Vec<(PathBuf, String)> {
        vec![
            (
                PathBuf::from(TASK_FILE),
                feedback::pr_brief(unit.number, &unit.feedback),
            ),
            (
                PathBuf::from(PR_DIR).join(NUMBER_FILE),
                unit.number.to_string(),
            ),
        ]
    }

    /// Open the mid-run watch over this claimed unit (`crate::watch_unit`).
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
            unit.repo.clone(),
            unit.number,
            unit.before_comments.clone(),
            WatchSpec {
                me: unit.claimed_as.clone(),
                scratch,
                memory,
                noun: "this pull request",
            },
        )))
    }

    /// The terminal lifecycle. There is no `on_done close` here — a human's merge ends
    /// the loop by dropping the PR from the `state=open` set. This trigger has no
    /// clarification gate, so the spine's default `classify` never parks it and the
    /// disposition is the original clean/failed pair.
    fn finish(
        &self,
        unit: &Unit,
        me: &String,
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
        let delivered =
            match apply_actions(&*self.client, &unit.repo, unit.number, actions, me, facts) {
                Ok(()) => true,
                Err(e) => {
                    diag.err(&e);
                    false
                }
            };
        // The claim is over however it ended, so its marker goes — a finished round
        // must leave no marker to out-order the next claim. Best-effort: a leaked
        // marker ages out after `CLAIM_LIFETIME`.
        if let Err(e) = self.client.delete_comment(&unit.repo, unit.claim_id) {
            diag.err(&e);
        }
        delivered
    }
}

#[cfg(test)]
mod tests {
    //! No network: every test drives the in-memory `MockClient` and a fake clock.
    //!
    //! What is proven here is the **vendor half** — eligibility, the claim, the brief,
    //! the env, the terminal lifecycle. The drive around it (attempt counting, the
    //! caught panic, the claim journal, the run-name mint, the cadence) is proven once
    //! in `afkd_forge::drive`, over a scripted `ForgeUnits` double.

    use super::*;
    use crate::client::{Action, MockClient};
    use afkd_config::DurationSpec;
    use afkd_engine::log::LogSink;
    use afkd_engine::signal::Signal;
    use afkd_engine::sync::StopToken;
    use afkd_engine::testutil::{FakeClock, RecordingSink, ScriptRunner, Tick};
    use afkd_engine::trigger::Trigger;
    use afkd_forge::brief::framed;
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::TempDir;

    fn cfg(repo: &str) -> GithubConfig {
        GithubConfig {
            host: "github.com".into(),
            repo: repo.into(),
            token: "PAT".into(),
            source_label: String::new(),
            author_me: true,
            max_attempts: 1,
            poll_interval: DurationSpec::Fixed(Duration::from_secs(60)),
            on_claim: vec![
                LifecycleAction::AssignMe,
                LifecycleAction::LabelAdd("afkd/claimed".into()),
            ],
            on_done: vec![],
            on_fail: vec![LifecycleAction::Unassign],
            follow_comments: None,
        }
    }

    /// The claim identity every test drives with (the spine takes it by reference).
    fn me() -> String {
        "me".to_string()
    }

    struct Harness {
        _tmp: TempDir,
        client: Arc<MockClient>,
        trigger: GithubPrReviewTrigger,
    }
    impl Harness {
        fn new(cfg: GithubConfig) -> Self {
            Self::recording(cfg).0
        }

        /// The harness plus the sink its trigger's diagnostics route into — installed
        /// at construction, since the spine's sink is private behind `with_sink`.
        fn recording(cfg: GithubConfig) -> (Self, Arc<RecordingSink>) {
            let tmp = TempDir::new().unwrap();
            let client = Arc::new(MockClient::new("me"));
            let sink = RecordingSink::shared();
            let trigger = GithubPrReviewTrigger::new(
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

    fn repo() -> Repo {
        Repo {
            owner: "acme".into(),
            name: "widgets".into(),
        }
    }

    /// The second a claim race is staged in, frozen on the mock's post clock so a
    /// rival marker can be placed a known distance either side of our own.
    const T: u64 = 1_700_000_000;

    /// The clock a poll that makes **one** claim attempt needs: one `Elapsed` for
    /// the claim's settle, then interrupted forever. A missing tick is loud rather
    /// than subtle: the claim abandons and the poll returns `None`.
    fn settling() -> FakeClock {
        settling_n(1)
    }

    /// [`settling`] for a poll that makes `k` claim attempts (an earlier candidate
    /// lost the race before the claimed one).
    fn settling_n(k: usize) -> FakeClock {
        FakeClock::interrupting(vec![Tick::Elapsed; k])
    }

    /// The `[afkd-claim]` marker bodies on PR `index`, read through the trait's own
    /// list call — the same thing the claim reads, so no test-only accessor can
    /// disagree with production about what is on the thread.
    fn claim_markers_on(h: &Harness, index: u64) -> Vec<String> {
        h.client
            .list_issue_comments(&repo(), index)
            .expect("read the thread")
            .into_iter()
            .filter(|c| afkd_forge::claim::is_claim(&c.body))
            .map(|c| c.body)
            .collect()
    }

    /// The vendor's two constants, which the scripted spine suite cannot speak for:
    /// each trigger names its own vendor word (the scratch diagnostic) and its own
    /// run kind (the ADR-0050 §5 name).
    #[test]
    fn the_units_name_their_vendor_and_kind() {
        assert_eq!(<GithubPrUnits as ForgeUnits>::VENDOR, "github");
        assert_eq!(<GithubPrUnits as ForgeUnits>::RUN_KIND, "pr");
    }

    /// The brief this vendor writes is the **shared** renderer's text (parity, not a
    /// second hand-written string): `scratch_layout` is driven for real over the
    /// adversarial `review_thread` fixture — a multi-line body with an indented code
    /// block and trailing whitespace, a non-ASCII handle, wide CJK + emoji — and what
    /// lands in `task.md` must equal `afkd_forge::feedback::pr_brief` over the same
    /// thread, which is where that text is pinned. The sibling forge asserts the same
    /// equality, so neither can drift.
    #[test]
    fn the_brief_written_to_scratch_is_the_shared_renderers_text() {
        let h = Harness::new(cfg("acme/widgets"));
        let runner = ScriptRunner::new([Signal::Proceed]);
        let unit = Unit {
            repo: repo(),
            number: 7,
            claim_id: 1,
            head_branch: "feature/x".into(),
            feedback: afkd_forge::testutil::review_thread(),
            claimed_as: "me".into(),
            before_comments: Vec::new(),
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
                "github",
                "pr",
                &unit_key(&unit.repo, unit.number),
                &feedback::pr_brief(7, &unit.feedback)
            )
        );
        // Not vacuous: the thread really did reach the file, attributed by speaker.
        assert!(brief.contains("**bob-döner:**"), "{brief}");
    }

    // --- Eligibility + claim ---

    #[test]
    fn polls_only_author_me_open_prs_and_claims_one_with_new_feedback() {
        let h = Harness::new(cfg("acme/widgets"));
        // Mine, with new human feedback → eligible.
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        // Someone else's PR → filtered out by author_me.
        h.client.add_pull(8, "other", "feature/y");
        h.client.add_comment(8, 2, "human", 100);

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        assert_eq!(unit.number, 7);
        assert_eq!(unit.head_branch, "feature/x");
        // The claim assigned us + labelled (on_claim).
        assert!(h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::Label { name, .. } if name == "afkd/claimed")));
    }

    #[test]
    fn a_pr_with_no_new_feedback_is_idle() {
        let h = Harness::new(cfg("acme/widgets"));
        h.client.add_pull(7, "me", "feature/x");
        // The bot already replied last (t=200) and nothing newer arrived.
        h.client.add_comment(7, 1, "human", 100);
        h.client.add_comment(7, 2, "me", 200);
        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
    }

    #[test]
    fn a_merged_or_closed_pr_drops_out_of_the_open_set() {
        // Modelled by the PR simply not being in `list_open_pulls`: a poll over an
        // empty open set claims nothing (no special "until closed" case).
        let h = Harness::new(cfg("acme/widgets"));
        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
    }

    // --- Run threading + terminal lifecycle ---

    #[test]
    fn run_env_carries_pr_number_and_branch_and_writes_the_feedback_brief() {
        let h = Harness::new(cfg("acme/widgets"));
        let runner = ScriptRunner::new([Signal::Proceed]);
        let unit = Unit {
            repo: repo(),
            number: 7,
            claim_id: 1,
            head_branch: "feature/x".into(),
            feedback: vec![FeedbackItem {
                author: "alice".into(),
                body: "please rename the flag".into(),
            }],
            claimed_as: "me".into(),
            before_comments: Vec::new(),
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
            base.extra_env.get(ENV_PR_NUMBER).map(String::as_str),
            Some("7")
        );
        assert_eq!(
            base.extra_env.get(ENV_PR_BRANCH).map(String::as_str),
            Some("feature/x")
        );
        // The feedback delta reaches the brief and the number reaches scratch.
        let brief = std::fs::read_to_string(base.scratch_dir.join(TASK_FILE)).unwrap();
        assert!(brief.contains("**alice:** please rename the flag"));
        assert_eq!(
            std::fs::read_to_string(base.scratch_dir.join(PR_DIR).join(NUMBER_FILE)).unwrap(),
            "7"
        );
        // The pre-run thread (ADR-0067) is the stable `unit_key` (`<full-name>#<number>`).
        assert_eq!(base.thread.as_deref(), Some("acme/widgets#7"));
    }

    #[test]
    fn a_clean_run_emits_no_on_done_close() {
        // The PR-review service configures no `on_done` — a human's merge ends
        // the loop — so a clean run records no state change (no `close`).
        let h = Harness::new(cfg("acme/widgets"));
        h.client.add_pull(7, "me", "feature/x");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let unit = Unit {
            repo: repo(),
            number: 7,
            claim_id: 1,
            head_branch: "feature/x".into(),
            feedback: vec![],
            claimed_as: "me".into(),
            before_comments: Vec::new(),
        };

        h.trigger.run_unit(&runner, &StopToken::new(), &unit, &me());

        assert!(!h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::State { .. })));
    }

    #[test]
    fn drive_claims_and_runs_one_pr_end_to_end() {
        let h = Harness::new(cfg("acme/widgets"));
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        let runner = ScriptRunner::new([Signal::Proceed]);
        // Two `Elapsed`s — the poll arms at zero, then the claim settles.
        let clock = FakeClock::interrupting([Tick::Elapsed, Tick::Elapsed]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);
        assert_eq!(runner.seen().len(), 1);
    }

    #[test]
    fn a_not_me_pr_is_skipped_without_claiming() {
        // Only a foreign-authored PR is open: the `author_me` filter skips it, so
        // the poll walks the whole list and claims nothing (no assign/label posted).
        let h = Harness::new(cfg("acme/widgets"));
        h.client.add_pull(8, "other", "feature/y");
        h.client.add_comment(8, 2, "human", 100);
        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
        assert!(
            h.client.actions().is_empty(),
            "a filtered-out PR is never claimed"
        );
    }

    #[test]
    fn a_lost_claim_releases_the_marker_and_claims_no_unit() {
        // A rival's marker lands between our post and our re-read, ordering ahead of
        // ours: `claim_issue` loses the race, so the poll returns no unit, our marker
        // is deleted, and the `afkd/claimed` status label is never applied.
        let h = Harness::new(cfg("acme/widgets"));
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        h.client.set_clock(T);
        h.client.rival_claims_next("rival", 42, T - 1);

        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
        assert!(
            h.client
                .actions()
                .iter()
                .any(|a| matches!(a, Action::DeleteComment { .. })),
            "a lost claim deletes its own marker: {:?}",
            h.client.actions()
        );
        assert_eq!(
            claim_markers_on(&h, 7),
            vec![afkd_forge::claim::claim_text("rival")],
            "only the rival's marker is left on the thread"
        );
        assert!(
            !h.client.has_label(7, "afkd/claimed"),
            "nothing was claimed"
        );
    }

    /// The `Lost` arm continues the candidate loop: a PR whose claim is lost does
    /// not end the poll — the next eligible PR is claimed instead.
    #[test]
    fn a_lost_claim_moves_on_to_the_next_pr() {
        let h = Harness::new(cfg("acme/widgets"));
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        h.client.add_pull(8, "me", "feature/y");
        h.client.add_comment(8, 2, "human", 100);
        // The rival lands in the *first* PR's re-read (it is the next comment read
        // after the eligibility scan of #7).
        h.client.set_clock(T);
        h.client.rival_claims_next("rival", 42, T - 1);

        let unit = h
            .trigger
            .poll(&me(), &settling_n(2), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("the second PR is claimed");
        assert_eq!(unit.number, 8);
        assert!(!h.client.has_label(7, "afkd/claimed"), "#7 was left alone");
    }

    /// A stop during the settle abandons the whole poll: nothing is claimed, and the
    /// *second* candidate is never even posted to (a drain must not spray a marker
    /// across every remaining PR).
    #[test]
    fn a_stop_during_the_settle_claims_nothing_further() {
        let h = Harness::new(cfg("acme/widgets"));
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        h.client.add_pull(8, "me", "feature/y");
        h.client.add_comment(8, 2, "human", 100);

        assert!(h
            .trigger
            .poll(&me(), &FakeClock::interrupting([]), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
        let posts = h
            .client
            .actions()
            .iter()
            .filter(|a| matches!(a, Action::Comment { .. }))
            .count();
        assert_eq!(posts, 1, "one marker posted: {:?}", h.client.actions());
        assert_eq!(
            h.client
                .actions()
                .iter()
                .filter(|a| matches!(a, Action::DeleteComment { .. }))
                .count(),
            1,
            "and it was taken back again"
        );
    }

    /// A finished round leaves no marker, whichever way it ended: the run-end
    /// release runs after the terminal `on_done`/`on_fail` dispatch alike.
    #[test]
    fn a_finished_run_leaves_no_claim_marker() {
        for outcome in [Signal::Proceed, Signal::Fault("boom".into())] {
            let h = Harness::new(cfg("acme/widgets"));
            h.client.add_pull(7, "me", "feature/x");
            h.client.add_comment(7, 1, "human", 100);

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

    /// A claim marker is never read as conversation, asserted as **parity**:
    /// the same PR polled with and without a pair of markers interleaved into its
    /// thread must agree on eligibility *and* on the brief written to `task.md` —
    /// not two hand-written expectations that could drift. The markers sit exactly
    /// where they would do damage if counted: **ours** newest after the bot's last
    /// word (it would push the feedback watermark past the human's reply and leave
    /// the PR idle forever) and a **rival's** newest of all, authored by a different
    /// login (it would be delivered to the agent as human feedback).
    ///
    /// The thread underneath is the adversarial one: an edited comment, multi-line
    /// prose with a code block, non-ASCII and wide handles, a bot reply.
    ///
    /// *The reduced surface:* this vendor has no `discuss_with`, no awaiting-reply
    /// re-arm and no last-speaker backstop, so the criterion's other named surfaces
    /// have nothing to exercise here; what it does have — the shared
    /// `afkd_forge::feedback` watermark/delta — is driven through this vendor's own
    /// poll rather than re-tested at the module.
    #[test]
    fn a_claim_marker_is_never_read_as_conversation() {
        /// Seed one PR #7 with the adversarial thread, optionally interleaving the
        /// two claim markers, and poll for real. Returns the claimed unit's brief.
        fn brief_of(with_markers: bool) -> Option<String> {
            let h = Harness::new(cfg("acme/widgets"));
            h.client.add_pull(7, "me", "feature/x");
            h.client
                .add_comment_body(7, 1, "me", "Which backoff should I use?", 100);
            h.client.add_comment_edited(
                7,
                2,
                "álvaro",
                "Exponential, please — see §4 of the RFC 🙏\n\n    max_backoff = 30\n",
                150,
                200,
            );
            h.client
                .add_comment_body(7, 3, "陳大文", "看起来不对 🚨", 300);
            if with_markers {
                // Ours, newest after the bot's last word…
                h.client
                    .add_comment_body(7, 4, "me", &afkd_forge::claim::claim_text("me"), 400);
                // …and a rival's, newest of all.
                h.client.add_comment_body(
                    7,
                    5,
                    "björn-öst[bot]",
                    &afkd_forge::claim::claim_text("björn-öst[bot]"),
                    500,
                );
            }
            let unit = h
                .trigger
                .poll(&me(), &settling(), &StopToken::new())
                .expect("no fatal claim verdict")?;
            let runner = ScriptRunner::new([Signal::Proceed]);
            h.trigger.run_one_attempt(
                &runner,
                &StopToken::new(),
                &unit,
                1,
                &ClaimMemory::default(),
            );
            Some(
                std::fs::read_to_string(runner.seen()[0].scratch_dir.join(TASK_FILE))
                    .expect("the brief was written"),
            )
        }

        let clean = brief_of(false).expect("the human replies make the PR eligible");
        let with_markers = brief_of(true).expect("a marker changes no eligibility");
        assert_eq!(
            with_markers, clean,
            "a claim marker is neither the bot's word nor a human's"
        );
        // Not vacuous: the brief really does carry both human replies, verbatim and
        // attributed — and no marker text reached it.
        assert!(clean.contains("**álvaro:**"), "{clean}");
        assert!(clean.contains("**陳大文:** 看起来不对 🚨"), "{clean}");
        assert!(
            !with_markers.contains(afkd_forge::claim::CLAIM_MARKER),
            "{with_markers}"
        );
    }

    /// A PR whose only comment newer than the bot's last word is
    /// a **rival's** claim marker stays idle. A marker is bookkeeping, not feedback,
    /// so it must not re-fire a review round on every poll.
    #[test]
    fn a_rivals_marker_is_not_new_feedback() {
        let h = Harness::new(cfg("acme/widgets"));
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        h.client.add_comment(7, 2, "me", 200);
        h.client.add_comment_body(
            7,
            3,
            "björn-öst[bot]",
            &afkd_forge::claim::claim_text("björn-öst[bot]"),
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
            "an idle PR is never claimed: {:?}",
            h.client.actions()
        );
    }

    /// The journal key carries the claim, the session thread does not: two
    /// successive claims of the same PR give two different `unit_key`s (each naming
    /// its own marker) and one identical `unit_thread`, so an ADR-0067 agent session
    /// resumes per PR across review rounds.
    #[test]
    fn the_journal_key_carries_the_claim_but_the_thread_does_not() {
        let h = Harness::new(cfg("acme/widgets"));
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);

        let first = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed");
        // Wind the round down as a finished run does (releasing the marker), leaving
        // the human's word still newer than the bot's — so the PR is claimable again.
        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &first,
            &me(),
        );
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
            "the session thread is the PR, not the claim"
        );
        assert_eq!(units.unit_thread(&first), "acme/widgets#7");
        for (key, unit) in [(&key_a, &first), (&key_b, &second)] {
            assert_eq!(
                afkd_forge::claim::split_claim_key(key),
                Some(("acme/widgets", 7, unit.claim_id))
            );
        }
    }

    #[test]
    fn an_on_claim_failure_is_logged_but_the_claim_proceeds() {
        // `on_claim` runs after a won claim; a failure there is logged and swallowed —
        // the unit is still taken on. Use an `on_claim` the claim itself does not
        // perform (`close`) and fail that stage.
        let mut cfg = cfg("acme/widgets");
        cfg.on_claim = vec![LifecycleAction::Close];
        let (h, sink) = Harness::recording(cfg);
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        h.client.fail("set state");

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("claimed anyway");
        assert_eq!(unit.number, 7);
        assert!(
            sink.text().contains("mock failure"),
            "the on_claim failure was diagnosed"
        );
    }

    #[test]
    fn a_forge_error_during_poll_is_logged_and_swallowed() {
        let (h, sink) = Harness::recording(cfg("acme/widgets"));
        h.client.fail("list pulls");

        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
        assert!(
            sink.text().contains("list pulls"),
            "the forge error names its stage"
        );
    }

    #[test]
    fn an_unresolvable_repo_claims_nothing() {
        // A `repo` with no `owner/name` shape resolves to no repos, so a poll claims
        // nothing rather than panicking.
        let h = Harness::new(cfg("not-a-repo"));
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        assert!(h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .is_none());
    }

    #[test]
    fn a_terminal_lifecycle_failure_is_logged() {
        // A faulting run drives the `on_fail` lifecycle; a transport error there is
        // logged rather than propagated (the unit still winds down cleanly). This is
        // the vendor's `finish` seam, which the spine's scripted double cannot cover.
        let (h, sink) = Harness::recording(cfg("acme/widgets"));
        h.client.add_pull(7, "me", "feature/x");
        let runner = ScriptRunner::new([Signal::Fault("nope".into())]);
        // GitHub's unassign is the dedicated `remove assignees` endpoint.
        h.client.fail("remove assignees");
        let unit = Unit {
            repo: repo(),
            number: 7,
            claim_id: 1,
            head_branch: "feature/x".into(),
            feedback: vec![],
            claimed_as: "me".into(),
            before_comments: Vec::new(),
        };

        h.trigger.run_unit(&runner, &StopToken::new(), &unit, &me());
        assert!(
            sink.text().contains("remove assignees"),
            "the on_fail failure names its stage"
        );
    }

    /// The renewal over the real `renew_marker`: the claim marker is edited **in
    /// place** — same id, a body that still reads as a claim — and the forge's
    /// last-touched stamp moves with it, which is the whole liveness signal.
    #[test]
    fn renewing_a_claim_edits_the_marker_in_place() {
        let h = Harness::new(cfg("acme/widgets"));
        h.client.add_pull(7, "me", "feature/x");
        h.client
            .add_comment_body(7, 9, "me", &afkd_forge::claim::claim_text("me"), 100);
        let unit = Unit {
            repo: repo(),
            number: 7,
            claim_id: 9,
            head_branch: "feature/x".into(),
            feedback: Vec::new(),
            claimed_as: "me".into(),
            before_comments: Vec::new(),
        };

        h.trigger.units().renew_claim(&unit, 3, &Diagnostics::new());

        let renewed = afkd_forge::claim::claim_renewal_text("me", 3);
        assert_eq!(
            h.client.actions(),
            vec![Action::EditComment {
                id: 9,
                body: renewed.clone(),
            }],
            "the marker was not edited by its own id"
        );
        let thread = h
            .client
            .list_issue_comments(&repo(), 7)
            .expect("read the thread");
        assert_eq!(thread.len(), 1, "a renewal minted a second comment");
        assert_eq!(thread[0].id, 9, "the comment id moved");
        assert_eq!(thread[0].body, renewed);
        assert!(
            thread[0].updated_at > thread[0].created_at,
            "the liveness half did not move"
        );
    }
}
