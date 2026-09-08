//! The GitHub **issue** trigger (`github`, ADR-0041): an effectful provider adapter
//! over the forge's shared unit-drive spine ([`UnitTrigger`]).
//!
//! It polls a repository through the mockable [`GithubClient`] seam for issues that
//! are **open** and carry the configured **source label**, claims one with a
//! `[afkd-claim]` marker comment (the post → settle → re-read → decide runs here,
//! before the `afkd/claimed` status label and `on_claim`), and runs it to
//! completion inline before polling again — strictly one issue at a time, no
//! fan-out. Its logic — eligibility, the claim, lifecycle reflection — is
//! unit-tested with **no network** by driving it against
//! [`MockClient`](crate::client::MockClient) and a fake clock.
//!
//! Only the vendor half lives here, as [`GithubIssueUnits`]; the
//! poll/attempt/lifecycle drive around it is `afkd_forge`'s, shared with the other
//! five forge triggers.
//!
//! Work is only ever claimed from the source-labelled, unclaimed set; an issue
//! already carrying `afkd/claimed` is never re-picked (a human's or a crashed
//! run's). To retry such an issue, a human removes the label / re-opens it. With
//! `source_label` unset the label filter is empty, so that set is *every* open
//! issue — the key is what narrows intake.
//!
//! Unlike Gitea there is **no org-wide polling** — a GitHub trigger addresses a
//! single `repo`; a malformed `repo` degrades to a target that claims nothing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use afkd_engine::clock::Clock;
use afkd_engine::step::RunFacts;
use afkd_engine::sync::StopToken;
use afkd_forge::watch::{ClaimMemory, WatchSpec};
use afkd_forge::{ClaimFault, Diagnostics, ForgeUnits, SpineSettings, UnitOutcome, UnitTrigger};

use crate::client::{GithubClient, GithubError, Issue, Repo};
use crate::common::{
    apply_actions, claim_issue, claim_key_for, creds_env, release_stale, renew_marker, unit_key,
    Claimed, CLAIMED_LABEL, ENV_ISSUE_NUMBER, ENV_REPO, ISSUE_DIR, NUMBER_FILE, TASK_FILE,
};
use crate::settings::{GithubConfig, LifecycleAction};

/// One issue taken on as a unit of work.
pub struct Unit {
    repo: Repo,
    number: u64,
    /// The comment id of the `[afkd-claim]` marker this claim holds the issue with
    /// — released at run end, and named by the journal key so a crashed run's
    /// marker can be reaped.
    claim_id: u64,
    title: String,
    body: String,
    /// The login this unit was claimed as — what the mid-run watch tells afkd's own
    /// comments from a human's by. Carried on the unit because the watch is opened
    /// from the spine, which holds no identity; the claim did.
    claimed_as: String,
    /// The comment ids present at claim time: the mid-run watch's baseline, so the
    /// thread the brief was built from is never re-delivered as though it were new.
    before_comments: Vec<u64>,
}

/// The GitHub issue trigger's vendor half: the single-repo target, the source-label
/// intake gate, the claim, and the three lifecycle action lists.
pub struct GithubIssueUnits {
    /// `Arc`, not `Box`: the mid-run watch polls the same forge from its own thread
    /// for the extent of a run, so the client is shared rather than owned outright.
    client: Arc<dyn GithubClient>,
    /// The single repository polled, or `None` when the `repo` setting was
    /// malformed (the trigger then claims nothing rather than panicking).
    repo: Option<Repo>,
    source_label: String,
    on_claim: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
}

/// The GitHub issue trigger: [`GithubIssueUnits`] over the forge's unit-drive spine.
pub type GithubIssueTrigger = UnitTrigger<GithubIssueUnits>;

impl GithubIssueUnits {
    /// The repository to poll this round (the single target, or none).
    fn repos(&self) -> Vec<Repo> {
        self.repo.clone().into_iter().collect()
    }

    /// Whether `issue` is claimable: open and not already `afkd/claimed`. (The
    /// `state`/`labels` filter is also applied server-side, but the mock returns
    /// the seeded set, so the guard is enforced here too.)
    fn eligible(&self, issue: &Issue) -> bool {
        issue.state == "open" && !issue.has_label(CLAIMED_LABEL)
    }
}

impl ForgeUnits for GithubIssueUnits {
    type Client = Box<dyn GithubClient>;
    type Config = GithubConfig;
    type Identity = String;
    type Unit = Unit;
    type Error = GithubError;

    /// The kind label this trigger stamps into a run name (ADR-0050 §5).
    const RUN_KIND: &'static str = "issue";
    const VENDOR: &'static str = "github";

    fn new(client: Box<dyn GithubClient>, cfg: &GithubConfig) -> Self {
        let client: Arc<dyn GithubClient> = Arc::from(client);
        Self {
            client,
            repo: Repo::parse(&cfg.repo),
            source_label: cfg.source_label.clone(),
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

    /// Resolve the authenticated user (the claim identity).
    fn resolve_me(&self) -> Result<String, GithubError> {
        Ok(self.client.current_user()?.login)
    }

    /// Find the first eligible issue in the polled repo and claim it.
    fn try_claim_next(
        &self,
        me: &String,
        diag: &Diagnostics,
        clock: &dyn Clock,
        stop: &StopToken,
    ) -> Result<Option<Unit>, ClaimFault<GithubError>> {
        for repo in self.repos() {
            let issues = self.client.list_issues(&repo, "open", &self.source_label)?;
            for issue in issues {
                if !self.eligible(&issue) {
                    continue;
                }
                match claim_issue(&*self.client, &repo, issue.number, me, clock, stop, diag)? {
                    Claimed::Won(claim_id) => {
                        // The claim is the marker; the label is the status it shows —
                        // and the re-pick gate `eligible` reads, so the trigger adds
                        // it itself rather than trusting an `on_claim` block to.
                        if let Err(e) = self.client.add_label(&repo, issue.number, CLAIMED_LABEL) {
                            diag.err(&e);
                        }
                        // First claim of this issue: on_claim runs now (no run yet, so
                        // neutral facts).
                        if let Err(e) = apply_actions(
                            &*self.client,
                            &repo,
                            issue.number,
                            &self.on_claim,
                            me,
                            &RunFacts::none(),
                        ) {
                            diag.err(&e);
                        }
                        return Ok(Some(Unit {
                            repo,
                            number: issue.number,
                            claim_id,
                            title: issue.title,
                            body: issue.body,
                            claimed_as: me.clone(),
                            // The issue claim path reads no comments, so the watch
                            // establishes its own baseline on its first poll.
                            before_comments: Vec::new(),
                        }));
                    }
                    // Lost the race for this issue; try the next one.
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
    /// delete the crashed run's claim marker, so the issue is re-claimable and its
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

    /// The issue's stable coordinate, `<full-name>#<number>` (ADR-0067): the same
    /// across every claim of the same issue, so an agent session resumes per issue
    /// rather than restarting on each claim. Deliberately **not** the
    /// [`unit_key`](Self::unit_key), which carries the per-claim marker id.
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
                brief_text(&unit.title, &unit.body),
            ),
            (
                PathBuf::from(ISSUE_DIR).join(NUMBER_FILE),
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
                noun: "this issue",
            },
        )))
    }

    /// The terminal lifecycle: `on_done` (clean) or `on_fail` (exhausted). This
    /// trigger has no clarification gate, so the spine's default `classify` never
    /// parks it and the disposition is the original clean/failed pair.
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
        // The claim is over however it ended, so its marker goes — a finished unit
        // must leave no marker to out-order the next claim. Best-effort: a leaked
        // marker ages out after `CLAIM_LIFETIME`.
        if let Err(e) = self.client.delete_comment(&unit.repo, unit.claim_id) {
            diag.err(&e);
        }
        delivered
    }
}

/// The brief written to `task.md`: the title, or the title, a blank line, then the
/// body. The minimal brief, parallel to the Gitea trigger's `brief_text`.
fn brief_text(title: &str, body: &str) -> String {
    if body.trim().is_empty() {
        title.to_string()
    } else {
        format!("{title}\n\n{body}")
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
    use afkd_engine::testutil::{FakeClock, RecordingReporter, RecordingSink, ScriptRunner, Tick};
    use afkd_engine::trigger::Trigger;
    use afkd_forge::brief::framed;
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::TempDir;

    fn cfg(
        repo: &str,
        max_attempts: u32,
        on_claim: Vec<LifecycleAction>,
        on_done: Vec<LifecycleAction>,
        on_fail: Vec<LifecycleAction>,
    ) -> GithubConfig {
        GithubConfig {
            host: "github.com".into(),
            repo: repo.into(),
            token: "PAT".into(),
            source_label: "afkd/ready".into(),
            author_me: false,
            max_attempts,
            poll_interval: DurationSpec::Fixed(Duration::from_secs(30)),
            on_claim,
            on_done,
            on_fail,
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
        trigger: GithubIssueTrigger,
    }
    impl Harness {
        fn new(cfg: GithubConfig, me: &str) -> Self {
            let tmp = TempDir::new().unwrap();
            let client = Arc::new(MockClient::new(me));
            let capture = RecordingSink::shared();
            let recorder = RecordingReporter::shared();
            let trigger = GithubIssueTrigger::new(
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

    /// The second a claim race is staged in, frozen on the mock's post clock so a
    /// rival marker can be placed a known distance either side of our own.
    const T: u64 = 1_700_000_000;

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
            .filter(|c| afkd_forge::claim::is_claim(&c.body))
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
            claimed_as: "me".into(),
            before_comments: Vec::new(),
        }
    }

    // --- Eligibility + the claim ---

    /// The vendor's two constants, which the scripted spine suite cannot speak for:
    /// each trigger names its own vendor word (the scratch diagnostic) and its own
    /// run kind (the ADR-0050 §5 name).
    #[test]
    fn the_units_name_their_vendor_and_kind() {
        assert_eq!(<GithubIssueUnits as ForgeUnits>::VENDOR, "github");
        assert_eq!(<GithubIssueUnits as ForgeUnits>::RUN_KIND, "issue");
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
            .any(|a| matches!(a, Action::AddAssignees { assignees, .. } if assignees == &vec!["me".to_string()])));
        assert!(h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::Label { name, .. } if name == "afkd/claimed")));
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

    /// A human assignee is **not** a rival claimant. An eligible issue a
    /// person already assigned themselves to is claimed and run: nothing in the
    /// claim path reads the assignee set, so the old "am I assigned and is nobody
    /// else?" predicate — which released such an issue on every poll, forever — has
    /// no successor. The human keeps their assignment.
    #[test]
    fn an_issue_with_a_human_assignee_is_still_claimable() {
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

        let unit = h
            .trigger
            .poll(&me(), &settling(), &StopToken::new())
            .expect("no fatal claim verdict")
            .expect("an issue a human is on is still claimable");
        assert_eq!(unit.number, 1);
        // `alice` survived the claim's status write (GitHub's assign is additive).
        assert_eq!(
            h.client.assignees_of(1),
            vec!["alice".to_string(), "me".to_string()]
        );
        // The regression's teeth: nothing released. Under the old predicate the
        // human read as a rival, so the claim removed the label + the bot and the
        // issue was never taken on.
        assert!(
            !h.client.actions().iter().any(|a| matches!(
                a,
                Action::Unlabel { .. }
                    | Action::RemoveAssignees { .. }
                    | Action::DeleteComment { .. }
            )),
            "a won claim releases nothing: {:?}",
            h.client.actions()
        );
        assert!(h.client.has_label(1, "afkd/claimed"), "and shows status");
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
    /// every issue of the repo.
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

    /// The run-end release runs whatever the
    /// terminal moment did, so the next claim of this issue is not out-ordered by a
    /// marker nobody is acting on. Both dispositions are driven — a clean run
    /// (`on_done`) and a faulting one (`on_fail`).
    #[test]
    fn a_finished_unit_leaves_no_claim_marker() {
        for outcome in [Signal::Proceed, Signal::Fault("boom".into())] {
            let h = Harness::new(
                cfg(
                    "acme/widgets",
                    1,
                    vec![],
                    vec![LifecycleAction::Close],
                    vec![LifecycleAction::Unassign],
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
                &ScriptRunner::new([outcome.clone()]),
                &StopToken::new(),
                &unit,
                &me(),
            );
            assert!(
                claim_markers_on(&h, 1).is_empty(),
                "a run ending in {outcome:?} released its marker: {:?}",
                claim_markers_on(&h, 1)
            );
        }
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
    fn failed_run_applies_on_fail_label_remove_by_name_and_unassign() {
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
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);
        let runner = ScriptRunner::new([Signal::Fault("boom".into())]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), &me());

        // on_fail removed the claimed label BY NAME (not the all-clearing path) and
        // removed the bot from the assignees.
        assert!(h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::Unlabel { name, .. } if name == "afkd/claimed")));
        assert!(h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::RemoveAssignees { assignees, .. } if assignees == &vec!["me".to_string()])));
        assert!(!h.client.has_label(1, "afkd/claimed"));
    }

    // --- Env + scratch threading ---

    #[test]
    fn run_env_carries_number_creds_and_writes_the_scratch_number() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let (outcome, facts, _) = h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &unit(4),
            1,
            &ClaimMemory::default(),
        );
        assert_eq!(outcome, UnitOutcome::Clean);
        assert_eq!(facts.outcome, Signal::Proceed);

        let base = &runner.seen()[0];
        // task.md, framed for this issue's own thread, + the issue number
        // sub-location, which is written verbatim.
        assert_eq!(
            std::fs::read_to_string(base.scratch_dir.join(TASK_FILE)).unwrap(),
            framed("github", "issue", &unit_key(&repo(), 4), "T\n\nB")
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

    #[test]
    fn attempt_thread_is_stable_per_unit_and_distinct_across_units() {
        // The pre-run thread (ADR-0067) keys the same conversation across every fire of an
        // issue and separates one issue from another. It is the stable `unit_key`, NOT the
        // run token: two fires on the same unit (n=1, n=2) draw distinct tokens yet the
        // same thread.
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        let runner = ScriptRunner::new([Signal::Proceed, Signal::Proceed]);
        h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &unit(4),
            1,
            &ClaimMemory::default(),
        );
        h.trigger.run_one_attempt(
            &runner,
            &StopToken::new(),
            &unit(4),
            2,
            &ClaimMemory::default(),
        );
        let other = ScriptRunner::new([Signal::Proceed]);
        h.trigger.run_one_attempt(
            &other,
            &StopToken::new(),
            &unit(9),
            1,
            &ClaimMemory::default(),
        );

        let seen = runner.seen();
        assert_eq!(seen[0].thread.as_deref(), Some("acme/widgets#4"));
        assert_eq!(seen[1].thread.as_deref(), Some("acme/widgets#4"));
        assert_ne!(seen[0].run_token, seen[1].run_token);
        assert_eq!(other.seen()[0].thread.as_deref(), Some("acme/widgets#9"));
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
        h.client
            .remove_label(&repo(), 7, CLAIMED_LABEL)
            .expect("drop the re-pick gate");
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
        // poll (Elapsed) -> the claim's settle (Elapsed) -> claim + run; next poll
        // Interrupt.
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
        // A `repo` with no `owner/name` shape resolves to no repos: a poll claims
        // nothing (rather than panicking).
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
        // and the unit is still returned. Use a `close` on_claim the claim itself does
        // not perform and fail that stage.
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
        // An issue whose body is blank writes the title alone as the brief.
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let bare = Unit {
            repo: repo(),
            number: 9,
            claim_id: 1,
            title: "Just a title".into(),
            body: "   ".into(),
            claimed_as: "me".into(),
            before_comments: Vec::new(),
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
                "github",
                "issue",
                &unit_key(&bare.repo, bare.number),
                "Just a title"
            )
        );
    }

    /// The renewal over the real `renew_marker`: the claim marker is edited **in
    /// place** — same id, a body that still reads as a claim — and the forge's
    /// last-touched stamp moves with it, which is the whole liveness signal.
    #[test]
    fn renewing_a_claim_edits_the_marker_in_place() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        h.client
            .add_comment_body(1, 9, "me", &afkd_forge::claim::claim_text("me"), 100);
        let mut unit = unit(1);
        unit.claim_id = 9;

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
            .list_issue_comments(&repo(), 1)
            .expect("read the thread");
        assert_eq!(thread.len(), 1, "a renewal minted a second comment");
        assert_eq!(thread[0].id, 9, "the comment id moved");
        assert_eq!(thread[0].body, renewed);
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
        let claim = afkd_forge::claim::claim_text("me");
        h.client.add_comment_body(1, 9, "me", &claim, 100);
        h.client.fail("edit comment");
        let capture = RecordingSink::shared();
        let mut diag = Diagnostics::new();
        diag.set_sink(Arc::clone(&capture) as Arc<dyn LogSink>);
        let mut unit = unit(1);
        unit.claim_id = 9;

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
}
