//! The GitLab **MR-review** trigger (`gitlab_mr_review`, ADR-0041): a second
//! effectful provider adapter implementing the engine's unchanged [`Trigger`] seam.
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
//! GitLab has no Gitea-style review list, so MR feedback is **notes** only. The
//! watermark/feedback-delta decision is in pure, unit-tested helpers
//! ([`mr_watermark`]/[`mr_has_new_feedback`]/[`mr_feedback_delta`]); all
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

use crate::client::{GitlabClient, GitlabError, ItemKind, Note, Project, User};
use crate::common::{
    apply_actions, claim_item, creds_env, panic_message, release_claim, render_feedback_section,
    unit_key, unit_run_name, FeedbackItem, RunFileLog, ENV_MR_BRANCH, ENV_MR_NUMBER, ENV_PROJECT,
    MR_DIR, NUMBER_FILE, TASK_FILE,
};
use crate::settings::{GitlabConfig, LifecycleAction};

/// One MR taken on as a unit of work.
struct Unit {
    iid: u64,
    source_branch: String,
    /// The human-feedback delta delivered in this run's brief (oldest-first),
    /// each item carrying its author so the brief reads as a thread with speakers.
    feedback: Vec<FeedbackItem>,
}

/// The GitLab MR-review trigger.
pub struct GitlabMrReviewTrigger {
    client: Box<dyn GitlabClient>,
    project: Project,
    /// Restrict to the bot's own MRs (the `author_me` flag).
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
const RUN_KIND: &str = "mr";

impl GitlabMrReviewTrigger {
    /// Build a trigger for `cfg`, talking to GitLab through `client`.
    pub fn new(
        client: Box<dyn GitlabClient>,
        cfg: &GitlabConfig,
        working_dir: impl Into<PathBuf>,
        scratch_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            client,
            project: Project::new(cfg.project.clone()),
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
    /// `unit_key` the journal remembers, remove the `afkd::claimed` label + clear the
    /// assignees on the remote so the unit is retried from the top, then clear the
    /// journal entry. Runs once at the top of `drive` (release-and-retry). Best-effort: a
    /// failed release leaves the entry to retry on the next arm.
    fn reap_stale_claims(&self) {
        let Some(tracker) = &self.claim_journal else {
            return;
        };
        for key in tracker.in_flight() {
            let Some((_project, iid)) = afkd_engine::claimjournal::split_unit_key(&key) else {
                // An unparseable key cannot be released; drop it so it is not retried.
                tracker.release(&key);
                continue;
            };
            // GitLab is single-project: the release targets this trigger's own project
            // and fixed kind, so the key's project half is not reconstructed.
            release_claim(&*self.client, &self.project, ItemKind::MergeRequest, iid);
            self.diagnose(&format!(
                "afkd: released a stale claim on {key} left by a previous run"
            ));
            tracker.release(&key);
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

    fn log_err(&self, err: &GitlabError) {
        self.diagnose(&format!("afkd: {err}"));
    }

    /// Resolve the authenticated user (the claim identity + `author_me` filter),
    /// logging on failure. Called lazily once at drive start.
    fn resolve_me(&self) -> Option<User> {
        match self.client.current_user() {
            Ok(user) => Some(user),
            Err(e) => {
                self.log_err(&e);
                None
            }
        }
    }

    /// One poll's bookkeeping: claim the next MR with new feedback. Forge failures
    /// are logged with their stage and swallowed.
    fn poll(&self, me: &User) -> Option<Unit> {
        match self.try_claim_next(me) {
            Ok(unit) => unit,
            Err(e) => {
                self.log_err(&e);
                None
            }
        }
    }

    fn try_claim_next(&self, me: &User) -> Result<Option<Unit>, GitlabError> {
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
                    self.log_err(&e);
                }
                // Record the claim in-flight (ADR-0059) BEFORE running, so a crash
                // mid-fire leaves a journal entry the next start releases + retries.
                if let Some(tracker) = &self.claim_journal {
                    tracker.claim(&unit_key(&self.project, mr.iid));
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

    /// Run one unit. A caught panic is surfaced as a non-fire diagnostic so the
    /// serial poll loop keeps going, exactly as the issue trigger's `run_unit`.
    fn run_unit(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
        me: &User,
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
            tracker.release(&unit_key(&self.project, unit.iid));
        }
        did_work
    }

    /// The unit body: attempts until clean or exhausted, then the terminal
    /// lifecycle. There is no `on_done close` here — a human's merge ends the
    /// loop by dropping the MR from the `state=opened` set. Returns whether the run
    /// **did work** (a clean run; an exhausted failure does not).
    fn run_unit_inner(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
        me: &User,
    ) -> bool {
        let facts = self.run_attempts(runner, stop, unit);
        let clean = facts.succeeded();
        // The fire is over (timed by the runner's own span). The last attempt's `facts`
        // ride into the terminal dispatch.
        let actions = if clean { &self.on_done } else { &self.on_fail };
        if let Err(e) = apply_actions(
            &*self.client,
            &self.project,
            ItemKind::MergeRequest,
            unit.iid,
            actions,
            me,
            &facts,
        ) {
            self.log_err(&e);
        }
        // A clean run did work (re-poll now); an exhausted failure did not.
        clean
    }

    /// Run up to `max_attempts` attempts, returning the [`RunFacts`] of the first
    /// clean run, or of the final failed attempt on exhaustion.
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

    /// Prepare a fresh per-unit-attempt scratch directory (feedback brief + MR iid),
    /// then run the service workflow once against it. The MR iid + source branch are
    /// threaded so a prompted `git fetch`/checkout reconstructs the branch.
    fn run_one_attempt(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
        n: u32,
    ) -> RunFacts {
        // Mint the §5 run name (`…-mr-<iid>-<attempt>`) once, shared by the dir and the
        // run token; `unit_key` stays the claim identity, untouched (§6a).
        let name = unit_run_name(
            &*self.naming_clock,
            &self.scratch_root,
            RUN_KIND,
            unit.iid.to_string(),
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
            .insert(ENV_PROJECT.to_string(), self.project.raw().to_string());
        ctx.extra_env
            .insert(ENV_MR_NUMBER.to_string(), unit.iid.to_string());
        ctx.extra_env
            .insert(ENV_MR_BRANCH.to_string(), unit.source_branch.clone());
        // Stamp the stable claimed-unit thread (ADR-0067): the `unit_key`
        // (`<project>#<iid>`) is stable across every fire of this MR and distinct
        // across units.
        ctx.thread = Some(unit_key(&self.project, unit.iid));
        // `AFKD_SCRATCH_DIR` is exported centrally by `ServiceRunner::context_for`
        // for every trigger kind (ADR-0050 §5), so the vendor path no longer sets it.
        ctx = ctx.with_stop(stop.clone());
        runner.run_once_facts(&ctx)
    }

    fn prepare_scratch(&self, unit: &Unit, name: &str) -> PathBuf {
        let dir = self.scratch_root.join(name);
        let mr_dir = dir.join(MR_DIR);
        if let Err(e) = std::fs::create_dir_all(&mr_dir)
            .and_then(|()| {
                std::fs::write(dir.join(TASK_FILE), brief_text(unit.iid, &unit.feedback))
            })
            .and_then(|()| std::fs::write(mr_dir.join(NUMBER_FILE), unit.iid.to_string()))
        {
            let key = unit_key(&self.project, unit.iid);
            self.diagnose(&format!(
                "afkd: gitlab could not prepare scratch for {key}: {e}"
            ));
        }
        dir
    }
}

impl Trigger for GitlabMrReviewTrigger {
    fn drive(&self, runner: &(dyn StepsRunner + Sync), clock: &dyn Clock, stop: &StopToken) {
        let mut me: Option<User> = None;
        // Whether the one-time stale-claim reap has run this `drive` (ADR-0059): it
        // needs `me` and the network, so it rides the first successful poll tick, once.
        let mut reaped = false;
        // Strictly serial: each poll claims at most one MR and runs it to completion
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

    use super::*;
    use crate::client::{Action, MockClient};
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
            let tmp = TempDir::new().unwrap();
            let client = Arc::new(MockClient::new(me_id, me_name));
            let trigger = GitlabMrReviewTrigger::new(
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

    fn me() -> User {
        User {
            id: 1,
            username: "me".into(),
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

    /// A runner that panics on its first fire — the vector the `run_unit`
    /// catch-and-diagnose arm must contain so the serial loop survives.
    struct PanickyRunner;
    impl StepsRunner for PanickyRunner {
        fn run_once(&self, _base: &RunContext) -> Signal {
            panic!("boom in the unit body");
        }
        fn run_body(&self, base: &RunContext, _body: &[afkd_config::Step]) -> Signal {
            self.run_once(base)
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

    fn note(id: u64, author: &str, secs: u64) -> Note {
        Note {
            id,
            body: format!("note {id}"),
            author: User {
                id: if author == "me" { 1 } else { 99 },
                username: author.into(),
            },
            updated_at: UNIX_EPOCH + Duration::from_secs(secs),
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

        let unit = h.trigger.poll(&me()).expect("claimed");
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
        assert!(h.trigger.poll(&me()).is_none());
    }

    #[test]
    fn a_merged_or_closed_mr_drops_out_of_the_open_set() {
        // Modelled by the MR simply not being in `list_open_mrs`: a poll over an
        // empty open set claims nothing (no special "until closed" case).
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        assert!(h.trigger.poll(&me()).is_none());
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

    /// A [`LogClock`] pinned to a fixed instant, so the §5 run name is deterministic.
    struct FixedClock(afkd_engine::logclock::StampTime);
    impl afkd_engine::logclock::LogClock for FixedClock {
        fn now_local(&self) -> afkd_engine::logclock::StampTime {
            self.0
        }
    }

    #[test]
    fn a_run_mints_the_grammar_name_and_its_run_log() {
        // ADR-0050 §3/§5: an MR attempt mints `<yymmdd>-<hhmmss>-mr-<iid>-<attempt>` as
        // its scratch dir, holding the attempt's `run.log` INSIDE it (never a sibling).
        let tmp = TempDir::new().unwrap();
        let scratch_root = tmp.path().join("scratch");
        std::fs::create_dir_all(&scratch_root).unwrap();
        let client = Arc::new(MockClient::new(1, "me"));
        let tee = Arc::new(afkd_engine::log::RunFileTee::new(
            Arc::new(afkd_engine::logclock::EpochLogClock),
            afkd_engine::log::stdio_sink(),
        ));
        let clock = FixedClock(afkd_engine::logclock::StampTime {
            year: 2026,
            month: 7,
            day: 8,
            hour: 10,
            minute: 10,
            second: 0,
            millis: 0,
        });
        let trigger = GitlabMrReviewTrigger::new(
            Box::new(Arc::clone(&client)),
            &cfg("group/widgets"),
            tmp.path().join("work"),
            &scratch_root,
        )
        .with_naming_clock(Arc::new(clock))
        .with_run_log(Some(Arc::clone(&tee)));
        let runner = ScriptRunner::new([Signal::Proceed]);
        let unit = Unit {
            iid: 15,
            source_branch: "feature/x".into(),
            feedback: vec![FeedbackItem {
                author: "alice".into(),
                body: "fix".into(),
            }],
        };

        trigger.run_one_attempt(&runner, &StopToken::new(), &unit, 1);

        let dir = scratch_root.join("260708-101000-mr-15-1");
        assert!(dir.is_dir(), "the grammar-named scratch dir exists");
        assert!(
            dir.join("run.log").is_file(),
            "`run.log` sits inside the run dir"
        );
        // The log is no longer a sibling of the run dir.
        assert!(!scratch_root.join("260708-101000-mr-15-1.log").exists());
        assert_eq!(runner.seen()[0].scratch_dir, dir);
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
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Interrupted]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);
        assert_eq!(runner.seen().len(), 1);
    }

    #[test]
    fn a_forced_fire_polls_immediately() {
        // An operator `[t]` forces an immediate poll — a `Fired` beat claims and
        // runs an eligible MR just as an `Elapsed` beat would. A pre-`fire()` turns the
        // first `Interrupted` tick into a forced poll, then the stop drains.
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client.add_note(7, 1, 99, "human", 100);
        let runner = ScriptRunner::new([Signal::Proceed]);
        let clock = StepClock::new([WaitOutcome::Interrupted, WaitOutcome::Interrupted]);
        let stop = StopToken::new();

        h.trigger.fire(); // operator pressed `t`
        h.trigger.drive(&runner, &clock, &stop);
        assert_eq!(
            runner.seen().len(),
            1,
            "a forced fire polls and runs one eligible MR"
        );
    }

    #[test]
    fn a_not_me_mr_is_skipped_without_claiming() {
        // Only a foreign-authored MR is open: the `author_me` filter skips it, so the
        // poll walks the whole list and claims nothing (no assign/label posted).
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(8, 2, "other", "feature/y");
        h.client.add_note(8, 2, 99, "human", 100);
        assert!(h.trigger.poll(&me()).is_none());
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

        assert!(h.trigger.poll(&me()).is_none());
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
        let mut h = Harness::new(cfg, 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client.add_note(7, 1, 99, "human", 100);
        let sink = CaptureSink::default();
        h.trigger.sink = Arc::new(sink.clone());
        h.client.fail("set state");

        let unit = h.trigger.poll(&me()).expect("claimed anyway");
        assert_eq!(unit.iid, 7);
        assert!(
            sink.joined().contains("mock failure"),
            "the on_claim failure was diagnosed"
        );
    }

    #[test]
    fn a_scratch_prep_failure_is_diagnosed() {
        // `prepare_scratch` is best-effort: an un-creatable scratch tree (root's parent is a
        // regular file → `create_dir_all` fails ENOTDIR) must not panic — the IO error is
        // diagnosed so a run that could not be staged is visible, not silently dropped.
        let mut h = Harness::new(cfg("group/widgets"), 1, "me");
        let sink = CaptureSink::default();
        h.trigger.sink = Arc::new(sink.clone());
        let file = h._tmp.path().join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        h.trigger.scratch_root = file.join("scratch");
        let unit = Unit {
            iid: 7,
            source_branch: "feature/x".into(),
            feedback: vec![],
        };

        let dir = h.trigger.prepare_scratch(&unit, "260708-090000-mr-7-1");

        assert!(!dir.exists(), "the poisoned scratch dir was not created");
        assert!(
            sink.joined().contains("could not prepare scratch for"),
            "the IO failure was diagnosed, got {:?}",
            sink.joined(),
        );
    }

    #[test]
    fn a_claim_forge_error_propagates_out_of_the_poll() {
        // A forge failure *during the claim itself* (the assignee PUT errors) is not a lost
        // race but a transport fault: it propagates out of `try_claim_next` (the `?` on
        // `claim_item`) and is logged and swallowed by `poll`, which claims nothing.
        let mut h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client.add_note(7, 1, 99, "human", 100);
        let sink = CaptureSink::default();
        h.trigger.sink = Arc::new(sink.clone());
        h.client.fail("set assignees");

        assert!(
            h.trigger.poll(&me()).is_none(),
            "a claim fault claims nothing"
        );
        assert!(
            sink.joined().contains("set assignees"),
            "the claim transport error names its stage, got {:?}",
            sink.joined(),
        );
    }

    #[test]
    fn a_forge_error_during_poll_is_logged_and_swallowed() {
        let mut h = Harness::new(cfg("group/widgets"), 1, "me");
        let sink = CaptureSink::default();
        h.trigger.sink = Arc::new(sink.clone());
        h.client.fail("list merge requests");

        assert!(h.trigger.poll(&me()).is_none());
        assert!(
            sink.joined().contains("list merge requests"),
            "the forge error names its stage"
        );
    }

    #[test]
    fn resolve_me_failure_skips_the_poll() {
        let h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        h.client.add_note(7, 1, 99, "human", 100);
        h.client.fail("current user");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Interrupted]);

        h.trigger.drive(&runner, &clock, &StopToken::new());
        assert!(runner.seen().is_empty(), "no identity ⇒ no poll ⇒ no fire");
    }

    #[test]
    fn a_panicking_unit_is_caught_and_diagnosed() {
        let mut h = Harness::new(cfg("group/widgets"), 1, "me");
        let sink = CaptureSink::default();
        h.trigger.sink = Arc::new(sink.clone());
        let unit = Unit {
            iid: 7,
            source_branch: "feature/x".into(),
            feedback: vec![],
        };

        h.trigger
            .run_unit(&PanickyRunner, &StopToken::new(), &unit, &me());

        assert!(
            sink.joined().contains("panicked"),
            "the panic was diagnosed, not propagated"
        );
    }

    #[test]
    fn a_terminal_lifecycle_failure_is_logged() {
        let mut h = Harness::new(cfg("group/widgets"), 1, "me");
        h.client.add_mr(7, 1, "me", "feature/x");
        let sink = CaptureSink::default();
        h.trigger.sink = Arc::new(sink.clone());
        let runner = ScriptRunner::new([Signal::Fault("nope".into())]);
        h.client.fail("set assignees");
        let unit = Unit {
            iid: 7,
            source_branch: "feature/x".into(),
            feedback: vec![],
        };

        h.trigger.run_unit(&runner, &StopToken::new(), &unit, &me());
        assert!(
            sink.joined().contains("set assignees"),
            "the on_fail failure names its stage"
        );
    }
}
