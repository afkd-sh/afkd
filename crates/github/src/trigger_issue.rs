//! The GitHub **issue** trigger (`github`, ADR-0041): an effectful provider adapter
//! implementing the engine's unchanged [`Trigger`] seam.
//!
//! It polls a repository through the mockable [`GithubClient`] seam for issues that
//! are **open** and carry the configured **source label**, claims one via the
//! native assignee + `afkd/claimed`-label claim (the race-detecting add + re-read
//! runs here, before `on_claim`), and runs it to completion inline before polling
//! again — strictly one issue at a time, no fan-out. Its logic — eligibility, the
//! claim, lifecycle reflection — is unit-tested with **no network** by driving it
//! against [`MockClient`](crate::client::MockClient) and a fake clock.
//!
//! Work is only ever claimed from the source-labelled, unclaimed set; an issue
//! already carrying `afkd/claimed` is never re-picked (a human's or a crashed
//! run's). To retry such an issue, a human removes the label / re-opens it.
//!
//! Unlike Gitea there is **no org-wide polling** — a GitHub trigger addresses a
//! single `repo`; a malformed `repo` degrades to a target that claims nothing.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use afkd_config::DurationSpec;
use afkd_engine::claimjournal::ClaimTracker;
use afkd_engine::clock::Clock;
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::fire::FireGate;
use afkd_engine::log::{stdio_sink, LogSink, LogStream, RunFileTee};
use afkd_engine::logclock::{EpochLogClock, LogClock};
use afkd_engine::report::ReportHandle;
use afkd_engine::signal::Signal;
use afkd_engine::step::{RunFacts, StepsRunner};
use afkd_engine::sync::StopToken;
use afkd_engine::trigger::{drive_poll_loop, Trigger};

use crate::client::{GithubClient, GithubError, Issue, Repo};
use crate::common::{
    apply_actions, claim_issue, creds_env, panic_message, release_claim, unit_key, unit_run_name,
    RunFileLog, CLAIMED_LABEL, ENV_ISSUE_NUMBER, ENV_REPO, ISSUE_DIR, NUMBER_FILE, TASK_FILE,
};
use crate::settings::{GithubConfig, LifecycleAction};

/// One issue taken on as a unit of work.
struct Unit {
    repo: Repo,
    number: u64,
    title: String,
    body: String,
}

/// The GitHub issue trigger.
pub struct GithubIssueTrigger {
    client: Box<dyn GithubClient>,
    /// The single repository polled, or `None` when the `repo` setting was
    /// malformed (the trigger then claims nothing rather than panicking).
    repo: Option<Repo>,
    source_label: String,
    poll_interval: DurationSpec,
    max_attempts: u32,
    on_claim: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
    /// Root the per-unit-attempt scratch directories are created under.
    scratch_root: PathBuf,
    /// Working directory each run uses (the service root).
    working_dir: PathBuf,
    /// Credentials merged into every run's environment (token + host).
    creds_env: BTreeMap<String, String>,
    /// Where this trigger's own diagnostics go. Stamped via [`with_sink`](Self::with_sink).
    sink: Arc<dyn LogSink>,
    /// The status-signal destination for those diagnostics (a non-fire
    /// `service_error`). Stamped via [`with_report`](Self::with_report).
    report: ReportHandle,
    /// The civil-time clock the per-attempt run names are minted against (ADR-0050 §5).
    /// Defaults to [`EpochLogClock`]; the wiring injects the shared [`SystemLogClock`]
    /// via [`with_naming_clock`](Self::with_naming_clock).
    naming_clock: Arc<dyn LogClock>,
    /// The per-service file-log tee each attempt's `run.log` is installed into
    /// (ADR-0050 §4). `None` until the run wiring injects it via
    /// [`with_run_log`](Self::with_run_log).
    run_log: Option<Arc<RunFileTee>>,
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

impl GithubIssueTrigger {
    /// Build a trigger for `cfg`, talking to GitHub through `client`.
    ///
    /// `working_dir` is the service root each run uses; `scratch_root` is where
    /// per-unit-attempt scratch directories are created. A malformed `repo`
    /// degrades to a target that simply claims nothing.
    pub fn new(
        client: Box<dyn GithubClient>,
        cfg: &GithubConfig,
        working_dir: impl Into<PathBuf>,
        scratch_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            client,
            repo: Repo::parse(&cfg.repo),
            source_label: cfg.source_label.clone(),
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
            gate: FireGate::new(),
            claim_journal: None,
        }
    }

    /// Route this trigger's own diagnostics into `sink`. The headless default is
    /// the console [`stdio_sink`].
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
    /// `unit_key` the journal remembers, remove the `afkd/claimed` label + unassign the
    /// bot on the remote so the unit is retried from the top, then clear the journal
    /// entry. Runs once at the top of `drive` (release-and-retry). Best-effort: a failed
    /// release leaves the entry to retry on the next arm.
    fn reap_stale_claims(&self, me: &str) {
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
                release_claim(&*self.client, &repo, number, me);
                self.diagnose(&format!(
                    "afkd: released a stale claim on {key} left by a previous run"
                ));
                tracker.release(&key);
            }
        }
    }

    /// Set the civil-time clock the per-attempt run names are minted against
    /// (ADR-0050 §5). The wiring passes the SAME shared [`SystemLogClock`] the service
    /// sink stamps with, so a run's dir name and its log stamps read one instant; tests
    /// inject a fixed clock for a deterministic name.
    pub fn with_naming_clock(mut self, clock: Arc<dyn LogClock>) -> Self {
        self.naming_clock = clock;
        self
    }

    /// Set the per-service file-log tee each attempt's `run.log` is installed into
    /// (ADR-0050 §4). The run wiring passes the tee that IS the service sink; left `None`
    /// (no file log) on the `validate`/`doctor` build.
    pub fn with_run_log(mut self, run_log: Option<Arc<RunFileTee>>) -> Self {
        self.run_log = run_log;
        self
    }

    /// Raise this trigger's own diagnostics as non-fire `service_error` signals on
    /// `report`. The headless default is the no-op handle.
    pub fn with_report(mut self, report: ReportHandle) -> Self {
        self.report = report;
        self
    }

    /// Surface one of the trigger's own diagnostics: a sink line plus a non-fire
    /// `service_error` signal (never a raw terminal write).
    fn diagnose(&self, msg: &str) {
        self.sink
            .write_line(LogStream::Stderr, format!("{msg}\n").as_bytes());
        self.report.service_error(msg);
    }

    fn log_err(&self, err: &GithubError) {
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

    /// The repository to poll this round (the single target, or none).
    fn repos(&self) -> Vec<Repo> {
        self.repo.clone().into_iter().collect()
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

    /// Find the first eligible issue in the polled repo and claim it.
    fn try_claim_next(&self, me: &str) -> Result<Option<Unit>, GithubError> {
        for repo in self.repos() {
            let issues = self.client.list_issues(&repo, "open", &self.source_label)?;
            for issue in issues {
                if !self.eligible(&issue) {
                    continue;
                }
                if claim_issue(&*self.client, &repo, issue.number, me)? {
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
                        self.log_err(&e);
                    }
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
                    }));
                }
                // Lost the race for this issue; try the next one.
            }
        }
        Ok(None)
    }

    /// Whether `issue` is claimable: open and not already `afkd/claimed`. (The
    /// `state`/`labels` filter is also applied server-side, but the mock returns
    /// the seeded set, so the guard is enforced here too.)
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

    /// The unit body: attempts until clean or exhausted, then the terminal
    /// lifecycle (`on_done` clean, `on_fail` otherwise). Returns whether the run
    /// **did work** (a clean run; an exhausted failure does not, so it takes the
    /// interval rather than hot-looping on an immediately-re-claimable unit).
    fn run_unit_inner(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
        me: &str,
    ) -> bool {
        let facts = self.run_attempts(runner, stop, unit);
        let clean = facts.succeeded();
        // The fire is over (timed by the runner's own span); bracket the terminal
        // lifecycle — the `on_done`/`on_fail` actions and their round-trips — as non-fire
        // service-thread work so it feeds the activity sparkline. Around, never over, the
        // fire — no double-count. The last attempt's `facts` ride into the dispatch.
        let started = std::time::Instant::now();
        let actions = if clean { &self.on_done } else { &self.on_fail };
        if let Err(e) = apply_actions(&*self.client, &unit.repo, unit.number, actions, me, &facts) {
            self.log_err(&e);
        }
        self.report.service_busy(started.elapsed());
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

    /// Prepare a fresh per-unit-attempt scratch directory (task brief + issue
    /// number), then run the service workflow once against it.
    fn run_one_attempt(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
        n: u32,
    ) -> RunFacts {
        // Mint the §5 run name (`…-issue-<number>-<attempt>`) once, so the dir and the
        // run token share it; `unit_key` stays the claim identity and is untouched (§6a).
        let name = unit_run_name(
            &*self.naming_clock,
            &self.scratch_root,
            RUN_KIND,
            unit.number.to_string(),
            n,
        );
        let scratch = self.prepare_scratch(unit, &name);
        // Open this attempt's `run.log` inside the dir `prepare_scratch` just minted and
        // install it into the tee for the run's extent (ADR-0050 §3/§4); the guard clears
        // the tee on the way out.
        let _run_log = RunFileLog::open(self.run_log.as_ref(), &self.scratch_root, &name);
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
        runner.run_once_facts(&ctx)
    }

    /// Create the scratch directory (named by the §5 grammar) and write the task brief
    /// and issue number into it. Best-effort: a write failure is logged and surfaces
    /// later as a fault.
    fn prepare_scratch(&self, unit: &Unit, name: &str) -> PathBuf {
        let dir = self.scratch_root.join(name);
        let issue_dir = dir.join(ISSUE_DIR);
        if let Err(e) = std::fs::create_dir_all(&issue_dir)
            .and_then(|()| std::fs::write(dir.join(TASK_FILE), brief_text(&unit.title, &unit.body)))
            .and_then(|()| std::fs::write(issue_dir.join(NUMBER_FILE), unit.number.to_string()))
        {
            let key = unit_key(&unit.repo, unit.number);
            self.diagnose(&format!(
                "afkd: github could not prepare scratch for {key}: {e}"
            ));
        }
        dir
    }
}

impl Trigger for GithubIssueTrigger {
    fn drive(&self, runner: &(dyn StepsRunner + Sync), clock: &dyn Clock, stop: &StopToken) {
        // The claim identity, resolved lazily once (so the factory stays
        // network-free and hermetic `validate` is preserved).
        let mut me: Option<String> = None;
        // Whether the one-time stale-claim reap has run this `drive` (ADR-0059): it
        // needs `me` and the network, so it rides the first successful poll tick, once.
        let mut reaped = false;
        // Strictly serial: each poll claims at most one issue and runs it to completion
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
                    self.reap_stale_claims(&me);
                    reaped = true;
                }
                // Report the poll round-trip (issue list/fetch + the claim and its `on_claim`
                // actions) as non-fire service-thread work so a polling tick feeds the
                // activity sparkline. The fire and terminal lifecycle are timed separately
                // inside `run_unit`, so this brackets around, not over, them — no double-count.
                let started = std::time::Instant::now();
                // Open the in-flight span before the (slow, claiming) poll so the sparkline
                // animates while it runs, not only when its `service_busy` completion lands.
                self.report.service_busy_started();
                let unit = self.poll(&me);
                self.report.service_busy(started.elapsed());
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
        /// Every duration handed to `wait`, in call order — the seam the cadence test
        /// reads back to check a working beat re-polls (ZERO) while a failed one waits
        /// the interval.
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

    /// A runner that returns crafted [`RunFacts`] from `run_once_facts` — the value the
    /// drive loop threads to the terminal lifecycle dispatch.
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

    /// A reporter double recording each non-fire `service_busy` span (ms) in `spans` and
    /// each `service_busy_started` open in `starts` — kept separate from
    /// [`RecordingReporter`], whose exact-match `events()` vectors must not gain a `busy:`
    /// entry on every poll/lifecycle run.
    #[derive(Default)]
    struct BusyRecorder {
        spans: Mutex<Vec<u128>>,
        starts: Mutex<u32>,
    }
    impl afkd_engine::report::Reporter for BusyRecorder {
        fn service_armed(&self, _: &str) {}
        fn service_paused(&self, _: &str, _: bool) {}
        fn service_stopping(&self, _: &str) {}
        fn fire_started(&self, _: &str) {}
        fn step_entered(&self, _: &str, _: &str) {}
        fn fire_ok(&self, _: &str, _: std::time::Duration) {}
        fn fire_failed(&self, _: &str, _: &str, _: std::time::Duration) {}
        fn agent_finished(&self, _: &str, _: Option<u32>, _: Option<u64>, _: Option<f64>) {}
        fn service_error(&self, _: &str, _: &str) {}
        fn service_crashed(&self, _: &str, _: &str) {}
        fn service_busy_started(&self, _: &str) {
            *lock(&self.starts) += 1;
        }
        fn service_busy(&self, _: &str, elapsed: std::time::Duration) {
            lock(&self.spans).push(elapsed.as_millis());
        }
    }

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
        }
    }

    /// A trigger over a shared [`MockClient`] whose own diagnostics route into a
    /// capture sink + recorder.
    struct Harness {
        _tmp: TempDir,
        client: Arc<MockClient>,
        capture: Arc<CaptureSink>,
        recorder: Arc<RecordingReporter>,
        trigger: GithubIssueTrigger,
    }
    impl Harness {
        fn new(cfg: GithubConfig, me: &str) -> Self {
            let tmp = TempDir::new().unwrap();
            let client = Arc::new(MockClient::new(me));
            let capture = Arc::new(CaptureSink(Mutex::new(Vec::new())));
            let recorder = Arc::new(RecordingReporter(Mutex::new(Vec::new())));
            let trigger = GithubIssueTrigger::new(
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
            .any(|a| matches!(a, Action::AddAssignees { assignees, .. } if assignees == &vec!["me".to_string()])));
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
        // A rival lands alongside our claim add: the re-read shows a rival assigned.
        h.client.rival_claims_next("rival");

        assert!(h.trigger.poll("me").is_none());
        // We released the claim label rather than seizing the issue.
        assert!(!h.client.has_label(1, "afkd/claimed"));
        // And removed only ourselves; the rival keeps their assignment.
        assert_eq!(h.client.assignees_of(1), vec!["rival".to_string()]);
    }

    #[test]
    fn a_malformed_repo_claims_nothing() {
        let h = Harness::new(cfg("not-a-repo", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        assert!(h.trigger.poll("me").is_none());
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
            .run_unit(&runner, &StopToken::new(), &unit(1), "me");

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
        let trigger = GithubIssueTrigger::new(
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
        let facts = h
            .trigger
            .run_one_attempt(&runner, &StopToken::new(), &unit(4), 1);
        assert_eq!(facts.outcome, Signal::Proceed);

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
    fn attempt_thread_is_stable_per_unit_and_distinct_across_units() {
        // The pre-run thread (ADR-0067) keys the same conversation across every fire of an
        // issue and separates one issue from another. It is the stable `unit_key`, NOT the
        // run token: two fires on the same unit (n=1, n=2) draw distinct tokens yet the
        // same thread.
        let h = Harness::new(cfg("acme/widgets", 1, vec![], vec![], vec![]), "me");
        let runner = ScriptRunner::new([Signal::Proceed, Signal::Proceed]);
        h.trigger
            .run_one_attempt(&runner, &StopToken::new(), &unit(4), 1);
        h.trigger
            .run_one_attempt(&runner, &StopToken::new(), &unit(4), 2);
        let other = ScriptRunner::new([Signal::Proceed]);
        h.trigger
            .run_one_attempt(&other, &StopToken::new(), &unit(9), 1);

        let seen = runner.seen();
        assert_eq!(seen[0].thread.as_deref(), Some("acme/widgets#4"));
        assert_eq!(seen[1].thread.as_deref(), Some("acme/widgets#4"));
        assert_ne!(seen[0].run_token, seen[1].run_token);
        assert_eq!(other.seen()[0].thread.as_deref(), Some("acme/widgets#9"));
    }

    #[test]
    fn an_attempts_run_facts_reach_the_terminal_dispatch() {
        // The run's already-computed facts (cost/turns/tokens/outcome) ride out of the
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
        });
        let facts = h.trigger.run_attempts(&runner, &StopToken::new(), &unit(4));
        assert!(facts.succeeded());
        assert!((facts.cost - 0.42).abs() < 1e-9, "cost {}", facts.cost);
        assert_eq!(facts.turns, Some(3));
        assert_eq!(facts.tokens, Some(120));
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
        // as its scratch dir, holding the attempt's `run.log` INSIDE it (never a
        // sibling), opened via the injected file-log tee.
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
            minute: 0,
            second: 0,
            millis: 338,
        });
        let trigger = GithubIssueTrigger::new(
            Box::new(Arc::clone(&client)),
            &cfg("acme/widgets", 1, vec![], vec![], vec![]),
            tmp.path().join("work"),
            &scratch_root,
        )
        .with_naming_clock(Arc::new(clock))
        .with_run_log(Some(Arc::clone(&tee)));
        let runner = ScriptRunner::new([Signal::Proceed]);

        trigger.run_one_attempt(&runner, &StopToken::new(), &unit(42), 1);

        let dir = scratch_root.join("260708-090000-issue-42-1");
        assert!(dir.is_dir(), "the grammar-named scratch dir exists");
        assert!(
            dir.join("run.log").is_file(),
            "`run.log` sits inside the run dir"
        );
        // The log is no longer a sibling of the run dir.
        assert!(!scratch_root.join("260708-090000-issue-42-1.log").exists());
        // The run saw exactly that dir as its scratch.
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
    fn a_poll_tick_and_a_lifecycle_action_each_report_service_busy() {
        // Acceptance: a polling tick and a trigger lifecycle action each bump the activity
        // sparkline the same way a run{} does — each emits a non-fire `service_busy` span,
        // distinct from the fire (which the runner times on its own).
        let tmp = TempDir::new().unwrap();
        let client = Arc::new(MockClient::new("me"));
        let recorder = Arc::new(BusyRecorder::default());
        let trigger = GithubIssueTrigger::new(
            Box::new(Arc::clone(&client)),
            &cfg(
                "acme/widgets",
                1,
                vec![
                    LifecycleAction::AssignMe,
                    LifecycleAction::LabelAdd("afkd/claimed".into()),
                ],
                vec![LifecycleAction::Close],
                vec![],
            ),
            tmp.path().join("work"),
            tmp.path().join("scratch"),
        )
        .with_report(ReportHandle::new(
            Arc::clone(&recorder) as Arc<dyn afkd_engine::report::Reporter>,
            "svc",
        ));
        client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        let runner = ScriptRunner::new([Signal::Proceed]);
        // poll (Elapsed) -> claim + on_claim -> run -> on_done(Close); then Interrupt.
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Interrupted]);
        let stop = StopToken::new();

        trigger.drive(&runner, &clock, &stop);

        // Exactly two non-fire busy spans: the poll round-trip (issue fetch + the claim
        // and its `on_claim` assign/label) and the terminal lifecycle (`on_done` close).
        // The fire between them is timed separately.
        let spans = lock(&recorder.spans).clone();
        assert_eq!(
            spans.len(),
            2,
            "a poll tick and a lifecycle action each report one service_busy, got {spans:?}",
        );
        // The single poll tick opens exactly one in-flight span (`service_busy_started`)
        // before its completion, so the sparkline animates the claim as it runs. The
        // lifecycle action is unpaired.
        assert_eq!(
            *lock(&recorder.starts),
            1,
            "the poll tick opens exactly one in-flight busy span before completing",
        );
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
    //
    // The plain-`bool` representative for the five forge triggers whose `run_unit_inner`
    // returns the `clean` bool directly (no `Outcome` enum). A single-unit-then-Interrupt
    // script observes no duration difference by run count alone, so these read the
    // recorded waits back: a clean beat re-polls (ZERO), a failed beat takes the interval.

    /// A config with a distinct 180s poll interval, so a re-poll (`ZERO`) is
    /// unmistakable from an interval-length wait in the recorded `waits`.
    fn cadence_cfg(max_attempts: u32) -> GithubConfig {
        GithubConfig {
            poll_interval: DurationSpec::Fixed(Duration::from_secs(180)),
            ..cfg("acme/widgets", max_attempts, vec![], vec![], vec![])
        }
    }

    #[test]
    fn drive_repolls_immediately_after_a_clean_run() {
        // A poll that ran an issue to a clean finish re-polls IMMEDIATELY (a drained
        // backlog keeps flowing) rather than sleeping the interval. No settle wait in the
        // forge path, so the recorded waits are [poll_interval, re-poll]; re-poll is ZERO.
        let h = Harness::new(cadence_cfg(1), "me");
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
    fn drive_takes_the_interval_after_a_failed_run() {
        // The failure rule (the card's decided edge): an exhausted issue typically stays
        // immediately re-claimable, so re-polling on failure would hot-loop the forge API.
        // A `max_attempts=1` `Fault` run exhausts the unit, so the next wait is the full
        // jittered interval (180s here), never ZERO.
        let h = Harness::new(cadence_cfg(1), "me");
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
        // A `repo` with no `owner/name` shape resolves to no repos: a poll claims
        // nothing (rather than panicking).
        let h = Harness::new(cfg("not-a-repo", 1, vec![], vec![], vec![]), "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd/ready"]);
        assert!(h.trigger.poll("me").is_none());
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

        let unit = h.trigger.poll("me").expect("claimed anyway");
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
            title: "Just a title".into(),
            body: "   ".into(),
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
