//! The GitLab **issue** trigger (`gitlab`, ADR-0041): an effectful provider adapter
//! implementing the engine's unchanged [`Trigger`] seam.
//!
//! It polls a project through the mockable [`GitlabClient`] seam for issues that are
//! **open** and carry the configured **source label**, claims one via the native
//! assignee + `afkd::claimed`-label claim (the race-detecting `PUT` + re-read runs
//! here, before `on_pick`), and launches it as a tracked background unit. Its
//! logic — eligibility, the claim, lifecycle reflection, the in-flight set — is
//! unit-tested with **no network** by driving it against
//! [`MockClient`](crate::client::MockClient) and a fake clock.
//!
//! Work is only ever claimed from the source-labelled, unclaimed set; an issue
//! already carrying `afkd::claimed` is never re-picked. Unlike Gitea there is **no
//! group-wide polling** — a GitLab trigger addresses a single `project`; a project
//! that resolves to no target claims nothing.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::log::{stdio_sink, LogSink, LogStream};
use afkd_engine::report::ReportHandle;
use afkd_engine::signal::Signal;
use afkd_engine::step::StepsRunner;
use afkd_engine::sync::StopToken;
use afkd_engine::trigger::Trigger;

use crate::client::{GitlabClient, GitlabError, Issue, ItemKind, Project, User};
use crate::common::{
    apply_actions, claim_item, creds_env, lock, panic_message, sanitize, unit_key, SlotGuard,
    CLAIMED_LABEL, ENV_ISSUE_NUMBER, ENV_PROJECT, ENV_SCRATCH_DIR, ISSUE_DIR, NUMBER_FILE,
    TASK_FILE,
};
use crate::settings::{GitlabConfig, LifecycleAction};

/// One issue taken on as a unit of work.
struct Unit {
    iid: u64,
    title: String,
    body: String,
}

/// The GitLab issue trigger.
pub struct GitlabIssueTrigger {
    client: Box<dyn GitlabClient>,
    project: Project,
    source_label: String,
    poll_interval: Duration,
    max_in_flight: usize,
    max_attempts: u32,
    on_pick: Vec<LifecycleAction>,
    on_done: Vec<LifecycleAction>,
    on_fail: Vec<LifecycleAction>,
    /// Root the per-unit-attempt scratch directories are created under.
    scratch_root: PathBuf,
    /// Working directory each run uses (the service root).
    working_dir: PathBuf,
    /// Credentials merged into every run's environment (token + base URL).
    creds_env: BTreeMap<String, String>,
    /// Where this trigger's own diagnostics go. Stamped via [`with_sink`](Self::with_sink).
    sink: Arc<dyn LogSink>,
    /// The status-signal destination for those diagnostics (a non-fire
    /// `service_error`). Stamped via [`with_report`](Self::with_report).
    report: ReportHandle,
}

impl GitlabIssueTrigger {
    /// Build a trigger for `cfg`, talking to GitLab through `client`.
    ///
    /// `working_dir` is the service root each run uses; `scratch_root` is where
    /// per-unit-attempt scratch directories are created.
    pub fn new(
        client: Box<dyn GitlabClient>,
        cfg: &GitlabConfig,
        working_dir: impl Into<PathBuf>,
        scratch_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            client,
            project: Project::new(cfg.project.clone()),
            source_label: cfg.source_label.clone(),
            poll_interval: cfg.poll_interval,
            max_in_flight: cfg.max_in_flight.max(1) as usize,
            max_attempts: cfg.max_attempts.max(1),
            on_pick: cfg.on_pick.clone(),
            on_done: cfg.on_done.clone(),
            on_fail: cfg.on_fail.clone(),
            scratch_root: scratch_root.into(),
            working_dir: working_dir.into(),
            creds_env: creds_env(cfg),
            sink: stdio_sink(),
            report: ReportHandle::noop(),
        }
    }

    /// Route this trigger's own diagnostics into `sink`. The headless default is
    /// the console [`stdio_sink`].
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

    /// Surface one of the trigger's own diagnostics: a sink line plus a non-fire
    /// `service_error` signal (never a raw terminal write).
    fn diagnose(&self, msg: &str) {
        self.sink
            .write_line(LogStream::Stderr, format!("{msg}\n").as_bytes());
        self.report.service_error(msg);
    }

    fn log_err(&self, err: &GitlabError) {
        self.diagnose(&format!("afkd: {err}"));
    }

    /// Resolve the authenticated user (the claim identity), logging on failure.
    /// Called lazily once at drive start so the factory stays network-free.
    fn resolve_me(&self) -> Option<User> {
        match self.client.current_user() {
            Ok(user) => Some(user),
            Err(e) => {
                self.log_err(&e);
                None
            }
        }
    }

    /// One poll's bookkeeping: when below the ceiling, claim the next eligible
    /// issue. Returns the unit to launch (already recorded in `in_flight`), or
    /// `None`. Forge failures are logged with their stage and swallowed.
    fn poll(&self, in_flight: &Mutex<HashSet<String>>, me: &User) -> Option<Unit> {
        let busy = lock(in_flight).clone();
        if busy.len() >= self.max_in_flight {
            return None;
        }
        match self.try_claim_next(&busy, in_flight, me) {
            Ok(unit) => unit,
            Err(e) => {
                self.log_err(&e);
                None
            }
        }
    }

    /// Find the first eligible issue in the polled project and claim it.
    fn try_claim_next(
        &self,
        busy: &HashSet<String>,
        in_flight: &Mutex<HashSet<String>>,
        me: &User,
    ) -> Result<Option<Unit>, GitlabError> {
        let issues = self
            .client
            .list_issues(&self.project, "opened", &self.source_label)?;
        for issue in issues {
            if !self.eligible(&issue, busy) {
                continue;
            }
            if claim_item(&*self.client, &self.project, ItemKind::Issue, issue.iid, me)? {
                // First claim of this issue: on_pick runs now.
                if let Err(e) = apply_actions(
                    &*self.client,
                    &self.project,
                    ItemKind::Issue,
                    issue.iid,
                    &self.on_pick,
                    me,
                ) {
                    self.log_err(&e);
                }
                lock(in_flight).insert(unit_key(&self.project, issue.iid));
                return Ok(Some(Unit {
                    iid: issue.iid,
                    title: issue.title,
                    body: issue.body,
                }));
            }
            // Lost the race for this issue; try the next one.
        }
        Ok(None)
    }

    /// Whether `issue` is claimable: open, not already `afkd::claimed`, not in
    /// flight. (The `state`/`labels` filter is also applied server-side, but the
    /// mock returns the seeded set, so the guard is enforced here too.)
    fn eligible(&self, issue: &Issue, busy: &HashSet<String>) -> bool {
        issue.state == "opened"
            && !issue.has_label(CLAIMED_LABEL)
            && !busy.contains(&unit_key(&self.project, issue.iid))
    }

    /// Run one unit, guaranteeing the in-flight slot is released on every exit
    /// path. The [`SlotGuard`] frees the slot on a normal return and on an unwind,
    /// so a panic can never strand the only slot under `max_in_flight = 1`. A
    /// caught panic is surfaced as a non-fire diagnostic; the `catch_unwind` runs
    /// inside a [`RecoveryScope`](afkd_engine::recover::RecoveryScope) so an
    /// interactive front-end's global panic hook stands down (ADR-0024).
    fn run_unit(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
        in_flight: &Mutex<HashSet<String>>,
        me: &User,
    ) {
        let _slot = SlotGuard {
            in_flight,
            key: unit_key(&self.project, unit.iid),
        };
        let outcome = {
            let _recover = afkd_engine::recover::RecoveryScope::enter();
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.run_unit_inner(runner, stop, unit, me);
            }))
        };
        if let Err(payload) = outcome {
            self.diagnose(&format!(
                "afkd: unit panicked during run/wind-down: {}",
                panic_message(payload.as_ref())
            ));
        }
    }

    /// The unit body: attempts until clean or exhausted, then the terminal
    /// lifecycle (`on_done` clean, `on_fail` otherwise). Slot release is the
    /// caller's [`SlotGuard`]'s job, so this never touches `in_flight`.
    fn run_unit_inner(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
        me: &User,
    ) {
        let clean = self.run_attempts(runner, stop, unit);
        let actions = if clean { &self.on_done } else { &self.on_fail };
        if let Err(e) = apply_actions(
            &*self.client,
            &self.project,
            ItemKind::Issue,
            unit.iid,
            actions,
            me,
        ) {
            self.log_err(&e);
        }
    }

    /// Run up to `max_attempts` attempts, stopping on the first clean run.
    fn run_attempts(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
    ) -> bool {
        for n in 1..=self.max_attempts {
            match self.run_one_attempt(runner, stop, unit, n) {
                Signal::Proceed | Signal::Break => return true,
                Signal::Fault(_) => {}
            }
        }
        false
    }

    /// Prepare a fresh per-unit-attempt scratch directory (task brief + issue iid),
    /// then run the service workflow once against it.
    fn run_one_attempt(
        &self,
        runner: &(dyn StepsRunner + Sync),
        stop: &StopToken,
        unit: &Unit,
        n: u32,
    ) -> Signal {
        let key = unit_key(&self.project, unit.iid);
        let scratch = self.prepare_scratch(unit, n);
        let token = RunToken::new(format!("{}-{n}", sanitize(&key)));
        let mut ctx = RunContext::new(self.working_dir.clone(), &scratch, token);
        ctx.extra_env = self.creds_env.clone();
        ctx.extra_env
            .insert(ENV_PROJECT.to_string(), self.project.raw().to_string());
        ctx.extra_env
            .insert(ENV_ISSUE_NUMBER.to_string(), unit.iid.to_string());
        ctx.extra_env.insert(
            ENV_SCRATCH_DIR.to_string(),
            scratch.to_string_lossy().into_owned(),
        );
        ctx = ctx.with_stop(stop.clone());
        runner.run_once(&ctx)
    }

    /// Create the scratch directory and write the task brief + issue iid into it.
    /// Best-effort: a write failure is logged and surfaces later as a fault.
    fn prepare_scratch(&self, unit: &Unit, n: u32) -> PathBuf {
        let key = unit_key(&self.project, unit.iid);
        let dir = self.scratch_root.join(format!("{}-{n}", sanitize(&key)));
        let issue_dir = dir.join(ISSUE_DIR);
        if let Err(e) = std::fs::create_dir_all(&issue_dir)
            .and_then(|()| std::fs::write(dir.join(TASK_FILE), brief_text(&unit.title, &unit.body)))
            .and_then(|()| std::fs::write(issue_dir.join(NUMBER_FILE), unit.iid.to_string()))
        {
            self.diagnose(&format!(
                "afkd: gitlab could not prepare scratch for {key}: {e}"
            ));
        }
        dir
    }
}

impl Trigger for GitlabIssueTrigger {
    fn drive(&self, runner: &(dyn StepsRunner + Sync), clock: &dyn Clock, stop: &StopToken) {
        let in_flight: Mutex<HashSet<String>> = Mutex::new(HashSet::new());
        // The claim identity, resolved lazily once (so the factory stays
        // network-free and hermetic `validate` is preserved).
        let mut me: Option<User> = None;
        thread::scope(|scope| loop {
            match clock.wait(self.poll_interval, stop) {
                WaitOutcome::Interrupted => break,
                WaitOutcome::Elapsed => {
                    if me.is_none() {
                        me = self.resolve_me();
                    }
                    let Some(me) = me.clone() else {
                        continue;
                    };
                    if let Some(unit) = self.poll(&in_flight, &me) {
                        let in_flight = &in_flight;
                        scope.spawn(move || self.run_unit(runner, stop, &unit, in_flight, &me));
                    }
                }
            }
        });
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
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;
    use tempfile::TempDir;

    // --- Test doubles (the engine's are private to its crate). ---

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
        project: &str,
        max_in_flight: u32,
        max_attempts: u32,
        on_pick: Vec<LifecycleAction>,
        on_done: Vec<LifecycleAction>,
        on_fail: Vec<LifecycleAction>,
    ) -> GitlabConfig {
        GitlabConfig {
            base_url: "https://gitlab.example.com".into(),
            project: project.into(),
            token: "PAT".into(),
            source_label: "afkd::ready".into(),
            author_me: false,
            max_in_flight,
            max_attempts,
            poll_interval: Duration::from_secs(30),
            on_pick,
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
        trigger: GitlabIssueTrigger,
    }
    impl Harness {
        fn new(cfg: GitlabConfig, me_id: u64, me_name: &str) -> Self {
            let tmp = TempDir::new().unwrap();
            let client = Arc::new(MockClient::new(me_id, me_name));
            let capture = Arc::new(CaptureSink(Mutex::new(Vec::new())));
            let recorder = Arc::new(RecordingReporter(Mutex::new(Vec::new())));
            let trigger = GitlabIssueTrigger::new(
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

    fn me() -> User {
        User {
            id: 1,
            username: "me".into(),
        }
    }

    fn empty_in_flight() -> Mutex<HashSet<String>> {
        Mutex::new(HashSet::new())
    }

    fn project() -> Project {
        Project::new("group/widgets")
    }

    fn unit(iid: u64) -> Unit {
        Unit {
            iid,
            title: "T".into(),
            body: "B".into(),
        }
    }

    // --- Eligibility + the claim ---

    #[test]
    fn only_open_source_labelled_unclaimed_issues_are_eligible() {
        let h = Harness::new(cfg("group/widgets", 1, 1, vec![], vec![], vec![]), 1, "me");
        // Eligible.
        h.client.add_issue(1, "Fix", "do it", &["afkd::ready"]);
        // Already claimed → never re-picked.
        h.client
            .add_issue(2, "Other", "", &["afkd::ready", "afkd::claimed"]);
        let in_flight = empty_in_flight();

        let unit = h.trigger.poll(&in_flight, &me()).expect("claimed");
        assert_eq!(unit.iid, 1);
        assert!(lock(&in_flight).contains(&unit_key(&project(), 1)));
        // The claimed issue (2) is never picked even on a second poll.
        assert!(h.trigger.poll(&in_flight, &me()).is_none());
    }

    #[test]
    fn claim_runs_on_pick_assign_and_label() {
        let h = Harness::new(
            cfg(
                "group/widgets",
                1,
                1,
                vec![
                    LifecycleAction::AssignMe,
                    LifecycleAction::LabelAdd("afkd::claimed".into()),
                ],
                vec![],
                vec![],
            ),
            1,
            "me",
        );
        h.client.add_issue(1, "Fix", "do it", &["afkd::ready"]);
        let in_flight = empty_in_flight();

        h.trigger.poll(&in_flight, &me()).expect("claimed");
        // The claim assigned us (by id) and added the claimed label.
        assert!(h.client.actions().iter().any(|a| matches!(
            a,
            Action::Assign { ids, .. } if ids == &vec![1]
        )));
        assert!(h.client.actions().iter().any(|a| matches!(
            a,
            Action::Label { name, .. } if name == "afkd::claimed"
        )));
    }

    #[test]
    fn lost_claim_race_releases_and_skips() {
        let h = Harness::new(cfg("group/widgets", 1, 1, vec![], vec![], vec![]), 1, "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd::ready"]);
        // A rival (a different assignee id) overwrites our claim PUT.
        h.client.rival_claims_next(99);
        let in_flight = empty_in_flight();

        assert!(h.trigger.poll(&in_flight, &me()).is_none());
        assert!(lock(&in_flight).is_empty());
        // We released the claim label rather than seizing the issue.
        assert!(!h.client.has_label(ItemKind::Issue, 1, "afkd::claimed"));
    }

    #[test]
    fn max_in_flight_bounds_concurrency() {
        let h = Harness::new(cfg("group/widgets", 1, 1, vec![], vec![], vec![]), 1, "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd::ready"]);
        let in_flight = empty_in_flight();
        lock(&in_flight).insert("other#9".to_string()); // already at the ceiling
        assert!(h.trigger.poll(&in_flight, &me()).is_none());
    }

    // --- Lifecycle on terminal outcomes (run_unit) ---

    #[test]
    fn clean_run_applies_on_done_close() {
        let h = Harness::new(
            cfg(
                "group/widgets",
                1,
                1,
                vec![],
                vec![LifecycleAction::Close],
                vec![],
            ),
            1,
            "me",
        );
        h.client.add_issue(1, "Fix", "do it", &["afkd::ready"]);
        let runner = ScriptRunner::new([Signal::Proceed]);
        let in_flight = empty_in_flight();
        lock(&in_flight).insert(unit_key(&project(), 1));

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), &in_flight, &me());

        assert!(h.client.actions().iter().any(|a| matches!(
            a,
            Action::State { event, .. } if event == "close"
        )));
        assert!(!lock(&in_flight).contains(&unit_key(&project(), 1)));
    }

    #[test]
    fn failed_run_applies_on_fail_label_remove_by_name_and_unassign() {
        let h = Harness::new(
            cfg(
                "group/widgets",
                1,
                1,
                vec![],
                vec![],
                vec![
                    LifecycleAction::LabelRemove("afkd::claimed".into()),
                    LifecycleAction::Unassign,
                ],
            ),
            1,
            "me",
        );
        h.client
            .add_issue(1, "Fix", "do it", &["afkd::ready", "afkd::claimed"]);
        let runner = ScriptRunner::new([Signal::Fault("boom".into())]);
        let in_flight = empty_in_flight();
        lock(&in_flight).insert(unit_key(&project(), 1));

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), &in_flight, &me());

        // on_fail removed the claimed label BY NAME and cleared the assignees.
        assert!(h.client.actions().iter().any(|a| matches!(
            a,
            Action::Unlabel { name, .. } if name == "afkd::claimed"
        )));
        assert!(h.client.actions().iter().any(|a| matches!(
            a,
            Action::Assign { ids, .. } if ids.is_empty()
        )));
        assert!(!h.client.has_label(ItemKind::Issue, 1, "afkd::claimed"));
    }

    #[test]
    fn attempts_stop_on_first_clean() {
        let h = Harness::new(
            cfg(
                "group/widgets",
                1,
                3,
                vec![],
                vec![LifecycleAction::Close],
                vec![],
            ),
            1,
            "me",
        );
        h.client.add_issue(1, "Fix", "do it", &["afkd::ready"]);
        let runner = ScriptRunner::new([Signal::Fault("boom".into()), Signal::Proceed]);
        let in_flight = empty_in_flight();
        lock(&in_flight).insert(unit_key(&project(), 1));

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), &in_flight, &me());
        // Two attempts ran (fault, then clean), then on_done closed.
        assert_eq!(runner.seen().len(), 2);
        assert!(h.client.actions().iter().any(|a| matches!(
            a,
            Action::State { event, .. } if event == "close"
        )));
    }

    // --- Slot release on panic + diagnostics ---

    #[test]
    fn a_unit_panic_releases_the_slot_and_surfaces_a_service_error() {
        let h = Harness::new(cfg("group/widgets", 1, 1, vec![], vec![], vec![]), 1, "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd::ready"]);
        let in_flight = empty_in_flight();
        lock(&in_flight).insert(unit_key(&project(), 1));
        // A forge call panics mid-wind-down (the on_done close), after the run.
        h.client.panic_on("set state");
        let cfg_close = cfg(
            "group/widgets",
            1,
            1,
            vec![],
            vec![LifecycleAction::Close],
            vec![],
        );
        // Rebuild the trigger with an on_done that will hit the panicking stage.
        let trigger = GitlabIssueTrigger::new(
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

        trigger.run_unit(&runner, &StopToken::new(), &unit(1), &in_flight, &me());

        // The slot is freed despite the panic.
        assert!(lock(&in_flight).is_empty());
        // Exactly one captured line + one non-fire service_error; no fire_failed.
        assert!(h.captured().iter().any(|l| l.contains("panicked")));
        let events = h.events();
        assert!(events.iter().any(|e| e.starts_with("service_error:svc:")));
        assert!(!events.iter().any(|e| e.starts_with("fire_failed")));
    }

    #[test]
    fn a_recovered_unit_panic_runs_under_a_recovery_scope() {
        let h = Harness::new(cfg("group/widgets", 1, 1, vec![], vec![], vec![]), 1, "me");
        let recovering = Arc::new(AtomicBool::new(false));
        let runner = PanicRunner {
            recovering_at_run: recovering.clone(),
        };
        let in_flight = empty_in_flight();
        lock(&in_flight).insert(unit_key(&project(), 1));

        h.trigger
            .run_unit(&runner, &StopToken::new(), &unit(1), &in_flight, &me());

        assert!(
            recovering.load(Ordering::SeqCst),
            "the unit body must run inside a RecoveryScope so the panic hook stands down"
        );
        assert!(lock(&in_flight).is_empty());
        assert!(h.events().iter().any(|e| e.contains("panicked")));
    }

    // --- Env + scratch threading ---

    #[test]
    fn run_env_carries_number_creds_and_writes_the_scratch_number() {
        let h = Harness::new(cfg("group/widgets", 1, 1, vec![], vec![], vec![]), 1, "me");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let signal = h
            .trigger
            .run_one_attempt(&runner, &StopToken::new(), &unit(4), 1);
        assert_eq!(signal, Signal::Proceed);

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
        // The number + project + creds reach the run environment.
        assert_eq!(
            base.extra_env.get(ENV_ISSUE_NUMBER).map(String::as_str),
            Some("4")
        );
        assert_eq!(
            base.extra_env.get(ENV_PROJECT).map(String::as_str),
            Some("group/widgets")
        );
        assert_eq!(
            base.extra_env
                .get(crate::common::ENV_TOKEN)
                .map(String::as_str),
            Some("PAT")
        );
        assert!(base.extra_env.contains_key(ENV_SCRATCH_DIR));
    }

    // --- Error swallowing + the drive loop ---

    #[test]
    fn a_poll_forge_error_is_swallowed_and_logged() {
        let h = Harness::new(cfg("group/widgets", 1, 1, vec![], vec![], vec![]), 1, "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd::ready"]);
        h.client.fail("list issues");
        let in_flight = empty_in_flight();

        assert!(h.trigger.poll(&in_flight, &me()).is_none());
        h.client.clear_failure();
        assert!(h.trigger.poll(&in_flight, &me()).is_some());
        assert!(h
            .events()
            .iter()
            .any(|e| e.starts_with("service_error:svc:")));
    }

    #[test]
    fn drive_claims_runs_and_finishes_one_issue_end_to_end() {
        let h = Harness::new(
            cfg(
                "group/widgets",
                1,
                1,
                vec![
                    LifecycleAction::AssignMe,
                    LifecycleAction::LabelAdd("afkd::claimed".into()),
                ],
                vec![LifecycleAction::Close],
                vec![],
            ),
            1,
            "me",
        );
        h.client.add_issue(1, "Fix", "do it", &["afkd::ready"]);
        let runner = ScriptRunner::new([Signal::Proceed]);
        // poll (Elapsed) -> claim + run; next poll Interrupt.
        let clock = StepClock::new([WaitOutcome::Elapsed, WaitOutcome::Interrupted]);
        let stop = StopToken::new();

        h.trigger.drive(&runner, &clock, &stop);

        assert_eq!(runner.seen().len(), 1);
        assert!(h.client.actions().iter().any(|a| matches!(
            a,
            Action::State { event, .. } if event == "close"
        )));
    }

    #[test]
    fn drive_with_an_unresolvable_user_claims_nothing() {
        // If `current_user` fails, the claim identity never resolves, so the loop
        // polls nothing and drains cleanly (no panic, no claim).
        let h = Harness::new(cfg("group/widgets", 1, 1, vec![], vec![], vec![]), 1, "me");
        h.client.add_issue(1, "Fix", "do it", &["afkd::ready"]);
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

    #[test]
    fn an_on_pick_failure_is_logged_but_the_issue_is_still_taken_on() {
        // `on_pick` runs after a won claim; a failure there is logged and swallowed,
        // and the unit is still returned. Use a `close` on_pick the claim itself does
        // not perform and fail that stage.
        let h = Harness::new(
            cfg(
                "group/widgets",
                1,
                1,
                vec![LifecycleAction::Close],
                vec![],
                vec![],
            ),
            1,
            "me",
        );
        h.client.add_issue(1, "Fix", "do it", &["afkd::ready"]);
        h.client.fail("set state");
        let in_flight = empty_in_flight();

        let unit = h.trigger.poll(&in_flight, &me()).expect("claimed anyway");
        assert_eq!(unit.iid, 1);
        assert!(h
            .events()
            .iter()
            .any(|e| e.starts_with("service_error:svc:")));
    }

    #[test]
    fn a_bodyless_issue_briefs_with_just_the_title() {
        // An issue whose body is blank writes the title alone as the brief.
        let h = Harness::new(cfg("group/widgets", 1, 1, vec![], vec![], vec![]), 1, "me");
        let runner = ScriptRunner::new([Signal::Proceed]);
        let bare = Unit {
            iid: 9,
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
}
