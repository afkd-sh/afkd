//! The Gitea **PR-review** trigger (`gitea_pr_review`, ADR-0031 Capability 3): a
//! second effectful provider adapter over the forge's shared unit-drive spine
//! ([`UnitTrigger`]).
//!
//! It polls the bot's own open pull requests through the mockable [`GiteaClient`]
//! seam, treats a PR as eligible when it carries **feedback newer than the bot's
//! last word** (the watermark is the newest of the bot's own comments/reviews —
//! the trigger posts no separate marker; the agent's reply via the `gitea` skill
//! is what advances it), claims one with the same native assignee +
//! `afkd/claimed` claim as the issue trigger, and drives an address/respond/push
//! run, looping across polls until a human merges/closes the PR (a closed PR
//! leaves the `state=open` set and drops out — no special "until closed" case).
//! There is **no `on_done close`** — the human's merge ends the loop.
//!
//! Only the vendor half lives here — the target, the eligibility rule, the claim,
//! the brief and the env vocabulary, as [`GiteaPrUnits`]; the poll/attempt/lifecycle
//! drive around it is `afkd_forge`'s, shared with the other five forge triggers.
//!
//! The watermark/feedback-delta decision is in pure, unit-tested helpers
//! ([`pr_watermark`]/[`pr_has_new_feedback`]/[`pr_feedback_delta`]); all
//! eligibility/claim/lifecycle logic is unit-tested with **no network** by driving
//! the [`MockClient`](crate::client::MockClient) and a fake clock.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::SystemTime;

use afkd_engine::step::RunFacts;
use afkd_forge::{Diagnostics, ForgeUnits, SpineSettings, UnitOutcome, UnitTrigger};

use crate::client::{GiteaClient, GiteaError, IssueComment, Repo, Review};
use crate::common::{
    apply_actions, claim_issue, creds_env, release_claim, render_feedback_section, unit_key,
    FeedbackItem, ENV_PR_BRANCH, ENV_PR_NUMBER, ENV_REPO, NUMBER_FILE, PR_DIR, TASK_FILE,
};
use crate::settings::{GiteaConfig, LifecycleAction};

/// Where the trigger draws PRs from: one repo, or every repo of an org.
enum Target {
    /// A single `owner/name` repository.
    Single(Repo),
    /// Every repository of the named org (resolved each poll).
    Org(String),
}

/// One PR taken on as a unit of work.
pub struct Unit {
    repo: Repo,
    number: u64,
    head_branch: String,
    /// The human-feedback delta delivered in this run's brief (oldest-first),
    /// each item carrying its author so the brief reads as a thread with speakers.
    feedback: Vec<FeedbackItem>,
}

/// The Gitea PR-review trigger's vendor half: the target, the `author_me` filter,
/// the claim, and the three lifecycle action lists.
pub struct GiteaPrUnits {
    client: Box<dyn GiteaClient>,
    target: Target,
    /// Restrict to the bot's own PRs (the `author_me` flag).
    author_me: bool,
    on_claim: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
}

/// The Gitea PR-review trigger: [`GiteaPrUnits`] over the forge's unit-drive spine.
pub type GiteaPrReviewTrigger = UnitTrigger<GiteaPrUnits>;

impl GiteaPrUnits {
    /// The repositories to poll this round (one, or the org's current set).
    fn repos(&self) -> Result<Vec<Repo>, GiteaError> {
        match &self.target {
            Target::Single(repo) => Ok(vec![repo.clone()]),
            Target::Org(org) if org.is_empty() => Ok(Vec::new()),
            Target::Org(org) => self.client.org_repos(org),
        }
    }
}

impl ForgeUnits for GiteaPrUnits {
    type Client = Box<dyn GiteaClient>;
    type Config = GiteaConfig;
    type Identity = String;
    type Unit = Unit;
    type Error = GiteaError;

    /// The kind label this trigger stamps into a run name (ADR-0050 §5).
    const RUN_KIND: &'static str = "pr";
    const VENDOR: &'static str = "gitea";

    fn new(client: Box<dyn GiteaClient>, cfg: &GiteaConfig) -> Self {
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
            author_me: cfg.author_me,
            on_claim: cfg.on_claim.clone(),
            on_done: cfg.on_done.clone(),
            on_fail: cfg.on_fail.clone(),
        }
    }

    fn spine(cfg: &GiteaConfig) -> SpineSettings {
        SpineSettings {
            poll_interval: cfg.poll_interval,
            max_attempts: cfg.max_attempts,
            creds_env: creds_env(cfg),
        }
    }

    /// Resolve the authenticated user (the claim identity + `author_me` filter).
    fn resolve_me(&self) -> Result<String, GiteaError> {
        Ok(self.client.current_user()?.login)
    }

    /// Claim the next PR with feedback newer than the bot's last word.
    fn try_claim_next(&self, me: &String, diag: &Diagnostics) -> Result<Option<Unit>, GiteaError> {
        for repo in self.repos()? {
            for pr in self.client.list_open_pulls(&repo)? {
                if self.author_me && pr.user.login != *me {
                    continue;
                }
                let comments = self.client.list_issue_comments(&repo, pr.number)?;
                let reviews = self.client.list_pull_reviews(&repo, pr.number)?;
                if !pr_has_new_feedback(&comments, &reviews, me) {
                    continue;
                }
                if claim_issue(&*self.client, &repo, pr.number, me)? {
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
                        head_branch: pr.head_branch,
                        feedback: pr_feedback_delta(&comments, &reviews, me),
                    }));
                }
            }
        }
        Ok(None)
    }

    /// Remove the `afkd/claimed` label + unassign on the remote so the unit is retried
    /// from the top. A key whose repo half has no `owner/name` shape is left in the
    /// journal to retry.
    fn release_stale_claim(&self, location: &str, number: u64, _me: &String) -> bool {
        match Repo::parse(location) {
            Some(repo) => {
                release_claim(&*self.client, &repo, number);
                true
            }
            None => false,
        }
    }

    fn unit_key(&self, unit: &Unit) -> String {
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
                brief_text(unit.number, &unit.feedback),
            ),
            (
                PathBuf::from(PR_DIR).join(NUMBER_FILE),
                unit.number.to_string(),
            ),
        ]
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
    ) {
        let actions = match outcome {
            UnitOutcome::Clean => &self.on_done,
            UnitOutcome::NeedsInput | UnitOutcome::Failed => &self.on_fail,
        };
        if let Err(e) = apply_actions(&*self.client, &unit.repo, unit.number, actions, me, facts) {
            diag.err(&e);
        }
    }
}

// --- Pure watermark/feedback helpers (no seam). ------------------------------

/// The watermark: the newest timestamp among the bot's **own** comments
/// (`updated_at`) and reviews (`submitted_at`). `None` when the bot has said
/// nothing yet — every human comment then counts as new feedback (first round).
pub fn pr_watermark(comments: &[IssueComment], reviews: &[Review], me: &str) -> Option<SystemTime> {
    comments
        .iter()
        .filter(|c| c.user.login == me)
        .map(|c| c.updated_at)
        .chain(
            reviews
                .iter()
                .filter(|r| r.user.login == me)
                .map(|r| r.submitted_at),
        )
        .max()
}

/// The human-feedback delta to deliver this run: others' comments/reviews with a
/// timestamp strictly after the watermark (or all of them, first round), each
/// carrying its author, **oldest-first** so a review thread reads chronologically.
/// A review still collapses to its id — recovering the reviewer's prose is a
/// separate concern — but it gains the reviewer's name from the same filter site.
pub fn pr_feedback_delta(
    comments: &[IssueComment],
    reviews: &[Review],
    me: &str,
) -> Vec<FeedbackItem> {
    let watermark = pr_watermark(comments, reviews, me);
    let after = |t: SystemTime| watermark.is_none_or(|w| t > w);
    let mut items: Vec<(SystemTime, FeedbackItem)> = Vec::new();
    for c in comments {
        if c.user.login != me && after(c.updated_at) {
            items.push((
                c.updated_at,
                FeedbackItem {
                    author: c.user.login.clone(),
                    body: c.body.clone(),
                },
            ));
        }
    }
    for r in reviews {
        if r.user.login != me && after(r.submitted_at) {
            items.push((
                r.submitted_at,
                FeedbackItem {
                    author: r.user.login.clone(),
                    body: format!("(review {})", r.id),
                },
            ));
        }
    }
    items.sort_by_key(|(t, _)| *t);
    items.into_iter().map(|(_, item)| item).collect()
}

/// Whether a PR carries human feedback newer than the bot's last word.
pub fn pr_has_new_feedback(comments: &[IssueComment], reviews: &[Review], me: &str) -> bool {
    !pr_feedback_delta(comments, reviews, me).is_empty()
}

/// The brief written to `task.md`: a header naming the PR, then the feedback delta
/// (oldest-first, each line attributed to its author). Empty feedback (claimed
/// mid-race) still writes the header.
fn brief_text(number: u64, feedback: &[FeedbackItem]) -> String {
    let mut s = format!("Address review feedback on PR #{number}.");
    s.push_str(&render_feedback_section("New feedback", feedback));
    s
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
    use crate::client::{Action, MockClient, User};
    use afkd_config::DurationSpec;
    use afkd_engine::log::LogSink;
    use afkd_engine::signal::Signal;
    use afkd_engine::sync::StopToken;
    use afkd_engine::testutil::{FakeClock, RecordingSink, ScriptRunner, Tick};
    use afkd_engine::trigger::Trigger;
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};
    use tempfile::TempDir;

    fn cfg(repo: &str) -> GiteaConfig {
        GiteaConfig {
            base_url: "https://gitea.example.com".into(),
            repo: repo.into(),
            org: String::new(),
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
            on_needs_input: vec![],
            discuss_with: None,
        }
    }

    /// The claim identity every test drives with (the spine takes it by reference).
    fn me() -> String {
        "me".to_string()
    }

    struct Harness {
        _tmp: TempDir,
        client: Arc<MockClient>,
        trigger: GiteaPrReviewTrigger,
    }
    impl Harness {
        fn new(cfg: GiteaConfig) -> Self {
            Self::recording(cfg).0
        }

        /// The harness plus the sink its trigger's diagnostics route into — installed
        /// at construction, since the spine's sink is private behind `with_sink`.
        fn recording(cfg: GiteaConfig) -> (Self, Arc<RecordingSink>) {
            let tmp = TempDir::new().unwrap();
            let client = Arc::new(MockClient::new("me"));
            let sink = RecordingSink::shared();
            let trigger = GiteaPrReviewTrigger::new(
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

    fn comment(id: u64, author: &str, secs: u64) -> IssueComment {
        IssueComment {
            id,
            body: format!("comment {id}"),
            user: User {
                login: author.into(),
            },
            updated_at: UNIX_EPOCH + Duration::from_secs(secs),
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

    fn review(id: u64, author: &str, secs: u64) -> Review {
        Review {
            id,
            user: User {
                login: author.into(),
            },
            submitted_at: UNIX_EPOCH + Duration::from_secs(secs),
        }
    }

    // --- Pure helpers ---

    #[test]
    fn watermark_is_the_newest_of_the_bots_own_comments_and_reviews() {
        let comments = [comment(1, "human", 100), comment(2, "me", 200)];
        let reviews = [review(3, "me", 150), review(4, "human", 250)];
        // The bot's own newest is the comment at t=200.
        assert_eq!(
            pr_watermark(&comments, &reviews, "me"),
            Some(UNIX_EPOCH + Duration::from_secs(200))
        );
        // With nothing said by the bot, there is no watermark.
        assert_eq!(pr_watermark(&[comment(1, "human", 100)], &[], "me"), None);
    }

    #[test]
    fn new_feedback_only_after_the_bots_last_word() {
        // bot@200; a human comment at 300 is new, one at 150 is already addressed.
        let comments = [
            comment(1, "human", 150),
            comment(2, "me", 200),
            comment(3, "human", 300),
        ];
        assert!(pr_has_new_feedback(&comments, &[], "me"));
        let delta = pr_feedback_delta(&comments, &[], "me");
        assert_eq!(bodies(&delta), vec!["comment 3".to_string()]);

        // No human comment newer than the bot's last word ⇒ idle.
        let addressed = [comment(1, "human", 150), comment(2, "me", 200)];
        assert!(!pr_has_new_feedback(&addressed, &[], "me"));
    }

    #[test]
    fn feedback_delta_is_oldest_first_and_excludes_the_bots_own() {
        let comments = [
            comment(2, "human", 300),
            comment(1, "human", 100),
            comment(9, "me", 50),
        ];
        let reviews = [review(5, "human", 200)];
        let delta = pr_feedback_delta(&comments, &reviews, "me");
        // Oldest-first across comments + reviews; the bot's own comment is dropped.
        assert_eq!(
            bodies(&delta),
            vec![
                "comment 1".to_string(),
                "(review 5)".to_string(),
                "comment 2".to_string(),
            ]
        );
    }

    #[test]
    fn first_round_keeps_all_human_feedback() {
        // No prior bot comment: every human comment is new.
        let comments = [comment(1, "human", 100), comment(2, "human", 200)];
        let delta = pr_feedback_delta(&comments, &[], "me");
        assert_eq!(
            bodies(&delta),
            vec!["comment 1".to_string(), "comment 2".to_string()]
        );
    }

    /// Two distinct humans in one thread, out of order, with the bot interleaved:
    /// the delta keeps each speaker's name attached to their own body, stays
    /// oldest-first, and still excludes the bot's own word.
    #[test]
    fn the_feedback_delta_carries_each_comments_author() {
        let comments = [
            comment(2, "bob", 300),
            comment(9, "me", 50),
            comment(1, "alice", 100),
        ];
        let reviews = [review(5, "carol", 200)];
        let delta = pr_feedback_delta(&comments, &reviews, "me");
        assert_eq!(authors(&delta), vec!["alice", "carol", "bob"]);
        assert_eq!(
            bodies(&delta),
            vec!["comment 1", "(review 5)", "comment 2"],
            "each author keeps their own body"
        );
        assert!(!authors(&delta).contains(&"me".to_string()));
    }

    /// The vendor's two constants, which the scripted spine suite cannot speak for:
    /// each trigger names its own vendor word (the scratch diagnostic) and its own
    /// run kind (the ADR-0050 §5 name).
    #[test]
    fn the_units_name_their_vendor_and_kind() {
        assert_eq!(<GiteaPrUnits as ForgeUnits>::VENDOR, "gitea");
        assert_eq!(<GiteaPrUnits as ForgeUnits>::RUN_KIND, "pr");
    }

    /// The brief a two-human thread produces: each line is attributed by name, over
    /// a multi-line body with trailing whitespace and non-ASCII text — the shapes a
    /// real review thread carries.
    #[test]
    fn the_brief_attributes_each_comment_to_its_author() {
        let h = Harness::new(cfg("acme/widgets"));
        let runner = ScriptRunner::new([Signal::Proceed]);
        let unit = Unit {
            repo: repo(),
            number: 7,
            head_branch: "feature/x".into(),
            feedback: vec![
                FeedbackItem {
                    author: "alice".into(),
                    body: "this breaks the retry path when the token expires\n\n    let x = 1;\n  "
                        .into(),
                },
                FeedbackItem {
                    author: "bob-döner".into(),
                    body: "disagree — the retry path already handles that, see #412".into(),
                },
            ],
        };
        h.trigger
            .run_one_attempt(&runner, &StopToken::new(), &unit, 1);

        let brief = std::fs::read_to_string(runner.seen()[0].scratch_dir.join(TASK_FILE)).unwrap();
        assert_eq!(
            brief,
            "Address review feedback on PR #7.\n\n## New feedback\n\
             \n**alice:** this breaks the retry path when the token expires\n\n    let x = 1;\n\
             \n**bob-döner:** disagree — the retry path already handles that, see #412\n"
        );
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

        let unit = h.trigger.poll(&me()).expect("claimed");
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
        assert!(h.trigger.poll(&me()).is_none());
    }

    #[test]
    fn a_merged_or_closed_pr_drops_out_of_the_open_set() {
        // Modelled by the PR simply not being in `list_open_pulls`: a poll over an
        // empty open set claims nothing (no special "until closed" case).
        let h = Harness::new(cfg("acme/widgets"));
        assert!(h.trigger.poll(&me()).is_none());
    }

    // --- Run threading + terminal lifecycle ---

    #[test]
    fn run_env_carries_pr_number_and_branch_and_writes_the_feedback_brief() {
        let h = Harness::new(cfg("acme/widgets"));
        let runner = ScriptRunner::new([Signal::Proceed]);
        let unit = Unit {
            repo: repo(),
            number: 7,
            head_branch: "feature/x".into(),
            feedback: vec![FeedbackItem {
                author: "alice".into(),
                body: "please rename the flag".into(),
            }],
        };
        h.trigger
            .run_one_attempt(&runner, &StopToken::new(), &unit, 1);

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
            head_branch: "feature/x".into(),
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
    fn drive_claims_and_runs_one_pr_end_to_end() {
        let h = Harness::new(cfg("acme/widgets"));
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        let runner = ScriptRunner::new([Signal::Proceed]);
        let clock = FakeClock::interrupting([Tick::Elapsed]);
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
        assert!(h.trigger.poll(&me()).is_none());
        assert!(
            h.client.actions().is_empty(),
            "a filtered-out PR is never claimed"
        );
    }

    #[test]
    fn a_lost_claim_releases_and_claims_no_unit() {
        // A rival overwrites our assignee between the claim PATCH and the re-read, so
        // `claim_issue` loses the race: the poll returns no unit and the claim is
        // released (the `afkd/claimed` label is removed by id — the Unlabel action).
        let h = Harness::new(cfg("acme/widgets"));
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        h.client.rival_claims_next("rival");

        assert!(h.trigger.poll(&me()).is_none());
        assert!(
            h.client
                .actions()
                .iter()
                .any(|a| matches!(a, Action::Unlabel { .. })),
            "a lost claim releases the claimed label by id"
        );
    }

    #[test]
    fn an_on_claim_failure_is_logged_but_the_claim_proceeds() {
        // `on_claim` runs after a won claim; a failure there is logged and swallowed —
        // the unit is still taken on (the claim is not rolled back). Use an `on_claim`
        // the claim itself does not perform (`close`) and fail that stage.
        let mut cfg = cfg("acme/widgets");
        cfg.on_claim = vec![LifecycleAction::Close];
        let (h, sink) = Harness::recording(cfg);
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        h.client.fail("set state");

        let unit = h.trigger.poll(&me()).expect("claimed anyway");
        assert_eq!(unit.number, 7);
        assert!(
            sink.text().contains("mock failure"),
            "the on_claim failure was diagnosed"
        );
    }

    #[test]
    fn a_forge_error_during_poll_is_logged_and_swallowed() {
        // A transport failure while listing pulls surfaces from `try_claim_next` as
        // an `Err`; `poll` logs it with its stage and returns `None` (no fire).
        let (h, sink) = Harness::recording(cfg("acme/widgets"));
        h.client.fail("list pulls");

        assert!(h.trigger.poll(&me()).is_none());
        assert!(
            sink.text().contains("list pulls"),
            "the forge error names its stage"
        );
    }

    #[test]
    fn an_org_target_resolves_repos_each_poll() {
        // An `org` config resolves its repos through `org_repos` every poll; a PR in
        // one of them is claimed exactly as a single-repo target would be.
        let mut cfg = cfg("");
        cfg.org = "acme".into();
        let h = Harness::new(cfg);
        h.client.set_org_repos("acme", &[repo()]);
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);

        let unit = h.trigger.poll(&me()).expect("claimed from org");
        assert_eq!(unit.repo, repo());
    }

    #[test]
    fn an_unresolvable_single_target_claims_nothing() {
        // A `repo` with no `owner/name` shape and no `org` degrades to an empty org
        // target, so a poll resolves no repos and claims nothing.
        let h = Harness::new(cfg("not-a-repo"));
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        assert!(h.trigger.poll(&me()).is_none());
    }

    #[test]
    fn a_terminal_lifecycle_failure_is_logged() {
        // A faulting run drives the `on_fail` lifecycle; a transport error there is
        // logged rather than propagated (the unit still winds down cleanly). This is
        // the vendor's `finish` seam, which the spine's scripted double cannot cover.
        let (h, sink) = Harness::recording(cfg("acme/widgets"));
        h.client.add_pull(7, "me", "feature/x");
        let runner = ScriptRunner::new([Signal::Fault("nope".into())]);
        h.client.fail("patch assignees");
        let unit = Unit {
            repo: repo(),
            number: 7,
            head_branch: "feature/x".into(),
            feedback: vec![],
        };

        h.trigger.run_unit(&runner, &StopToken::new(), &unit, &me());
        assert!(
            sink.text().contains("patch assignees"),
            "the on_fail failure names its stage"
        );
    }
}
