//! The Gitea **issue** trigger (`gitea`, ADR-0031 Capability 1): an effectful
//! provider adapter implementing the engine's unchanged [`Trigger`] seam.
//!
//! It polls a repository (or an org's repositories) through the mockable
//! [`GiteaClient`] seam for issues that are **open** and either **assigned to the
//! bot** (the seamless signal — assigning the bot's own user *is* the queue) or
//! carrying the optional **source label** (the classic fallback gate), claims one
//! via the native assignee + `afkd/claimed`-label claim (the race-detecting
//! `PATCH` + re-read runs here, before `on_claim`), and runs it to completion
//! inline before polling again — strictly one issue at a time, no fan-out. Its
//! logic — eligibility, the claim, lifecycle reflection — is unit-tested with **no
//! network** by driving it against [`MockClient`](crate::client::MockClient) and a
//! fake clock.
//!
//! Work is only ever claimed from the assigned-or-labelled, unclaimed set; an
//! issue already carrying `afkd/claimed` is never re-picked (a human's or a
//! crashed run's). To retry such an issue, a human removes the label / re-opens it.
//!
//! The optional `discuss_with` key turns that intake into a **conversation**: the
//! candidate must additionally pass the comment-tail gate ([`tail_decision`]) — it
//! fires on first sight, then goes quiet once afkd has spoken, and re-fires only on
//! an allowed author's reply — and every turn ends with a backstop comment so afkd
//! is always the last speaker. Unset, none of that machinery runs and the claim path
//! reads no comments at all.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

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

use crate::client::{GiteaClient, GiteaError, Issue, IssueComment, Repo};
use crate::common::{
    apply_actions, claim_issue, comment_watermark, creds_env, new_reply_comments, panic_message,
    park_issue, release_claim, render_feedback_section, unit_key, unit_run_name, FeedbackItem,
    RunFileLog, AWAITING_LABEL, CLAIMED_LABEL, ENV_ISSUE_NUMBER, ENV_REPO, ISSUE_DIR,
    NEEDS_INPUT_FILE, NUMBER_FILE, TASK_FILE,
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
struct Unit {
    repo: Repo,
    number: u64,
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

/// The terminal disposition of a unit's attempts. The clarification gate adds a
/// third outcome alongside the original clean/failed pair: a run that asked for
/// human input and **parks** the issue rather than finishing or failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    /// An attempt completed cleanly (`on_done`).
    Clean,
    /// An attempt asked for human input (the `needs-input` marker; park).
    NeedsInput,
    /// Every attempt faulted (`on_fail`).
    Failed,
}

/// The Gitea issue trigger.
pub struct GiteaIssueTrigger {
    client: Box<dyn GiteaClient>,
    target: Target,
    source_label: String,
    poll_interval: DurationSpec,
    max_attempts: u32,
    on_claim: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
    /// Actions run when a unit **parks** awaiting human input (the clarification
    /// gate). Optional extras; the trigger manages the `afkd/awaiting-reply` label.
    on_needs_input: Vec<LifecycleAction>,
    /// The comment-tail claim gate (`discuss_with`): whose reply re-fires an issue
    /// afkd has already spoken on. `None` leaves the claim path reading no comments
    /// outside the awaiting-reply re-arm.
    discuss_with: Option<DiscussWith>,
    /// Root the per-unit-attempt scratch directories are created under.
    scratch_root: PathBuf,
    /// Working directory each run uses (the service root).
    working_dir: PathBuf,
    /// Credentials merged into every run's environment (token + base URL).
    creds_env: BTreeMap<String, String>,
    /// Where this trigger's own diagnostics go (per-service scrollback under
    /// `run -i`, the console default headless). Stamped via [`with_sink`](Self::with_sink).
    sink: Arc<dyn LogSink>,
    /// The status-signal destination for those diagnostics (a non-fire
    /// `service_error`). Stamped via [`with_report`](Self::with_report).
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
const RUN_KIND: &str = "issue";

impl GiteaIssueTrigger {
    /// Build a trigger for `cfg`, talking to Gitea through `client`.
    ///
    /// `working_dir` is the service root each run uses; `scratch_root` is where
    /// per-unit-attempt scratch directories are created. Exactly one of
    /// `cfg.repo`/`cfg.org` is set (the settings layer enforces it); a malformed
    /// `repo` degrades to an org-less, repo-less target that simply claims nothing.
    pub fn new(
        client: Box<dyn GiteaClient>,
        cfg: &GiteaConfig,
        working_dir: impl Into<PathBuf>,
        scratch_root: impl Into<PathBuf>,
    ) -> Self {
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
            poll_interval: cfg.poll_interval,
            max_attempts: cfg.max_attempts.max(1),
            on_claim: cfg.on_claim.clone(),
            on_done: cfg.on_done.clone(),
            on_fail: cfg.on_fail.clone(),
            on_needs_input: cfg.on_needs_input.clone(),
            discuss_with: cfg.discuss_with.clone(),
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

    /// Route this trigger's own diagnostics into `sink` (mirrors the Trello
    /// trigger). The headless default is the console [`stdio_sink`].
    pub fn with_sink(mut self, sink: Arc<dyn LogSink>) -> Self {
        self.sink = sink;
        self
    }

    /// Raise this trigger's own diagnostics as non-fire `service_error` signals on
    /// `report`. The headless default is the no-op handle.
    pub fn with_report(mut self, report: ReportHandle) -> Self {
        self.report = report;
        self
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

    /// Surface one of the trigger's own diagnostics: a sink line plus a non-fire
    /// `service_error` signal (never a raw terminal write).
    fn diagnose(&self, msg: &str) {
        self.sink
            .write_line(LogStream::Stderr, format!("{msg}\n").as_bytes());
        self.report.service_error(msg);
    }

    fn log_err(&self, err: &GiteaError) {
        self.diagnose(&format!("afkd: {err}"));
    }

    /// Resolve the authenticated user (the claim identity), logging on failure.
    /// Called lazily once at drive start so the factory stays network-free.
    fn resolve_me(&self) -> Option<String> {
        match self.client.current_user() {
            Ok(user) => Some(user.login),
            Err(e) => {
                self.log_err(&e);
                None
            }
        }
    }

    /// The repositories to poll this round (one, or the org's current set).
    fn repos(&self) -> Result<Vec<Repo>, GiteaError> {
        match &self.target {
            Target::Single(repo) => Ok(vec![repo.clone()]),
            Target::Org(org) if org.is_empty() => Ok(Vec::new()),
            Target::Org(org) => self.client.org_repos(org),
        }
    }

    /// One poll's bookkeeping: claim the next eligible issue. Returns the unit to
    /// run, or `None`. Forge failures are logged with their stage and swallowed.
    fn poll(&self, me: &str) -> Option<Unit> {
        match self.try_claim_next(me) {
            Ok(unit) => unit,
            Err(e) => {
                self.log_err(&e);
                None
            }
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

    /// Find the first eligible issue across the polled repos and claim it.
    fn try_claim_next(&self, me: &str) -> Result<Option<Unit>, GiteaError> {
        // Resolve the `discuss_with` gate once per poll, never per issue. `None`
        // (the unset key) reads no comments outside the awaiting-reply re-arm.
        let gate = self
            .discuss_with
            .as_ref()
            .map(|dw| DiscussGate::resolve(dw, me));
        for repo in self.repos()? {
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
                if claim_issue(&*self.client, &repo, issue.number, me)? {
                    // Re-claim of a parked issue: drop the awaiting-reply marker so
                    // the gate is clean for the next round.
                    if parked {
                        self.apply(
                            &repo,
                            issue.number,
                            &[LifecycleAction::LabelRemove(AWAITING_LABEL.to_string())],
                            me,
                            &RunFacts::none(),
                        );
                    }
                    // First claim of this issue: on_claim runs now (no run yet, so
                    // neutral facts).
                    self.apply(&repo, issue.number, &self.on_claim, me, &RunFacts::none());
                    // Record the claim in-flight (ADR-0059) BEFORE running, so a crash
                    // mid-fire leaves a journal entry the next start releases + retries.
                    if let Some(tracker) = &self.claim_journal {
                        tracker.claim(&unit_key(&repo, issue.number));
                    }
                    return Ok(Some(Unit {
                        repo,
                        number: issue.number,
                        title: issue.title,
                        body: issue.body,
                        feedback,
                        before_comments,
                    }));
                }
                // Lost the race for this issue; try the next one.
            }
        }
        Ok(None)
    }

    /// Whether `issue` is claimable: open and not already `afkd/claimed`. (The
    /// `open` state is also filtered server-side, but the mock returns the seeded
    /// set, so the guard is enforced here too; the assignment/label eligibility is
    /// decided in [`candidates`](Self::candidates).)
    fn eligible(&self, issue: &Issue) -> bool {
        issue.state == "open" && !issue.has_label(CLAIMED_LABEL)
    }

    /// Run one unit. A caught panic is surfaced as a non-fire diagnostic so the
    /// serial poll loop keeps going rather than the panic propagating out of
    /// `drive`; the `catch_unwind` runs inside a
    /// [`RecoveryScope`](afkd_engine::recover::RecoveryScope) so an interactive
    /// front-end's global panic hook stands down (ADR-0024).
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

    /// Apply a lifecycle moment's actions, logging the first failure (the moment
    /// "did not fully apply"). The single place the terminal moments and the claim
    /// funnel through. `facts` carry what the run produced for the terminal moments;
    /// the pre-run claim/park moments pass [`RunFacts::none`].
    fn apply(
        &self,
        repo: &Repo,
        index: u64,
        actions: &[LifecycleAction],
        me: &str,
        facts: &RunFacts,
    ) {
        if let Err(e) = apply_actions(&*self.client, repo, index, actions, me, facts) {
            self.log_err(&e);
        }
    }

    /// The unit body: attempts until terminal, then the matching lifecycle —
    /// `on_done` (clean), `on_fail` (exhausted), or the **park** (a run asked for
    /// human input via the `needs-input` marker). Returns whether the run **did
    /// work**: a clean run *or* a park (both ran a unit, and a parked issue is not
    /// immediately re-claimable, so an immediate re-poll cannot hot-loop on it) —
    /// only an exhausted failure takes the interval.
    fn run_unit_inner(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
        me: &str,
    ) -> bool {
        let (outcome, facts) = self.run_attempts(runner, stop, unit);
        // The fire is over (timed by the runner's own span). The last attempt's `facts`
        // (what the run actually did) ride into the terminal dispatch.
        match outcome {
            Outcome::Clean => self.apply(&unit.repo, unit.number, &self.on_done, me, &facts),
            Outcome::Failed => self.apply(&unit.repo, unit.number, &self.on_fail, me, &facts),
            Outcome::NeedsInput => {
                // Park the issue (awaiting-reply label, claim dropped, unassigned),
                // then run any user-configured extras. The trigger owns the awaiting
                // label so the gate holds even with an empty block.
                if let Err(e) = park_issue(&*self.client, &unit.repo, unit.number) {
                    self.log_err(&e);
                }
                self.apply(&unit.repo, unit.number, &self.on_needs_input, me, &facts);
            }
        }
        // Last, after the terminal lifecycle: a `comment` action there counts as afkd
        // speaking, so a configured on_done/on_fail/on_needs_input comment suppresses
        // the backstop (afkd *is* then the last speaker).
        if self.discuss_with.is_some() {
            self.post_backstop_if_silent(unit, me, outcome, &facts);
        }
        // A clean run or a park did work (re-poll now); an exhausted failure did not.
        matches!(outcome, Outcome::Clean | Outcome::NeedsInput)
    }

    /// On the `discuss_with` path, guarantee afkd is the last speaker after a turn.
    /// Re-read the issue's comments (the "after") and compare against the claim-time
    /// snapshot (the "before"): if no comment authored by afkd is new, the agent said
    /// nothing, so post one backstop comment to reclaim last-speaker — without it a
    /// silent turn leaves the human's reply newest and the issue re-fires every poll.
    /// The diff keys on comment **id + author**, never a timestamp, so a lifecycle
    /// comment afkd posted counts as speaking and a human straggler that landed during
    /// the run does not. If the after-read fails, post anyway: a rare redundant comment
    /// beats risking the re-fire loop.
    fn post_backstop_if_silent(&self, unit: &Unit, me: &str, outcome: Outcome, facts: &RunFacts) {
        let spoke = match self.client.list_issue_comments(&unit.repo, unit.number) {
            Ok(after) => {
                let before: HashSet<u64> = unit.before_comments.iter().copied().collect();
                after
                    .iter()
                    .any(|c| c.user.login == me && !before.contains(&c.id))
            }
            Err(e) => {
                self.log_err(&e);
                false
            }
        };
        if !spoke {
            if let Err(e) =
                self.client
                    .post_comment(&unit.repo, unit.number, &backstop_text(outcome, facts))
            {
                self.log_err(&e);
            }
        }
    }

    /// Run up to `max_attempts` attempts, stopping on the first terminal outcome
    /// that is not a retryable fault. A `needs-input` park is terminal like a clean
    /// run — it never burns the remaining attempts.
    fn run_attempts(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
    ) -> (Outcome, RunFacts) {
        // Keep the last attempt's facts beside its outcome: the clean/park attempt's
        // (on a terminal return) or the final failed attempt's (on exhaustion).
        let mut last = RunFacts::none();
        for n in 1..=self.max_attempts {
            let (outcome, facts) = self.run_one_attempt(runner, stop, unit, n);
            match outcome {
                Outcome::Clean => return (Outcome::Clean, facts),
                Outcome::NeedsInput => return (Outcome::NeedsInput, facts),
                Outcome::Failed => last = facts,
            }
        }
        (Outcome::Failed, last)
    }

    /// Prepare a fresh per-unit-attempt scratch directory (task brief + issue
    /// number), run the service workflow once against it, then read the disposition:
    /// a `needs-input` marker under the scratch root means the agent asked for human
    /// input (park, [`Outcome::NeedsInput`]); otherwise the engine signal maps to
    /// clean or failed.
    fn run_one_attempt(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
        n: u32,
    ) -> (Outcome, RunFacts) {
        // Mint the §5 run name (`…-issue-<number>-<attempt>`) once, shared by the dir
        // and the run token; `unit_key` stays the claim identity, untouched (§6a).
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
            .insert(ENV_ISSUE_NUMBER.to_string(), unit.number.to_string());
        // Stamp the stable claimed-unit thread (ADR-0067): the `unit_key`
        // (`<full-name>#<number>`) is stable across every fire of this issue and
        // distinct across units.
        ctx.thread = Some(unit_key(&unit.repo, unit.number));
        // `AFKD_SCRATCH_DIR` is exported centrally by `ServiceRunner::context_for`
        // for every trigger kind (ADR-0050 §5), so the vendor path no longer sets it.
        ctx = ctx.with_stop(stop.clone());
        let facts = runner.run_once_facts(&ctx);
        // The marker is authoritative: when the agent asked for input (the `gitea`
        // skill's ask action wrote `needs-input` into the scratch dir and the workflow
        // gate then `fail`ed to stop the run), reclassify that fault as a PARK, not a
        // failure. Read from the same `scratch` handed to the agent above: it survives
        // an `in_worktree` teardown, and it belongs to this attempt alone, so no
        // earlier park can speak for this one.
        if scratch.join(NEEDS_INPUT_FILE).is_file() {
            return (Outcome::NeedsInput, facts);
        }
        let outcome = match facts.outcome {
            Signal::Proceed | Signal::Break => Outcome::Clean,
            Signal::Fault(_) => Outcome::Failed,
        };
        (outcome, facts)
    }

    /// Create the scratch directory and write the task brief + issue number into
    /// it. Best-effort: a write failure is logged and surfaces later as a fault.
    fn prepare_scratch(&self, unit: &Unit, name: &str) -> PathBuf {
        let dir = self.scratch_root.join(name);
        let issue_dir = dir.join(ISSUE_DIR);
        if let Err(e) = std::fs::create_dir_all(&issue_dir)
            .and_then(|()| {
                std::fs::write(
                    dir.join(TASK_FILE),
                    brief_text(&unit.title, &unit.body, &unit.feedback),
                )
            })
            .and_then(|()| std::fs::write(issue_dir.join(NUMBER_FILE), unit.number.to_string()))
        {
            let key = unit_key(&unit.repo, unit.number);
            self.diagnose(&format!(
                "afkd: gitea could not prepare scratch for {key}: {e}"
            ));
        }
        dir
    }
}

impl Trigger for GiteaIssueTrigger {
    fn drive(&self, runner: &(dyn StepsRunner + Sync), clock: &dyn Clock, stop: &StopToken) {
        // The claim identity, resolved lazily once (so the factory stays
        // network-free and hermetic `validate` is preserved).
        let mut me: Option<String> = None;
        // Whether the one-time stale-claim reap has run this `drive` (ADR-0059): it
        // needs `me` and the network, so it rides the first successful poll tick, once.
        let mut reaped = false;
        // Strictly serial: each poll claims at most one issue and runs it to completion
        // inline before the next `wait`, so a service provably has one live unit at a
        // time. `drive_poll_loop` owns the cadence — a poll that ran a unit to a
        // non-failing finish (clean or a park) re-polls immediately, an empty poll or an
        // exhausted failure takes the jittered interval. A native tick and an operator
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
fn backstop_text(outcome: Outcome, facts: &RunFacts) -> String {
    match outcome {
        Outcome::Clean => "reviewed, nothing to add".to_string(),
        Outcome::NeedsInput => "awaiting a human reply".to_string(),
        Outcome::Failed => match &facts.outcome {
            Signal::Fault(reason) => format!("run did not complete: {reason}"),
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

    use super::*;
    use crate::client::{Action, MockClient};
    use crate::common::lock;
    use afkd_engine::clock::WaitOutcome;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    // --- Test doubles (the engine's are private to its crate). ---

    struct StepClock {
        ticks: Mutex<VecDeque<WaitOutcome>>,
        /// Every duration handed to `wait`, in call order — the seam the cadence tests
        /// read back to check a working beat re-polls (ZERO) while an idle/failed one
        /// waits the interval.
        waits: Mutex<Vec<Duration>>,
    }
    impl StepClock {
        fn new(ticks: impl IntoIterator<Item = WaitOutcome>) -> Self {
            Self {
                ticks: Mutex::new(ticks.into_iter().collect()),
                waits: Mutex::new(Vec::new()),
            }
        }
        fn waits(&self) -> Vec<Duration> {
            lock(&self.waits).clone()
        }
    }
    impl Clock for StepClock {
        fn now(&self) -> Instant {
            Instant::now()
        }
        fn wait(&self, dur: Duration, _stop: &StopToken) -> WaitOutcome {
            lock(&self.waits).push(dur);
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

    /// A runner that records whether it ran inside a panic `RecoveryScope`, then
    /// panics — modelling a unit body that panics mid-run.
    struct PanicRunner {
        recovering_at_run: Arc<AtomicBool>,
    }
    impl StepsRunner for PanicRunner {
        fn run_once(&self, _base: &RunContext) -> Signal {
            self.recovering_at_run
                .store(afkd_engine::recover::recovering(), Ordering::SeqCst);
            panic!("unit body blew up");
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
        }
    }

    /// A runner that simulates the bundled `gitea` skill's ask action: it writes the
    /// `needs-input` marker into the attempt's scratch dir, then returns cleanly — the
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
            std::fs::write(base.scratch_dir.join(NEEDS_INPUT_FILE), b"").unwrap();
            Signal::Proceed
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
        }
    }

    /// A runner that returns crafted [`RunFacts`] from `run_once_facts` — the value the
    /// drive loop threads to the terminal lifecycle dispatch. Used to prove a run's
    /// facts reach that seam.
    struct FactsRunner(RunFacts);
    impl StepsRunner for FactsRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            self.run_once_facts(base).outcome
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
        }
        fn run_once_facts(&self, _base: &RunContext) -> RunFacts {
            self.0.clone()
        }
    }

    /// A runner that models an ask made **inside an `in_worktree` body**: it writes
    /// the marker into the attempt's scratch dir, destroys the working dir (the
    /// engine's `worktrees.teardown` removing the copy the agent ran in), then faults
    /// as the workflow's `if … { fail }` gate does.
    struct WorktreeRunner;
    impl StepsRunner for WorktreeRunner {
        fn run_once(&self, base: &RunContext) -> Signal {
            std::fs::write(base.scratch_dir.join(NEEDS_INPUT_FILE), b"").unwrap();
            std::fs::create_dir_all(&base.working_dir).unwrap();
            std::fs::remove_dir_all(&base.working_dir).unwrap();
            Signal::Fault("parked: awaiting a human reply".into())
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
        }
    }

    /// A capturing [`LogSink`] recording every `(stream, line)` it sees.
    struct CaptureSink(Mutex<Vec<(LogStream, Vec<u8>)>>);
    impl LogSink for CaptureSink {
        fn write_line(&self, stream: LogStream, line: &[u8]) {
            lock(&self.0).push((stream, line.to_vec()));
        }
    }

    /// A recording reporter double tagging each forwarded event.
    struct RecordingReporter(Mutex<Vec<String>>);
    impl afkd_engine::report::Reporter for RecordingReporter {
        fn service_armed(&self, _: &str) {}
        fn service_paused(&self, _: &str, _: bool) {}
        fn service_stopping(&self, _: &str) {}
        fn fire_started(&self, _: &str) {}
        fn step_entered(&self, _: &str, _: &str) {}
        fn fire_ok(&self, _: &str, _: std::time::Duration) {}
        fn fire_failed(&self, s: &str, r: &str, _: std::time::Duration) {
            lock(&self.0).push(format!("fire_failed:{s}:{r}"));
        }
        fn agent_finished(&self, _: &str, _: Option<u32>, _: Option<u64>, _: Option<f64>) {}
        fn service_error(&self, s: &str, r: &str) {
            lock(&self.0).push(format!("service_error:{s}:{r}"));
        }
        fn service_crashed(&self, s: &str, r: &str) {
            lock(&self.0).push(format!("crashed:{s}:{r}"));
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
            on_needs_input: Vec::new(),
            discuss_with: None,
        }
    }

    /// A trigger over a shared [`MockClient`] whose own diagnostics route into a
    /// capture sink + recorder.
    struct Harness {
        _tmp: TempDir,
        client: Arc<MockClient>,
        capture: Arc<CaptureSink>,
        recorder: Arc<RecordingReporter>,
        trigger: GiteaIssueTrigger,
    }
    impl Harness {
        fn new(cfg: GiteaConfig, me: &str) -> Self {
            let tmp = TempDir::new().unwrap();
            let client = Arc::new(MockClient::new(me));
            let capture = Arc::new(CaptureSink(Mutex::new(Vec::new())));
            let recorder = Arc::new(RecordingReporter(Mutex::new(Vec::new())));
            let trigger = GiteaIssueTrigger::new(
                Box::new(Arc::clone(&client)),
                &cfg,
                tmp.path().join("work"),
                tmp.path().join("scratch"),
            )
            .with_sink(Arc::clone(&capture) as Arc<dyn LogSink>)
            .with_report(ReportHandle::new(
                Arc::clone(&recorder) as Arc<dyn afkd_engine::report::Reporter>,
                "svc",
            ));
            Self {
                _tmp: tmp,
                client,
                capture,
                recorder,
                trigger,
            }
        }
        fn captured(&self) -> Vec<String> {
            lock(&self.capture.0)
                .iter()
                .map(|(_, l)| String::from_utf8_lossy(l).into_owned())
                .collect()
        }
        fn events(&self) -> Vec<String> {
            lock(&self.recorder.0).clone()
        }
    }

    fn repo() -> Repo {
        Repo {
            owner: "acme".into(),
            name: "widgets".into(),
        }
    }

    fn unit(number: u64) -> Unit {
        Unit {
            repo: repo(),
            number,
            title: "T".into(),
            body: "B".into(),
            feedback: Vec::new(),
            before_comments: Vec::new(),
        }
    }

    // --- Eligibility + the claim ---

    #[test]
    fn only_open_source_labelled_unclaimed_issues_are_eligible() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        // Eligible.
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        // Already claimed → never re-picked.
        h.client
            .add_issue(2, "Other", "", &["afkd/ready", "afkd/claimed"]);

        let unit = h.trigger.poll("me").expect("claimed");
        assert_eq!(unit.number, 1);
        // The claimed issue (2) is never picked even on a second poll.
        assert!(h.trigger.poll("me").is_none());
    }

    #[test]
    fn an_issue_assigned_to_the_bot_is_eligible_without_the_source_label() {
        // The seamless signal: a human assigns the bot's own user (no label), and
        // the issue is up for grabs. Here #1 carries no `afkd/ready` but is
        // assigned to `me`.
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue_assigned(1, "Fix", "do it", &[], &["me"]);

        let unit = h.trigger.poll("me").expect("claimed via assignment");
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

        let unit = h.trigger.poll("me").expect("claimed the assigned one");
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

        h.trigger.poll("me").expect("claimed");
        // The claim assigned us and added the claimed label (recorded actions).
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

    #[test]
    fn lost_claim_race_releases_and_skips() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        // A rival overwrites our claim PATCH: the re-read shows the rival assigned.
        h.client.rival_claims_next("rival");

        assert!(h.trigger.poll("me").is_none());
        // We released the claim label rather than seizing the issue.
        assert!(!h.client.has_label(1, "afkd/claimed"));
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

        let unit = h.trigger.poll("me").expect("claimed");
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
            .run_unit(&runner, &StopToken::new(), &unit(1), "me");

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
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);
        let runner = ScriptRunner::new([Signal::Fault("boom".into())]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), "me");

        // on_fail removed the claimed label BY ID (not the all-clearing path) and
        // cleared the assignees.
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

    #[test]
    fn attempts_stop_on_first_clean() {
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
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        let runner = ScriptRunner::new([Signal::Fault("boom".into()), Signal::Proceed]);

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), "me");
        // Two attempts ran (fault, then clean), then on_done closed.
        assert_eq!(runner.seen().len(), 2);
        assert!(h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::State { state, .. } if state == "closed")));
    }

    // --- The clarification gate (needs-input → park → re-arm on reply) ---

    #[test]
    fn a_needs_input_marker_parks_the_issue_without_burning_attempts() {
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
        h.client
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);
        h.client
            .patch_assignees(&repo(), 1, &["me".into()])
            .unwrap();
        let runner = MarkerRunner::new();

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), "me");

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
    fn on_needs_input_extras_run_after_the_park() {
        let mut config = cfg("acme/widgets", 1, vec![], vec![], vec![]);
        config.on_needs_input = vec![LifecycleAction::LabelAdd("needs-triage".into())];
        let h = Harness::new(config, "me");
        h.client
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);
        let runner = MarkerRunner::new();

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), "me");

        // The trigger-managed awaiting label AND the user's extra both landed.
        assert!(h.client.has_label(1, "afkd/awaiting-reply"));
        assert!(h.client.has_label(1, "needs-triage"));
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
        h.client
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);
        h.client
            .patch_assignees(&repo(), 1, &["me".into()])
            .unwrap();

        h.trigger
            .run_unit(&WorktreeRunner, &StopToken::new(), &unit(1), "me");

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
        h.client
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);

        // The run that asks: parked, not closed.
        h.trigger
            .run_unit(&MarkerRunner::new(), &StopToken::new(), &unit(1), "me");
        assert!(h.client.has_label(1, "afkd/awaiting-reply"));
        assert!(!h
            .client
            .actions()
            .iter()
            .any(|a| matches!(a, Action::State { state, .. } if state == "closed")));

        // The re-armed run, which asks nothing: clean, so `on_done` closes the issue.
        let runner = ScriptRunner::new([Signal::Proceed]);
        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), "me");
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
        h.client
            .add_issue(1, "Fix", "do it", &["afkd/ready", "afkd/claimed"]);
        h.client
            .add_issue(2, "Other", "do that", &["afkd/ready", "afkd/claimed"]);

        h.trigger
            .run_unit(&MarkerRunner::new(), &StopToken::new(), &unit(1), "me");
        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &unit(2),
            "me",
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
        assert!(h.trigger.poll("me").is_none());

        // A human replies after the question → re-claimable.
        h.client.add_comment(1, 11, "human", 200);
        let unit = h.trigger.poll("me").expect("re-claimed");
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

        let unit = h.trigger.poll("me").expect("re-claimed");
        let runner = ScriptRunner::new([Signal::Proceed]);
        h.trigger
            .run_one_attempt(&runner, &StopToken::new(), &unit, 1);

        let brief = std::fs::read_to_string(runner.seen()[0].scratch_dir.join(TASK_FILE)).unwrap();
        assert_eq!(
            brief,
            "Retry storm on token expiry\n\n\
             The client retries forever once the token expires.\n\n## New comments\n\
             \n**álvaro:** Exponential, please — see §4 of the RFC 🙏\n\
             \n**bob:** …and cap it at 30s.\n\n    max_backoff = 30\n"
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

        let unit = h.trigger.poll("me").expect("claimed");
        assert!(unit.feedback.is_empty());
        let runner = ScriptRunner::new([Signal::Proceed]);
        h.trigger
            .run_one_attempt(&runner, &StopToken::new(), &unit, 1);

        let brief = std::fs::read_to_string(runner.seen()[0].scratch_dir.join(TASK_FILE)).unwrap();
        assert_eq!(brief, "Fix the flag\n\nIt is spelled wrong.");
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
        assert!(h.trigger.poll("me").is_none());

        // Human replies → found via the awaiting-reply query and re-claimed.
        h.client.add_comment(1, 11, "human", 200);
        let unit = h
            .trigger
            .poll("me")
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
        let unit = h.trigger.poll("me").expect("first sight fires");
        assert_eq!(unit.number, 1);
        assert!(unit.feedback.is_empty(), "no comments, no delta");

        // …and even when the only comment so far is from an author the allow-list
        // does not accept (the allow-list gates re-firing, not first sight).
        let h = Harness::new(discuss_cfg(DiscussWith::Logins(vec!["alice".into()])), "me");
        h.client
            .add_issue_assigned(2, "Flag is misspelled", "", &[], &["me"]);
        h.client.add_comment_body(2, 20, "mallory", "bump", 100);
        let unit = h.trigger.poll("me").expect("first sight fires regardless");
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
            h.trigger.poll("me").is_none(),
            "afkd had the last word — it must not answer itself"
        );

        // The contrast: the same fixture with the gate unset is claimed on the spot, no
        // last-speaker test at all.
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        seed(&h);
        assert!(h.trigger.poll("me").is_some(), "unset = today's behaviour");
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

        let unit = h.trigger.poll("me").expect("the allowed reply re-fires it");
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

        assert!(h.trigger.poll("me").is_none());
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
            .poll("me")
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

        assert!(h.trigger.poll("me").is_none(), "`me` allows nobody");

        // The other named login still counts.
        h.client.add_comment_body(1, 12, "alice", REPLY, 300);
        assert!(h.trigger.poll("me").is_some());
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

        h.trigger.poll("me").expect("re-claimed");
        assert!(!h.client.has_label(1, "afkd/awaiting-reply"));
        assert!(h.client.has_label(1, "afkd/claimed"));
    }

    #[test]
    fn an_unset_discuss_with_reads_no_comments() {
        // The default path's forge traffic is pinned: with the gate unset, a
        // non-parked candidate is claimed without a single comment read.
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client
            .add_issue_assigned(1, "Fix the flag", "It is spelled wrong.", &[], &["me"]);
        h.client.add_comment_body(1, 10, "alice", REPLY, 100);

        assert!(h.trigger.poll("me").is_some());
        assert_eq!(
            h.client.comment_reads(),
            0,
            "the default path reads nothing"
        );

        // Not a vacuous counter: the awaiting-reply re-arm path still costs one read.
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(
            2,
            "Fix the flag",
            "It is spelled wrong.",
            &["afkd/awaiting-reply"],
        );
        h.client.add_comment_body(2, 20, "alice", REPLY, 100);

        assert!(h.trigger.poll("me").is_some());
        assert_eq!(h.client.comment_reads(), 1);
    }

    // --- The backstop: every gated turn ends with afkd as the last speaker ---

    /// The comment bodies posted on `index`, in order.
    fn comments_posted(h: &Harness, index: u64) -> Vec<String> {
        h.client
            .actions()
            .iter()
            .filter_map(|a| match a {
                Action::Comment { index: i, body } if *i == index => Some(body.clone()),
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

        let unit = h.trigger.poll("me").expect("claimed");
        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &unit,
            "me",
        );

        assert_eq!(comments_posted(&h, 1), vec!["reviewed, nothing to add"]);
        // And the issue is quiet on the next poll: afkd now has the last word.
        assert!(h.trigger.poll("me").is_none());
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

        let unit = h.trigger.poll("me").expect("claimed");
        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Proceed]),
            &StopToken::new(),
            &unit,
            "me",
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

        let unit = h.trigger.poll("me").expect("claimed");
        h.trigger
            .run_unit(&MarkerRunner::new(), &StopToken::new(), &unit, "me");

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

        let unit = h.trigger.poll("me").expect("claimed");
        h.trigger.run_unit(
            &ScriptRunner::new([Signal::Fault("cargo test: 3 failed".into())]),
            &StopToken::new(),
            &unit,
            "me",
        );

        assert_eq!(
            comments_posted(&h, 1),
            vec!["run did not complete: cargo test: 3 failed"]
        );
    }

    // --- Unit panic is swallowed + diagnosed, the serial loop survives ---

    #[test]
    fn a_unit_panic_is_swallowed_and_surfaces_a_service_error() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        // A forge call panics mid-wind-down (the on_done close), after the run.
        h.client.panic_on("set state");
        let cfg_close = cfg(
            "acme/widgets",
            1,
            vec![],
            vec![LifecycleAction::Close],
            vec![],
        );
        // Rebuild the trigger with an on_done that will hit the panicking stage.
        let trigger = GiteaIssueTrigger::new(
            Box::new(Arc::clone(&h.client)),
            &cfg_close,
            h._tmp.path().join("work"),
            h._tmp.path().join("scratch"),
        )
        .with_sink(Arc::clone(&h.capture) as Arc<dyn LogSink>)
        .with_report(ReportHandle::new(
            Arc::clone(&h.recorder) as Arc<dyn afkd_engine::report::Reporter>,
            "svc",
        ));
        let runner = ScriptRunner::new([Signal::Proceed]);

        trigger.run_unit(&runner, &StopToken::new(), &unit(1), "me");

        // The panic is caught, not propagated: one captured line + one non-fire
        // service_error; no fire_failed.
        assert!(h.captured().iter().any(|l| l.contains("panicked")));
        let events = h.events();
        assert!(events.iter().any(|e| e.starts_with("service_error:svc:")));
        assert!(!events.iter().any(|e| e.starts_with("fire_failed")));
    }

    #[test]
    fn a_recovered_unit_panic_runs_under_a_recovery_scope() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        let recovering = Arc::new(AtomicBool::new(false));
        let runner = PanicRunner {
            recovering_at_run: recovering.clone(),
        };

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), "me");

        assert!(
            recovering.load(Ordering::SeqCst),
            "the unit body must run inside a RecoveryScope so the panic hook stands down"
        );
        assert!(h.events().iter().any(|e| e.contains("panicked")));
    }

    // --- Env + scratch threading ---

    #[test]
    fn run_env_carries_number_creds_and_writes_the_scratch_number() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let (outcome, _facts) = h
            .trigger
            .run_one_attempt(&runner, &StopToken::new(), &unit(4), 1);
        assert_eq!(outcome, Outcome::Clean);

        let base = &runner.seen()[0];
        // task.md + the issue number sub-location.
        assert_eq!(
            std::fs::read_to_string(base.scratch_dir.join(TASK_FILE)).unwrap(),
            "T\n\nB"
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
    fn an_attempts_run_facts_reach_the_terminal_dispatch() {
        // The run's already-computed facts (cost/turns/tokens/run name/outcome) ride out of the
        // attempt into `run_attempts`, which hands them to the `on_done`/`on_fail`
        // dispatch — the `@{run:…}` seam's endpoint. Compilation proves `apply_actions`
        // receives them; this asserts they arrive unmangled at that boundary.
        let h = Harness::new(cfg("acme/widgets", 2, vec![], vec![], vec![]), "me");
        let runner = FactsRunner(RunFacts {
            outcome: Signal::Proceed,
            duration: Duration::from_millis(0),
            cost: 0.42,
            turns: Some(3),
            tokens: Some(120),
            run_name: Some("260722-141802-issue-4-1".into()),
        });
        let (outcome, facts) = h.trigger.run_attempts(&runner, &StopToken::new(), &unit(4));
        assert_eq!(outcome, Outcome::Clean);
        assert!((facts.cost - 0.42).abs() < 1e-9, "cost {}", facts.cost);
        assert_eq!(facts.turns, Some(3));
        assert_eq!(facts.tokens, Some(120));
        assert_eq!(facts.run_name.as_deref(), Some("260722-141802-issue-4-1"));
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
        // ADR-0050 §3/§5: an issue attempt mints `<yymmdd>-<hhmmss>-issue-<n>-<attempt>`
        // as its scratch dir, holding the attempt's `run.log` INSIDE it (never a sibling).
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
            minute: 40,
            second: 0,
            millis: 0,
        });
        let trigger = GiteaIssueTrigger::new(
            Box::new(Arc::clone(&client)),
            &cfg("acme/widgets", 1, vec![], vec![], vec![]),
            tmp.path().join("work"),
            &scratch_root,
        )
        .with_naming_clock(Arc::new(clock))
        .with_run_log(Some(Arc::clone(&tee)));
        let runner = ScriptRunner::new([Signal::Proceed]);

        trigger.run_one_attempt(&runner, &StopToken::new(), &unit(3), 1);

        let dir = scratch_root.join("260708-094000-issue-3-1");
        assert!(dir.is_dir(), "the grammar-named scratch dir exists");
        assert!(
            dir.join("run.log").is_file(),
            "`run.log` sits inside the run dir"
        );
        // The log is no longer a sibling of the run dir.
        assert!(!scratch_root.join("260708-094000-issue-3-1.log").exists());
        assert_eq!(runner.seen()[0].scratch_dir, dir);
    }

    // --- Error swallowing + the drive loop ---

    #[test]
    fn a_poll_forge_error_is_swallowed_and_logged() {
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        h.client.fail("list issues");

        assert!(h.trigger.poll("me").is_none());
        h.client.clear_failure();
        assert!(h.trigger.poll("me").is_some());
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
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Interrupted]);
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
    fn a_forced_fire_polls_immediately() {
        // An operator `[t]` forces an immediate poll — a `Fired` beat claims and
        // runs an eligible issue just as an `Elapsed` beat would. A pre-`fire()` turns the
        // first `Interrupted` tick into a forced poll, then the stop drains.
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
        let runner = ScriptRunner::new([Signal::Proceed]);
        let clock = StepClock::new([WaitOutcome::Interrupted, WaitOutcome::Interrupted]);
        let stop = StopToken::new();

        h.trigger.fire(); // operator pressed `t`
        h.trigger.drive(&runner, &clock, &stop);
        assert_eq!(
            runner.seen().len(),
            1,
            "a forced fire polls and runs one eligible issue"
        );
    }

    // --- The poll cadence: a beat that did work re-polls immediately ---

    /// The base config with a distinct 180s poll interval, so a re-poll (`ZERO`) is
    /// unmistakable from an interval-length wait in the recorded `waits`.
    fn cadence_cfg(on_claim: Vec<LifecycleAction>, on_done: Vec<LifecycleAction>) -> GiteaConfig {
        GiteaConfig {
            poll_interval: DurationSpec::Fixed(Duration::from_secs(180)),
            ..cfg("acme/widgets", 3, on_claim, on_done, vec![])
        }
    }

    #[test]
    fn drive_repolls_immediately_after_a_clean_run() {
        // A poll that claimed and ran an issue to a clean finish re-polls IMMEDIATELY
        // (a drained backlog keeps flowing) rather than sleeping the interval. With no
        // settle wait in the forge path, the recorded waits are [poll_interval, re-poll];
        // the re-poll is ZERO.
        let h = Harness::new(cadence_cfg(vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        let runner = ScriptRunner::new([Signal::Proceed]);
        // poll (Elapsed) → claim + clean run → ZERO re-poll (Interrupted ends the loop).
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Interrupted]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);

        assert_eq!(
            clock.waits(),
            vec![Duration::from_secs(180), Duration::ZERO],
            "a clean run re-polls immediately"
        );
    }

    #[test]
    fn drive_repolls_immediately_after_a_needs_input_park() {
        // The decided edge (scoped to this file, the sole `NeedsInput` trigger): a park
        // DID run a unit — the "work found ⇒ backlog probably non-empty" signal — and a
        // parked issue is not immediately re-claimable (the clarification gate excludes
        // awaiting-reply items), so an immediate re-poll cannot hot-loop on it; it only
        // drains the rest of the backlog. So `NeedsInput` re-polls, like a clean run.
        let h = Harness::new(cadence_cfg(vec![], vec![LifecycleAction::Close]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        // MarkerRunner writes the `needs-input` marker → the run parks (not clean/failed).
        let runner = MarkerRunner::new();
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Interrupted]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);

        // The park is not closed (on_done never ran) yet the beat re-polls immediately.
        assert!(h.client.has_label(1, "afkd/awaiting-reply"));
        assert_eq!(
            clock.waits(),
            vec![Duration::from_secs(180), Duration::ZERO],
            "a needs-input park re-polls immediately"
        );
    }

    #[test]
    fn drive_takes_the_interval_after_a_failed_run() {
        // The failure rule (the card's decided edge): an exhausted issue typically stays
        // immediately re-claimable, so re-polling on failure would hot-loop the forge API.
        // A `max_attempts` run of pure `Fault` exhausts the unit, so the next wait is the
        // full jittered interval (180s here), never ZERO.
        let config = GiteaConfig {
            max_attempts: 1,
            ..cadence_cfg(vec![], vec![])
        };
        let h = Harness::new(config, "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        let runner = ScriptRunner::new([Signal::Fault("boom".into())]);
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Interrupted]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);

        assert_eq!(
            clock.waits(),
            vec![Duration::from_secs(180), Duration::from_secs(180)],
            "an exhausted failure takes the full interval, not an immediate re-poll"
        );
    }

    #[test]
    fn an_unparseable_repo_claims_nothing() {
        // A `repo` with no `owner/name` shape and no `org` degrades to an empty org
        // target: a poll resolves no repos and claims nothing (rather than panicking).
        let h = Harness::new(cfg("not-a-repo", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        assert!(h.trigger.poll("me").is_none());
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

        let unit = h.trigger.poll("me").expect("claimed anyway");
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
            title: "Just a title".into(),
            body: "   ".into(),
            feedback: Vec::new(),
            before_comments: Vec::new(),
        };
        h.trigger
            .run_one_attempt(&runner, &StopToken::new(), &bare, 1);
        let base = &runner.seen()[0];
        assert_eq!(
            std::fs::read_to_string(base.scratch_dir.join(TASK_FILE)).unwrap(),
            "Just a title"
        );
    }

    #[test]
    fn drive_with_an_unresolvable_user_claims_nothing() {
        // If `current_user` fails, the claim identity never resolves, so the loop
        // polls nothing and drains cleanly (no panic, no claim).
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        h.client.fail("current user");
        let runner = ScriptRunner::new([]);
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Interrupted]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);
        assert_eq!(runner.seen().len(), 0);
        assert!(h
            .events()
            .iter()
            .any(|e| e.starts_with("service_error:svc:")));
    }
}
