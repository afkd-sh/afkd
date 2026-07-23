//! The Gitea **PR-review** trigger (`gitea_pr_review`, ADR-0031 Capability 3): a
//! second effectful provider adapter implementing the engine's unchanged
//! [`Trigger`] seam.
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
//! The watermark/feedback-delta decision is in pure, unit-tested helpers
//! ([`pr_watermark`]/[`pr_has_new_feedback`]/[`pr_feedback_delta`]); all
//! eligibility/claim/lifecycle logic is unit-tested with **no network** by driving
//! the [`MockClient`](crate::client::MockClient) and a fake clock.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use afkd_config::DurationSpec;
use afkd_engine::claimjournal::ClaimTracker;
use afkd_engine::clock::Clock;
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::fire::FireGate;
use afkd_engine::log::{stdio_sink, JsonlTraceSink, LogSink, LogStream, RunFileTee};
use afkd_engine::logclock::{EpochLogClock, LogClock};
use afkd_engine::report::ReportHandle;
use afkd_engine::signal::Signal;
use afkd_engine::step::{RunFacts, StepsRunner};
use afkd_engine::sync::StopToken;
use afkd_engine::trigger::{drive_poll_loop, Trigger};

use crate::client::{GiteaClient, GiteaError, IssueComment, Repo, Review};
use crate::common::{
    apply_actions, claim_issue, creds_env, panic_message, release_claim, render_feedback_section,
    unit_key, unit_run_name, FeedbackItem, RunFileLog, ENV_PR_BRANCH, ENV_PR_NUMBER, ENV_REPO,
    NUMBER_FILE, PR_DIR, TASK_FILE,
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
struct Unit {
    repo: Repo,
    number: u64,
    head_branch: String,
    /// The human-feedback delta delivered in this run's brief (oldest-first),
    /// each item carrying its author so the brief reads as a thread with speakers.
    feedback: Vec<FeedbackItem>,
}

/// The Gitea PR-review trigger.
pub struct GiteaPrReviewTrigger {
    client: Box<dyn GiteaClient>,
    target: Target,
    /// Restrict to the bot's own PRs (the `author_me` flag).
    author_me: bool,
    poll_interval: DurationSpec,
    max_attempts: u32,
    on_claim: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
    scratch_root: PathBuf,
    working_dir: PathBuf,
    creds_env: BTreeMap<String, String>,
    sink: Arc<dyn LogSink>,
    report: ReportHandle,
    /// The civil-time clock the per-attempt run names are minted against (ADR-0050 §5).
    naming_clock: Arc<dyn LogClock>,
    /// The per-service file-log tee each attempt's `run.log` is installed into (§4).
    run_log: Option<Arc<RunFileTee>>,
    /// The per-service trace sink each attempt's `trace.jsonl` is armed on (ADR-0068),
    /// the vendor-seam sibling of `run_log`.
    trace_sink: Option<Arc<JsonlTraceSink>>,
    /// The operator force-fire gate (`[t]`): a `request` wakes the poll wait for an
    /// immediate forced poll (a unit runs iff one is eligible right then).
    gate: FireGate,
    /// The claim journal binding (ADR-0059): records a unit in-flight when claimed and
    /// clears it when the fire completes, so a crash mid-fire is recoverable. `None` off
    /// the headless run path (interactive/`validate`/`doctor`), where no reaping happens.
    claim_journal: Option<ClaimTracker>,
}

/// The kind label this trigger stamps into a run name (ADR-0050 §5).
const RUN_KIND: &str = "pr";

impl GiteaPrReviewTrigger {
    /// Build a trigger for `cfg`, talking to Gitea through `client`.
    pub fn new(
        client: Box<dyn GiteaClient>,
        cfg: &GiteaConfig,
        working_dir: impl Into<PathBuf>,
        scratch_root: impl Into<PathBuf>,
    ) -> Self {
        let target = if !cfg.org.is_empty() {
            Target::Org(cfg.org.clone())
        } else {
            match Repo::parse(&cfg.repo) {
                Some(repo) => Target::Single(repo),
                None => Target::Org(String::new()),
            }
        };
        Self {
            client,
            target,
            author_me: cfg.author_me,
            poll_interval: cfg.poll_interval,
            max_attempts: cfg.max_attempts.max(1),
            on_claim: cfg.on_claim.clone(),
            on_done: cfg.on_done.clone(),
            on_fail: cfg.on_fail.clone(),
            scratch_root: scratch_root.into(),
            working_dir: working_dir.into(),
            creds_env: creds_env(cfg),
            sink: stdio_sink(),
            report: ReportHandle::noop(),
            naming_clock: Arc::new(EpochLogClock),
            run_log: None,
            trace_sink: None,
            gate: FireGate::new(),
            claim_journal: None,
        }
    }

    /// Route this trigger's own diagnostics into `sink`.
    pub fn with_sink(mut self, sink: Arc<dyn LogSink>) -> Self {
        self.sink = sink;
        self
    }

    /// Bind the claim journal (ADR-0059) so the trigger records its claimed units and,
    /// at its first poll, releases a crashed previous run's leftover claims.
    pub fn with_claim_journal(mut self, tracker: Option<ClaimTracker>) -> Self {
        self.claim_journal = tracker;
        self
    }

    /// Release a crashed previous run's leftover claims (ADR-0059): for each in-flight
    /// `unit_key` the journal remembers, remove the `afkd/claimed` label + unassign on
    /// the remote so the unit is retried from the top, then clear the journal entry.
    /// Runs once at the top of `drive` (release-and-retry). Best-effort: a failed
    /// release leaves the entry to retry on the next arm.
    fn reap_stale_claims(&self) {
        let Some(tracker) = &self.claim_journal else {
            return;
        };
        for key in tracker.in_flight() {
            let Some((full_name, number)) = afkd_engine::claimjournal::split_unit_key(&key) else {
                // An unparseable key cannot be released; drop it so it is not retried.
                tracker.release(&key);
                continue;
            };
            if let Some(repo) = Repo::parse(full_name) {
                release_claim(&*self.client, &repo, number);
                self.diagnose(&format!(
                    "afkd: released a stale claim on {key} left by a previous run"
                ));
                tracker.release(&key);
            }
        }
    }

    /// Set the civil-time clock the per-attempt run names are minted against
    /// (ADR-0050 §5): the shared [`SystemLogClock`] in production, a fixed clock in
    /// tests.
    pub fn with_naming_clock(mut self, clock: Arc<dyn LogClock>) -> Self {
        self.naming_clock = clock;
        self
    }

    /// Set the per-service file-log tee each attempt's `run.log` is installed into
    /// (ADR-0050 §4).
    pub fn with_run_log(mut self, run_log: Option<Arc<RunFileTee>>) -> Self {
        self.run_log = run_log;
        self
    }

    /// Set the per-service trace sink each attempt's `trace.jsonl` is armed on (ADR-0068).
    pub fn with_trace_sink(mut self, trace_sink: Option<Arc<JsonlTraceSink>>) -> Self {
        self.trace_sink = trace_sink;
        self
    }

    /// Raise this trigger's own diagnostics as non-fire `service_error` signals.
    pub fn with_report(mut self, report: ReportHandle) -> Self {
        self.report = report;
        self
    }

    fn diagnose(&self, msg: &str) {
        self.sink
            .write_line(LogStream::Stderr, format!("{msg}\n").as_bytes());
        self.report.service_error(msg);
    }

    fn log_err(&self, err: &GiteaError) {
        self.diagnose(&format!("afkd: {err}"));
    }

    /// Resolve the authenticated user (the claim identity + `author_me` filter),
    /// logging on failure. Called lazily once at drive start.
    fn resolve_me(&self) -> Option<String> {
        match self.client.current_user() {
            Ok(user) => Some(user.login),
            Err(e) => {
                self.log_err(&e);
                None
            }
        }
    }

    fn repos(&self) -> Result<Vec<Repo>, GiteaError> {
        match &self.target {
            Target::Single(repo) => Ok(vec![repo.clone()]),
            Target::Org(org) if org.is_empty() => Ok(Vec::new()),
            Target::Org(org) => self.client.org_repos(org),
        }
    }

    /// One poll's bookkeeping: claim the next PR with new feedback. Forge failures
    /// are logged with their stage and swallowed.
    fn poll(&self, me: &str) -> Option<Unit> {
        match self.try_claim_next(me) {
            Ok(unit) => unit,
            Err(e) => {
                self.log_err(&e);
                None
            }
        }
    }

    fn try_claim_next(&self, me: &str) -> Result<Option<Unit>, GiteaError> {
        for repo in self.repos()? {
            for pr in self.client.list_open_pulls(&repo)? {
                if self.author_me && pr.user.login != me {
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
                        self.log_err(&e);
                    }
                    // Record the claim in-flight (ADR-0059) BEFORE running, so a crash
                    // mid-fire leaves a journal entry the next start releases + retries.
                    if let Some(tracker) = &self.claim_journal {
                        tracker.claim(&unit_key(&repo, pr.number));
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

    /// Run one unit. A caught panic is surfaced as a non-fire diagnostic so the
    /// serial poll loop keeps going, exactly as the issue trigger's `run_unit`.
    fn run_unit(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
        me: &str,
    ) -> bool {
        let outcome = {
            let _recover = afkd_engine::recover::RecoveryScope::enter();
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.run_unit_inner(runner, stop, unit, me)
            }))
        };
        let did_work = match outcome {
            Ok(did_work) => did_work,
            Err(payload) => {
                self.diagnose(&format!(
                    "afkd: unit panicked during run/wind-down: {}",
                    panic_message(payload.as_ref())
                ));
                // A caught panic is not work: take the interval, do not re-poll.
                false
            }
        };
        // The fire completed (success, failure, or a caught panic): the process is no
        // longer in-flight on this unit, so clear its journal entry (ADR-0059). Whatever
        // claim state remains on the remote is now intentional, not an abandoned claim.
        if let Some(tracker) = &self.claim_journal {
            tracker.release(&unit_key(&unit.repo, unit.number));
        }
        did_work
    }

    /// The unit body: attempts until clean or exhausted, then the terminal
    /// lifecycle. There is no `on_done close` here — a human's merge ends the
    /// loop by dropping the PR from the `state=open` set. Returns whether the run
    /// **did work** (a clean run; an exhausted failure does not).
    fn run_unit_inner(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
        me: &str,
    ) -> bool {
        let facts = self.run_attempts(runner, stop, unit);
        let clean = facts.succeeded();
        // The fire is over (timed by the runner's own span). The last attempt's `facts`
        // ride into the terminal dispatch.
        let actions = if clean { &self.on_done } else { &self.on_fail };
        if let Err(e) = apply_actions(&*self.client, &unit.repo, unit.number, actions, me, &facts) {
            self.log_err(&e);
        }
        // A clean run did work (re-poll now); an exhausted failure did not.
        clean
    }

    /// Run up to `max_attempts` attempts, returning the [`RunFacts`] of the first
    /// clean run, or of the final failed attempt on exhaustion. `facts.succeeded()`
    /// is the clean/fail discriminator the terminal dispatch reads.
    fn run_attempts(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
    ) -> RunFacts {
        let mut last = RunFacts::none();
        for n in 1..=self.max_attempts {
            let facts = self.run_one_attempt(runner, stop, unit, n);
            match facts.outcome {
                Signal::Proceed | Signal::Break => return facts,
                Signal::Fault(_) => last = facts,
            }
        }
        last
    }

    /// Prepare a fresh per-unit-attempt scratch directory (feedback brief + PR
    /// number), then run the service workflow once against it. The PR number +
    /// head branch are threaded so a prompted `git fetch`/checkout reconstructs
    /// the branch (no engine seam).
    fn run_one_attempt(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
        n: u32,
    ) -> RunFacts {
        // Mint the §5 run name (`…-pr-<number>-<attempt>`) once, shared by the dir and
        // the run token; `unit_key` stays the claim identity, untouched (§6a).
        let name = unit_run_name(
            &*self.naming_clock,
            &self.scratch_root,
            RUN_KIND,
            unit.number.to_string(),
            n,
        );
        let scratch = self.prepare_scratch(unit, &name);
        let _run_log = RunFileLog::open(
            self.run_log.as_ref(),
            self.trace_sink.as_ref(),
            &self.scratch_root,
            &name,
        );
        let token = RunToken::new(name);
        let mut ctx = RunContext::new(self.working_dir.clone(), &scratch, token);
        ctx.extra_env = self.creds_env.clone();
        ctx.extra_env
            .insert(ENV_REPO.to_string(), unit.repo.full_name());
        ctx.extra_env
            .insert(ENV_PR_NUMBER.to_string(), unit.number.to_string());
        ctx.extra_env
            .insert(ENV_PR_BRANCH.to_string(), unit.head_branch.clone());
        // Stamp the stable claimed-unit thread (ADR-0067): the `unit_key`
        // (`<full-name>#<number>`) is stable across every fire of this PR and
        // distinct across units.
        ctx.thread = Some(unit_key(&unit.repo, unit.number));
        // `AFKD_SCRATCH_DIR` is exported centrally by `ServiceRunner::context_for`
        // for every trigger kind (ADR-0050 §5), so the vendor path no longer sets it.
        ctx = ctx.with_stop(stop.clone());
        runner.run_once_facts(&ctx)
    }

    fn prepare_scratch(&self, unit: &Unit, name: &str) -> PathBuf {
        let dir = self.scratch_root.join(name);
        let pr_dir = dir.join(PR_DIR);
        if let Err(e) = std::fs::create_dir_all(&pr_dir)
            .and_then(|()| {
                std::fs::write(dir.join(TASK_FILE), brief_text(unit.number, &unit.feedback))
            })
            .and_then(|()| std::fs::write(pr_dir.join(NUMBER_FILE), unit.number.to_string()))
        {
            let key = unit_key(&unit.repo, unit.number);
            self.diagnose(&format!(
                "afkd: gitea could not prepare scratch for {key}: {e}"
            ));
        }
        dir
    }
}

impl Trigger for GiteaPrReviewTrigger {
    fn drive(&self, runner: &(dyn StepsRunner + Sync), clock: &dyn Clock, stop: &StopToken) {
        let mut me: Option<String> = None;
        // Whether the one-time stale-claim reap has run this `drive` (ADR-0059): it
        // needs `me` and the network, so it rides the first successful poll tick, once.
        let mut reaped = false;
        // Strictly serial: each poll claims at most one PR and runs it to completion
        // inline before the next `wait` (no fan-out). `drive_poll_loop` owns the cadence —
        // a poll that ran a unit to a clean finish re-polls immediately, an empty poll or
        // an exhausted failure takes the jittered interval. A native tick and an operator
        // `[t]` force-fire both poll now (a forced fire is an immediate poll).
        drive_poll_loop(
            &self.gate,
            clock,
            stop,
            &self.poll_interval,
            &self.report,
            || {
                if me.is_none() {
                    me = self.resolve_me();
                }
                // Claim identity not resolved yet: take the interval and retry next beat.
                let Some(me) = me.clone() else {
                    return false;
                };
                // Release a crashed previous run's leftover claims once, before the first
                // real poll, so they are retried (ADR-0059). The journal's frozen victim
                // snapshot means this never touches a live claim.
                if !reaped {
                    self.reap_stale_claims();
                    reaped = true;
                }
                let unit = self.poll(&me);
                match unit {
                    Some(unit) => self.run_unit(runner, stop, &unit, &me),
                    None => false,
                }
            },
        );
    }

    fn fire(&self) {
        self.gate.request();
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

    use super::*;
    use crate::client::{Action, MockClient, User};
    use crate::common::lock;
    use afkd_engine::clock::WaitOutcome;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::{Duration, Instant, UNIX_EPOCH};
    use tempfile::TempDir;

    struct StepClock {
        ticks: Mutex<VecDeque<WaitOutcome>>,
    }
    impl StepClock {
        fn new(ticks: impl IntoIterator<Item = WaitOutcome>) -> Self {
            Self {
                ticks: Mutex::new(ticks.into_iter().collect()),
            }
        }
    }
    impl Clock for StepClock {
        fn now(&self) -> Instant {
            Instant::now()
        }
        fn wait(&self, _dur: Duration, _stop: &StopToken) -> WaitOutcome {
            lock(&self.ticks)
                .pop_front()
                .unwrap_or(WaitOutcome::Interrupted)
        }
    }

    struct ScriptRunner {
        signals: Mutex<VecDeque<Signal>>,
        seen: Mutex<Vec<RunContext>>,
    }
    impl ScriptRunner {
        fn new(signals: impl IntoIterator<Item = Signal>) -> Self {
            Self {
                signals: Mutex::new(signals.into_iter().collect()),
                seen: Mutex::new(Vec::new()),
            }
        }
        fn seen(&self) -> Vec<RunContext> {
            lock(&self.seen).clone()
        }
    }
    impl StepsRunner for ScriptRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            lock(&self.seen).push(base.clone());
            lock(&self.signals).pop_front().unwrap_or(Signal::Proceed)
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
        }
    }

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

    struct Harness {
        _tmp: TempDir,
        client: Arc<MockClient>,
        trigger: GiteaPrReviewTrigger,
    }
    impl Harness {
        fn new(cfg: GiteaConfig, me: &str) -> Self {
            let tmp = TempDir::new().unwrap();
            let client = Arc::new(MockClient::new(me));
            let trigger = GiteaPrReviewTrigger::new(
                Box::new(Arc::clone(&client)),
                &cfg,
                tmp.path().join("work"),
                tmp.path().join("scratch"),
            );
            Self {
                _tmp: tmp,
                client,
                trigger,
            }
        }
    }

    /// A capturing [`LogSink`] recording the trigger's own diagnostics, so the
    /// `log_err`/`diagnose` arms can be asserted by the line they emit.
    #[derive(Clone, Default)]
    struct CaptureSink(Arc<Mutex<Vec<String>>>);
    impl LogSink for CaptureSink {
        fn write_line(&self, _stream: LogStream, line: &[u8]) {
            lock(&self.0).push(String::from_utf8_lossy(line).into_owned());
        }
    }
    impl CaptureSink {
        fn joined(&self) -> String {
            lock(&self.0).join("")
        }
    }

    /// A runner that panics on its first fire — the slot-stranding vector the
    /// `run_unit` catch-and-diagnose arm must contain.
    struct PanickyRunner;
    impl StepsRunner for PanickyRunner {
        fn run_once(&self, _base: &RunContext) -> Signal {
            panic!("boom in the unit body");
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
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

    /// The brief a two-human thread produces: each line is attributed by name, over
    /// a multi-line body with trailing whitespace and non-ASCII text — the shapes a
    /// real review thread carries.
    #[test]
    fn the_brief_attributes_each_comment_to_its_author() {
        let h = Harness::new(cfg("acme/widgets"), "me");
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
        let h = Harness::new(cfg("acme/widgets"), "me");
        // Mine, with new human feedback → eligible.
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        // Someone else's PR → filtered out by author_me.
        h.client.add_pull(8, "other", "feature/y");
        h.client.add_comment(8, 2, "human", 100);

        let unit = h.trigger.poll("me").expect("claimed");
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
        let h = Harness::new(cfg("acme/widgets"), "me");
        h.client.add_pull(7, "me", "feature/x");
        // The bot already replied last (t=200) and nothing newer arrived.
        h.client.add_comment(7, 1, "human", 100);
        h.client.add_comment(7, 2, "me", 200);
        assert!(h.trigger.poll("me").is_none());
    }

    #[test]
    fn a_merged_or_closed_pr_drops_out_of_the_open_set() {
        // Modelled by the PR simply not being in `list_open_pulls`: a poll over an
        // empty open set claims nothing (no special "until closed" case).
        let h = Harness::new(cfg("acme/widgets"), "me");
        assert!(h.trigger.poll("me").is_none());
    }

    // --- Run threading + terminal lifecycle ---

    #[test]
    fn run_env_carries_pr_number_and_branch_and_writes_the_feedback_brief() {
        let h = Harness::new(cfg("acme/widgets"), "me");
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

    /// A [`LogClock`] pinned to a fixed instant, so the §5 run name is deterministic.
    struct FixedClock(afkd_engine::logclock::StampTime);
    impl afkd_engine::logclock::LogClock for FixedClock {
        fn now_local(&self) -> afkd_engine::logclock::StampTime {
            self.0
        }
    }

    #[test]
    fn a_run_mints_the_grammar_name_and_its_run_log() {
        // ADR-0050 §3/§5: a PR attempt mints `<yymmdd>-<hhmmss>-pr-<n>-<attempt>` as its
        // scratch dir, holding the attempt's `run.log` INSIDE it (never a sibling).
        let tmp = TempDir::new().unwrap();
        let scratch_root = tmp.path().join("scratch");
        std::fs::create_dir_all(&scratch_root).unwrap();
        let client = Arc::new(MockClient::new("me"));
        let tee = Arc::new(afkd_engine::log::RunFileTee::new(
            Arc::new(afkd_engine::logclock::EpochLogClock),
            afkd_engine::log::stdio_sink(),
        ));
        let clock = FixedClock(afkd_engine::logclock::StampTime {
            year: 2026,
            month: 7,
            day: 8,
            hour: 9,
            minute: 50,
            second: 0,
            millis: 0,
        });
        let trigger = GiteaPrReviewTrigger::new(
            Box::new(Arc::clone(&client)),
            &cfg("acme/widgets"),
            tmp.path().join("work"),
            &scratch_root,
        )
        .with_naming_clock(Arc::new(clock))
        .with_run_log(Some(Arc::clone(&tee)));
        let runner = ScriptRunner::new([Signal::Proceed]);
        let unit = Unit {
            repo: repo(),
            number: 9,
            head_branch: "feature/x".into(),
            feedback: vec![FeedbackItem {
                author: "alice".into(),
                body: "fix".into(),
            }],
        };

        trigger.run_one_attempt(&runner, &StopToken::new(), &unit, 1);

        let dir = scratch_root.join("260708-095000-pr-9-1");
        assert!(dir.is_dir(), "the grammar-named scratch dir exists");
        assert!(
            dir.join("run.log").is_file(),
            "`run.log` sits inside the run dir"
        );
        // The log is no longer a sibling of the run dir.
        assert!(!scratch_root.join("260708-095000-pr-9-1.log").exists());
        assert_eq!(runner.seen()[0].scratch_dir, dir);
    }

    #[test]
    fn a_clean_run_emits_no_on_done_close() {
        // The PR-review service configures no `on_done` — a human's merge ends
        // the loop — so a clean run records no state change (no `close`).
        let h = Harness::new(cfg("acme/widgets"), "me");
        h.client.add_pull(7, "me", "feature/x");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let unit = Unit {
            repo: repo(),
            number: 7,
            head_branch: "feature/x".into(),
            feedback: vec![],
        };

        h.trigger.run_unit(&runner, &StopToken::new(), &unit, "me");

        assert!(!h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::State { .. })));
    }

    #[test]
    fn drive_claims_and_runs_one_pr_end_to_end() {
        let h = Harness::new(cfg("acme/widgets"), "me");
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        let runner = ScriptRunner::new([Signal::Proceed]);
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Interrupted]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);
        assert_eq!(runner.seen().len(), 1);
    }

    #[test]
    fn a_forced_fire_polls_immediately() {
        // An operator `[t]` on a poll/claim trigger forces an immediate poll — a
        // `Fired` beat claims and runs an eligible PR exactly as an `Elapsed` beat would.
        // A pre-`fire()` makes the first beat's `Interrupted` tick disambiguate to a
        // forced poll (the pending flag is set), then the stop drains the loop.
        let h = Harness::new(cfg("acme/widgets"), "me");
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        let runner = ScriptRunner::new([Signal::Proceed]);
        // The first tick reads Interrupted, but the pre-set fire turns it into a forced
        // poll; the second tick (no fire pending) drains.
        let clock = StepClock::new([WaitOutcome::Interrupted, WaitOutcome::Interrupted]);
        let stop = StopToken::new();

        h.trigger.fire(); // operator pressed `t`
        h.trigger.drive(&runner, &clock, &stop);
        assert_eq!(
            runner.seen().len(),
            1,
            "a forced fire polls and runs one eligible PR"
        );
    }

    #[test]
    fn a_not_me_pr_is_skipped_without_claiming() {
        // Only a foreign-authored PR is open: the `author_me` filter skips it, so
        // the poll walks the whole list and claims nothing (no assign/label posted).
        let h = Harness::new(cfg("acme/widgets"), "me");
        h.client.add_pull(8, "other", "feature/y");
        h.client.add_comment(8, 2, "human", 100);
        assert!(h.trigger.poll("me").is_none());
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
        let h = Harness::new(cfg("acme/widgets"), "me");
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        h.client.rival_claims_next("rival");

        assert!(h.trigger.poll("me").is_none());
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
        let mut h = Harness::new(cfg, "me");
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        let sink = CaptureSink::default();
        h.trigger.sink = Arc::new(sink.clone());
        h.client.fail("set state");

        let unit = h.trigger.poll("me").expect("claimed anyway");
        assert_eq!(unit.number, 7);
        assert!(
            sink.joined().contains("mock failure"),
            "the on_claim failure was diagnosed"
        );
    }

    #[test]
    fn a_forge_error_during_poll_is_logged_and_swallowed() {
        // A transport failure while listing pulls surfaces from `try_claim_next` as
        // an `Err`; `poll` logs it with its stage and returns `None` (no fire).
        let mut h = Harness::new(cfg("acme/widgets"), "me");
        let sink = CaptureSink::default();
        h.trigger.sink = Arc::new(sink.clone());
        h.client.fail("list pulls");

        assert!(h.trigger.poll("me").is_none());
        assert!(
            sink.joined().contains("list pulls"),
            "the forge error names its stage"
        );
    }

    #[test]
    fn resolve_me_failure_skips_the_poll() {
        // `current_user` fails, so the drive never resolves an identity and never
        // polls: no unit runs even though an eligible PR exists.
        let h = Harness::new(cfg("acme/widgets"), "me");
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        h.client.fail("current user");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Interrupted]);

        h.trigger.drive(&runner, &clock, &StopToken::new());
        assert!(runner.seen().is_empty(), "no identity ⇒ no poll ⇒ no fire");
    }

    #[test]
    fn an_org_target_resolves_repos_each_poll() {
        // An `org` config resolves its repos through `org_repos` every poll; a PR in
        // one of them is claimed exactly as a single-repo target would be.
        let mut cfg = cfg("");
        cfg.org = "acme".into();
        let h = Harness::new(cfg, "me");
        h.client.set_org_repos("acme", &[repo()]);
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);

        let unit = h.trigger.poll("me").expect("claimed from org");
        assert_eq!(unit.repo, repo());
    }

    #[test]
    fn an_unresolvable_single_target_claims_nothing() {
        // A `repo` with no `owner/name` shape and no `org` degrades to an empty org
        // target, so a poll resolves no repos and claims nothing.
        let h = Harness::new(cfg("not-a-repo"), "me");
        h.client.add_pull(7, "me", "feature/x");
        h.client.add_comment(7, 1, "human", 100);
        assert!(h.trigger.poll("me").is_none());
    }

    #[test]
    fn a_panicking_unit_is_caught_and_diagnosed() {
        // A panic in the unit body is caught by `run_unit`'s recovery scope and the
        // diagnostic is emitted rather than propagating out of the serial loop.
        let mut h = Harness::new(cfg("acme/widgets"), "me");
        let sink = CaptureSink::default();
        h.trigger.sink = Arc::new(sink.clone());
        let unit = Unit {
            repo: repo(),
            number: 7,
            head_branch: "feature/x".into(),
            feedback: vec![],
        };

        h.trigger
            .run_unit(&PanickyRunner, &StopToken::new(), &unit, "me");

        assert!(
            sink.joined().contains("panicked"),
            "the panic was diagnosed, not propagated"
        );
    }

    #[test]
    fn a_terminal_lifecycle_failure_is_logged() {
        // A faulting run drives the `on_fail` lifecycle; a transport error there is
        // logged rather than propagated (the unit still winds down cleanly).
        let mut h = Harness::new(cfg("acme/widgets"), "me");
        h.client.add_pull(7, "me", "feature/x");
        let sink = CaptureSink::default();
        h.trigger.sink = Arc::new(sink.clone());
        let runner = ScriptRunner::new([Signal::Fault("nope".into())]);
        h.client.fail("patch assignees");
        let unit = Unit {
            repo: repo(),
            number: 7,
            head_branch: "feature/x".into(),
            feedback: vec![],
        };

        h.trigger.run_unit(&runner, &StopToken::new(), &unit, "me");
        assert!(
            sink.joined().contains("patch assignees"),
            "the on_fail failure names its stage"
        );
    }
}
