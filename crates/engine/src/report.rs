//! The observer seam: a fire-and-forget [`Reporter`] the supervisor drives so an
//! attached front-end (the `afkd-tui` dashboard, ADR-0024) can watch a run
//! without the engine learning the front-end exists.
//!
//! This is a **leaf** module (ADR-0005 decision 8): it depends on nothing else in
//! the crate, so [`crate::context`] may carry a [`ReportHandle`] exactly as it
//! carries the [`crate::sync::StopToken`] and the confinement stack. The seam is
//! **OS-free and vendor-blind** — every method is `&self`, returns `()`, names no
//! TTY, no `std::process`, and no render vocabulary, and the default
//! [`NoopReporter`] is zero-cost, so a run with no observer attached behaves
//! exactly as before.
//!
//! The **completion** events carry an engine-measured `elapsed`
//! ([`run_ok`](Reporter::run_ok)/[`run_failed`](Reporter::run_failed)) as
//! data — the authoritative run duration the supervisor brackets with a plain
//! span (ADR-0024). It is carried as a value, not a clock: no method exposes a
//! time *source*, the seam stays OS-free and vendor-blind, and the front-end
//! model stays a deterministic fold that reads no clock. Uptime and
//! arrival-stamped timings remain front-end-owned.

use std::sync::Arc;
use std::time::Duration;

/// A fire-and-forget observer of a service's lifecycle and per-run boundaries.
///
/// Every method takes `&self`, returns `()`, and must not block or fault: the
/// engine emits these on its hot path and never inspects a result. Implementations
/// live in the front-end (`afkd-tui`); the engine only ever calls them. The
/// `Send + Sync` bound lets one observer be shared (`Arc`) across every service
/// thread the supervisor spawns.
pub trait Reporter: Send + Sync {
    /// The service's `init` succeeded and its trigger is about to arm (ADR-0012).
    /// Emitted once per service, between `init` and the drive loop — never on an
    /// init fault (the drive is skipped, so the service never arms).
    fn service_armed(&self, service: &str);

    /// The service's pause state changed — `paused` true when it parks `Stopped`,
    /// false when it re-arms (ADR-0026). Emitted by the control seam: a control
    /// `Stop`'s terminal settle and the graceful-drain park report `true`, a
    /// `Start`/`Restart` re-arm reports `false`, and an `autostart false` service is
    /// seeded `true` at boot (ADR-0043).
    fn service_paused(&self, service: &str, paused: bool);

    /// A service is transitioning to `Stopping`. Emitted once per such edge, on the
    /// graceful-drain path (`q`/SIGTERM) at the token-flip of a `Running` service, on a
    /// control `Stop` of a `Running` service at the same flip, and on a control `Stop`
    /// that lands on a `Restarting` service and downgrades its pending re-arm (the
    /// `Restart` itself announced nothing, so that downgrade is the edge's only
    /// announcement). The DSL `afkd_stop` path has no client to paint an optimistic
    /// `Stopping` badge, so the engine announces the edge itself. Never re-emitted for a
    /// service already `Stopping` when the drain reaches it, and never on init fault /
    /// crash / force-quit.
    fn service_stopping(&self, service: &str);

    /// A run began — the service's `on_trigger` body is about to run.
    fn run_started(&self, service: &str);

    /// A breadcrumb-worthy step was entered inside a run (or a lifecycle body):
    /// `breadcrumb` is a short, render-agnostic label (e.g. `"in_worktree"`).
    fn step_entered(&self, service: &str, breadcrumb: &str);

    /// A run finished without faulting; `elapsed` is the engine-measured run
    /// duration (the span the supervisor brackets around the run body).
    fn run_ok(&self, service: &str, elapsed: Duration);

    /// A run faulted; `reason` is the fault's message and `elapsed` is the
    /// engine-measured run duration up to the fault.
    fn run_failed(&self, service: &str, reason: &str, elapsed: Duration);

    /// One `run_agent` step finished, carrying the provider-confirmed per-run usage
    /// the front-end folds into its per-service + session token/cost counters: the
    /// turn count, the total tokens consumed, and the run cost in USD. Each is `Some`
    /// only when the provider's result envelope confirmed it (the
    /// envelope-verification rule); the front-end adds only the present values. Fired
    /// once per agent run, so a run that runs several agents accumulates naturally —
    /// orthogonal to `run_ok`/`run_failed`, which bound the whole run.
    fn agent_finished(
        &self,
        service: &str,
        turns: Option<u32>,
        tokens: Option<u64>,
        cost: Option<f64>,
    );

    /// afkd's own trigger/service diagnostic fired (poll/claim/lifecycle/scratch) —
    /// not a run fault; the front-end surfaces it as a visible error indicator
    /// without counting it as a failed run.
    fn service_error(&self, service: &str, reason: &str);

    /// The service exited **involuntarily** and is no longer running — its `init`
    /// faulted, so the trigger never armed (ADR-0012 §5). Distinct from a transient
    /// run fault ([`run_failed`](Reporter::run_failed), which leaves the service
    /// armed and idle) and from a voluntary control stop
    /// ([`service_paused(true)`](Reporter::service_paused)): the front-end surfaces a
    /// crashed service as a terminal alarm state that a restart (`s`) recovers from.
    fn service_crashed(&self, service: &str, reason: &str);

    /// The service was **force-abandoned** (a manual `Force` on a service wedged in
    /// `Stopping`/`Restarting`, ADR-0026): the supervisor stopped waiting on its (possibly
    /// wedged) thread and force-settled it into a terminal **poisoned** state, leaking the
    /// thread until the daemon exits. `reason` is the poison message the front-end shows;
    /// unlike a plain [`service_crashed`](Reporter::service_crashed), a poisoned service is
    /// **not** re-armable (`s` and `r` are both refused) — a zombie thread may still hold
    /// the trigger's claim — until that thread finally joins, at which point the ordinary
    /// [`service_paused(true)`](Reporter::service_paused) reclaim edge lifts the poison and
    /// the service re-arms with no daemon restart. Defaulted to a no-op so every
    /// existing `Reporter` (and test-double) keeps compiling untouched — only the observing
    /// front-end reporters override it.
    fn service_abandoned(&self, service: &str, reason: &str) {
        let _ = (service, reason);
    }

    /// The `afkd_quit` step ran and raised **daemon-wide** quit intent
    /// (ADR-0049 §4): the drive loop folds this onto the same interrupt/`StopToken`
    /// drain `q` uses. The daemon drains and exits 0; the process manager
    /// (`Restart=always`) relaunches it into the freshly-installed binary.
    /// `service` is the service whose body ran the step, carried only for the
    /// bound-name idiom; the intent is process-wide, not per-service. Defaulted to
    /// a no-op so every existing `Reporter` (and test-double) keeps compiling
    /// untouched — only the observing `ChannelReporter` overrides it.
    fn quit_requested(&self, service: &str) {
        let _ = service;
    }

    /// The `afkd_reload` step ran and raised **daemon-wide** reload intent
    /// (ADR-0028): the live reporter enqueues a reload onto the existing coalescing
    /// channel (the one SIGHUP / the wire `reload` feed), and the main loop applies
    /// it — re-read + reconcile + `broadcast_reload_result` — between runs, not
    /// inside the step. `service` is the service whose body ran the step, carried
    /// only for the bound-name idiom; the intent is process-wide, not per-service.
    ///
    /// `Err(reason)` means the reload was **not** queued — the daemon is quitting, and
    /// the restart reads the config anyway (ADR-0026's 2026-10-07 amendment) — and the
    /// body that asked sees `reason` as a `daemon.Error`. Defaulted to a queued no-op so
    /// every existing `Reporter` (and test-double) keeps compiling untouched — only the
    /// live `HeadlessReporter` overrides it.
    fn reload_requested(&self, service: &str) -> Result<(), String> {
        let _ = service;
        Ok(())
    }

    /// The `afkd_queue` step ran and asked for a **lane's** width (ADR-0052 §11): set
    /// `queue` to admit `parallelism` runs at once, at once and in memory only.
    ///
    /// Unlike [`quit_requested`](Reporter::quit_requested) and
    /// [`reload_requested`](Reporter::reload_requested), which only breadcrumb, the live
    /// reporter **applies** this one before returning — neither of their hazards exists
    /// here (see `Interpreter::set_queue_parallelism` in `eval/leaves.rs`), so a body can narrow a lane, do its
    /// work and widen it back within one run. The interpreter holds no registry handle,
    /// which is why the request travels this seam at all.
    ///
    /// `service` is the service whose body ran the step, carried for the bound-name idiom
    /// and for the daemon-log transcript ("a service body did it" is the answer that is
    /// hardest to guess and cheapest to log); the lane itself is shared, not per-service.
    /// Defaulted to a no-op so every existing `Reporter` (and test-double) keeps compiling
    /// untouched — only the live `HeadlessReporter` and its broadcast wrapper override it.
    fn queue_parallelism_requested(&self, service: &str, queue: &str, parallelism: usize) {
        let _ = (service, queue, parallelism);
    }

    /// The run crossed the Phase-1 → Phase-2 **drain edge**: an interrupt arrived and
    /// the supervisor is now stopping after in-flight work. Fired **once** per run, at
    /// the single boundary every drain crosses — SIGINT, SIGTERM, `systemctl stop`, and
    /// `afkd_quit` alike — so an attached front-end can announce the shutdown rather than
    /// only inferring it from per-service `stopping` flips. Unlike every other method
    /// this one is **daemon-wide**, not per-service (there is no bound name to stamp): the
    /// drain is a process fact. Defaulted to a no-op so every existing `Reporter` (and
    /// test-double) keeps compiling untouched — only the daemon host's `BroadcastReporter`
    /// overrides it (to broadcast a `Meta::Quitting` and stamp the attach snapshot).
    fn draining(&self) {}

    /// The service's **next run/poll instant** moved, carried as the `remaining`
    /// [`Duration`] the front-end counts down (ADR-0070 §1/§2). A scheduler
    /// (`interval`/`daily`/`hourly`/`monthly`) reports the remaining to its next run;
    /// a poller reports the remaining to its next *check*. `None` clears it — the
    /// service is stopped, crashed, in-flight, or event-driven (`watch`/`webhook`/`manual`
    /// never call this, so their cell stays blank by construction). Emitted from the
    /// drive loop each beat, so a late attach reads a live countdown rather than a
    /// boot-time freeze; the value is a **remaining duration**, not an absolute instant,
    /// so `afkd @<ip:port> top` never imports a foreign clock's skew (ADR-0070 §2).
    /// Defaulted to a no-op so every existing `Reporter` (and test-double) keeps
    /// compiling untouched — only the daemon host's `BroadcastReporter` overrides it (to
    /// store the deadline the attach snapshot stamps).
    fn service_next_run(&self, service: &str, remaining: Option<Duration>) {
        let _ = (service, remaining);
    }

    /// Blocked at a queue's door: this service's run is in the line for `queue` and has
    /// not run one step yet. Emitted **only when the acquire actually waits** — a free
    /// lane and a re-entrant acquire announce nothing, so an uncontended run is
    /// byte-identical to an unqueued one. The run's
    /// [`run_started`](Reporter::run_started) is the matching close on the runner path
    /// (the lane is taken and the run begins in the same breath); a claim-bearing beat
    /// takes the lane *before* it polls, so it may hold it and claim nothing, and closes
    /// its own wait with [`check_started`](Reporter::check_started) — the window it opens
    /// the instant the lane is won. A wait the stop cuts short is closed by neither — the
    /// drain's own [`service_stopping`](Reporter::service_stopping) lands microseconds
    /// later. Runs only — a service's `init`/`cleanup` never take the lane at all.
    /// Defaulted to a no-op so every existing `Reporter` (and test-double) keeps compiling
    /// untouched — only the observing front-end reporters override it.
    fn queue_waiting(&self, service: &str, queue: &str) {
        let _ = (service, queue);
    }

    /// A poller's beat is about to touch its vendor: it holds its lane (or needed none),
    /// and the identity resolve, the stale-claim reap and the poll+claim that follow are
    /// all network. Tens of seconds for a board that reads a comment per card, and the
    /// beat may claim nothing at all — so this is a *check*, not a run. Also the close of
    /// any [`queue_waiting`](Reporter::queue_waiting) that preceded it: the wait ends
    /// exactly where the check begins.
    ///
    /// Paired with [`check_finished`](Reporter::check_finished), which follows **every**
    /// `check_started`. Defaulted to a no-op so every existing `Reporter` (and test-double)
    /// keeps compiling untouched — only the observing front-end reporters override it.
    fn check_started(&self, service: &str) {
        let _ = service;
    }

    /// The window [`check_started`](Reporter::check_started) opened is closed: the beat is
    /// done touching its vendor, whatever the outcome (an unresolved identity, an empty
    /// poll, a claimed unit run to completion, a caught panic).
    ///
    /// **Contract**: it follows every `check_started`, and it may arrive *after* the run
    /// that check started has already finished — the guard that raises it spans the run.
    /// So every consumer's fold must be a **compare-and-set** on "still checking": a beat
    /// that ran a unit is already back to its armed state when this lands, and a beat a
    /// stop cut is draining. Carries no outcome: what the check found is already told by
    /// the [`run_started`](Reporter::run_started) that did or did not follow it.
    /// Defaulted to a no-op so every existing `Reporter` (and test-double) keeps compiling
    /// untouched — only the observing front-end reporters override it.
    fn check_finished(&self, service: &str) {
        let _ = service;
    }
}

/// The default no-op observer: every method is empty, so attaching it costs
/// nothing and a run with no front-end behaves exactly as before.
pub struct NoopReporter;

impl Reporter for NoopReporter {
    fn service_armed(&self, _service: &str) {}
    fn service_paused(&self, _service: &str, _paused: bool) {}
    fn service_stopping(&self, _service: &str) {}
    fn run_started(&self, _service: &str) {}
    fn step_entered(&self, _service: &str, _breadcrumb: &str) {}
    fn run_ok(&self, _service: &str, _elapsed: Duration) {}
    fn run_failed(&self, _service: &str, _reason: &str, _elapsed: Duration) {}
    fn agent_finished(
        &self,
        _service: &str,
        _turns: Option<u32>,
        _tokens: Option<u64>,
        _cost: Option<f64>,
    ) {
    }
    fn service_error(&self, _service: &str, _reason: &str) {}
    fn service_crashed(&self, _service: &str, _reason: &str) {}
    fn service_abandoned(&self, _service: &str, _reason: &str) {}
    fn quit_requested(&self, _service: &str) {}
    fn reload_requested(&self, _service: &str) -> Result<(), String> {
        Ok(())
    }
    fn queue_parallelism_requested(&self, _service: &str, _queue: &str, _parallelism: usize) {}
    fn draining(&self) {}
    fn service_next_run(&self, _service: &str, _remaining: Option<Duration>) {}
    fn queue_waiting(&self, _service: &str, _queue: &str) {}
    fn check_started(&self, _service: &str) {}
    fn check_finished(&self, _service: &str) {}
}

/// The value carried in the [`RunContext`](crate::context::RunContext): a shared
/// [`Reporter`] bound to one service's name, with thin forwarders that stamp the
/// name so a step need only say *what* happened, not *which* service.
///
/// Cloned freely (an `Arc` + a `String`) so the context's `..self.clone()`
/// builders propagate it for free, and stamped onto the per-run/per-body context
/// by the [`ReportingRunner`](crate::supervisor::ReportingRunner) so the
/// interpreter can read `ctx.report` to emit per-step breadcrumbs.
#[derive(Clone)]
pub struct ReportHandle {
    reporter: Arc<dyn Reporter>,
    service: String,
}

impl std::fmt::Debug for ReportHandle {
    /// Print the bound service name and a placeholder for the trait object — the
    /// `Arc<dyn Reporter>` is not `Debug` (the trait carries only `Send + Sync`),
    /// so [`RunContext`](crate::context::RunContext)'s derived `Debug` needs this
    /// hand impl to compile.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReportHandle")
            .field("service", &self.service)
            .field("reporter", &"<reporter>")
            .finish()
    }
}

impl ReportHandle {
    /// A handle bound to no service over the zero-cost [`NoopReporter`] — the
    /// context default, so a step always has a handle to call and never has to
    /// branch on an absent observer.
    pub fn noop() -> Self {
        Self {
            reporter: Arc::new(NoopReporter),
            service: String::new(),
        }
    }

    /// A handle forwarding to `reporter`, binding `service` onto every event.
    pub fn new(reporter: Arc<dyn Reporter>, service: impl Into<String>) -> Self {
        Self {
            reporter,
            service: service.into(),
        }
    }

    /// Forward [`Reporter::service_armed`] for the bound service.
    pub fn service_armed(&self) {
        self.reporter.service_armed(&self.service);
    }

    /// Forward [`Reporter::service_paused`] for the bound service.
    pub fn service_paused(&self, paused: bool) {
        self.reporter.service_paused(&self.service, paused);
    }

    /// Forward [`Reporter::service_stopping`] for the bound service.
    pub fn service_stopping(&self) {
        self.reporter.service_stopping(&self.service);
    }

    /// Forward [`Reporter::queue_waiting`] for the bound service.
    pub fn queue_waiting(&self, queue: &str) {
        self.reporter.queue_waiting(&self.service, queue);
    }

    /// Forward [`Reporter::check_started`] for the bound service.
    pub fn check_started(&self) {
        self.reporter.check_started(&self.service);
    }

    /// Forward [`Reporter::check_finished`] for the bound service.
    pub fn check_finished(&self) {
        self.reporter.check_finished(&self.service);
    }

    /// Forward [`Reporter::run_started`] for the bound service.
    pub fn run_started(&self) {
        self.reporter.run_started(&self.service);
    }

    /// Forward [`Reporter::step_entered`] for the bound service.
    pub fn step_entered(&self, breadcrumb: &str) {
        self.reporter.step_entered(&self.service, breadcrumb);
    }

    /// Forward [`Reporter::run_ok`] for the bound service.
    pub fn run_ok(&self, elapsed: Duration) {
        self.reporter.run_ok(&self.service, elapsed);
    }

    /// Forward [`Reporter::run_failed`] for the bound service.
    pub fn run_failed(&self, reason: &str, elapsed: Duration) {
        self.reporter.run_failed(&self.service, reason, elapsed);
    }

    /// Forward [`Reporter::agent_finished`] for the bound service.
    pub fn agent_finished(&self, turns: Option<u32>, tokens: Option<u64>, cost: Option<f64>) {
        self.reporter
            .agent_finished(&self.service, turns, tokens, cost);
    }

    /// Forward [`Reporter::service_error`] for the bound service.
    pub fn service_error(&self, reason: &str) {
        self.reporter.service_error(&self.service, reason);
    }

    /// Forward [`Reporter::service_crashed`] for the bound service.
    pub fn service_crashed(&self, reason: &str) {
        self.reporter.service_crashed(&self.service, reason);
    }

    /// Forward [`Reporter::service_abandoned`] for the bound service.
    pub fn service_abandoned(&self, reason: &str) {
        self.reporter.service_abandoned(&self.service, reason);
    }

    /// Forward [`Reporter::quit_requested`] for the bound service.
    pub fn quit_requested(&self) {
        self.reporter.quit_requested(&self.service);
    }

    /// Forward [`Reporter::reload_requested`] for the bound service, and its answer.
    pub fn reload_requested(&self) -> Result<(), String> {
        self.reporter.reload_requested(&self.service)
    }

    /// Forward [`Reporter::queue_parallelism_requested`] for the bound service.
    pub fn queue_parallelism_requested(&self, queue: &str, parallelism: usize) {
        self.reporter
            .queue_parallelism_requested(&self.service, queue, parallelism);
    }

    /// Forward [`Reporter::service_next_run`] for the bound service.
    pub fn next_run(&self, remaining: Option<Duration>) {
        self.reporter.service_next_run(&self.service, remaining);
    }
}

impl Default for ReportHandle {
    fn default() -> Self {
        Self::noop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A test double recording every forwarded event as a tagged string — including the
    /// `elapsed`/`turns`/`tokens`/`cost` **payloads**, which is why it is not
    /// [`crate::testutil::RecordingReporter`]: the shared recorder deliberately discards
    /// them (30+ supervisor vectors match `run_ok:{svc}` exactly), and the subject here
    /// is precisely that [`ReportHandle`] forwards every argument intact. It also lives
    /// in the trait's own module, where the double *is* the subject's mirror.
    struct Recorder(Mutex<Vec<String>>);

    impl Reporter for Recorder {
        fn service_armed(&self, service: &str) {
            self.0.lock().unwrap().push(format!("armed:{service}"));
        }
        fn service_paused(&self, service: &str, paused: bool) {
            self.0
                .lock()
                .unwrap()
                .push(format!("paused:{service}:{paused}"));
        }
        fn service_stopping(&self, service: &str) {
            self.0.lock().unwrap().push(format!("stopping:{service}"));
        }
        fn run_started(&self, service: &str) {
            self.0.lock().unwrap().push(format!("started:{service}"));
        }
        fn step_entered(&self, service: &str, breadcrumb: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("step:{service}:{breadcrumb}"));
        }
        fn run_ok(&self, service: &str, elapsed: Duration) {
            self.0
                .lock()
                .unwrap()
                .push(format!("ok:{service}:{}", elapsed.as_millis()));
        }
        fn run_failed(&self, service: &str, reason: &str, elapsed: Duration) {
            self.0
                .lock()
                .unwrap()
                .push(format!("failed:{service}:{reason}:{}", elapsed.as_millis()));
        }
        fn agent_finished(
            &self,
            service: &str,
            turns: Option<u32>,
            tokens: Option<u64>,
            cost: Option<f64>,
        ) {
            self.0.lock().unwrap().push(format!(
                "agent:{service}:{:?}:{:?}:{:?}",
                turns, tokens, cost
            ));
        }
        fn service_error(&self, service: &str, reason: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("service_error:{service}:{reason}"));
        }
        fn service_crashed(&self, service: &str, reason: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("crashed:{service}:{reason}"));
        }
        fn service_abandoned(&self, service: &str, reason: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("abandoned:{service}:{reason}"));
        }
        fn draining(&self) {
            self.0.lock().unwrap().push("draining".to_string());
        }
        fn service_next_run(&self, service: &str, remaining: Option<Duration>) {
            self.0.lock().unwrap().push(format!(
                "next_run:{service}:{:?}",
                remaining.map(|d| d.as_millis())
            ));
        }
        fn queue_waiting(&self, service: &str, queue: &str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("queued:{service}:{queue}"));
        }
        fn check_started(&self, service: &str) {
            self.0.lock().unwrap().push(format!("checking:{service}"));
        }
        fn check_finished(&self, service: &str) {
            self.0.lock().unwrap().push(format!("check_done:{service}"));
        }
    }

    #[test]
    fn handle_binds_the_service_name_onto_every_forwarder() {
        let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
        let handle = ReportHandle::new(rec.clone(), "svc");
        handle.service_armed();
        handle.service_stopping();
        handle.run_started();
        handle.step_entered("in_worktree");
        handle.run_ok(Duration::from_millis(29));
        handle.run_failed("boom", Duration::from_millis(7));
        handle.agent_finished(Some(3), Some(20_078), Some(0.05));
        handle.service_error("board unreachable");
        handle.service_abandoned("force-stopped; thread abandoned");
        handle.next_run(Some(Duration::from_millis(1800)));
        handle.next_run(None);
        handle.queue_waiting("ops::heavy");
        handle.check_started();
        handle.check_finished();
        assert_eq!(
            *rec.0.lock().unwrap(),
            vec![
                "armed:svc",
                "stopping:svc",
                "started:svc",
                "step:svc:in_worktree",
                // The engine-measured `elapsed` forwards verbatim through the handle.
                "ok:svc:29",
                "failed:svc:boom:7",
                // The per-run usage forwards verbatim through the handle.
                "agent:svc:Some(3):Some(20078):Some(0.05)",
                "service_error:svc:board unreachable",
                "abandoned:svc:force-stopped; thread abandoned",
                // The next-run countdown forwards through the handle, `Some` and `None`.
                "next_run:svc:Some(1800)",
                "next_run:svc:None",
                // The lane forwards verbatim, with the bound service stamped onto it.
                "queued:svc:ops::heavy",
                // The check pair carries no lane — only the bound service, on both edges.
                "checking:svc",
                "check_done:svc",
            ],
        );
    }

    #[test]
    fn noop_reporter_every_method_is_an_inert_no_op() {
        // Drive every method through `&dyn Reporter` so each empty body is hit,
        // including `service_paused` (which the control seam does emit).
        let reporter: &dyn Reporter = &NoopReporter;
        reporter.service_armed("svc");
        reporter.service_paused("svc", true);
        reporter.service_stopping("svc");
        reporter.run_started("svc");
        reporter.step_entered("svc", "in_worktree");
        reporter.run_ok("svc", Duration::from_millis(29));
        reporter.run_failed("svc", "boom", Duration::from_millis(7));
        reporter.agent_finished("svc", Some(1), Some(100), Some(0.01));
        reporter.service_error("svc", "board unreachable");
        reporter.service_crashed("svc", "init failed");
        reporter.service_abandoned("svc", "force-stopped; thread abandoned");
        // The two the daemon reaches only through a step: without them the test's name
        // ("every method") overstated what it drove.
        reporter.quit_requested("svc");
        assert_eq!(reporter.reload_requested("svc"), Ok(()));
        reporter.draining();
        reporter.service_next_run("svc", Some(Duration::from_millis(1800)));
        reporter.service_next_run("svc", None);
        reporter.queue_waiting("svc", "ops::heavy");
        reporter.check_started("svc");
        reporter.check_finished("svc");
    }

    /// Silence by omission: a `Reporter` that overrides **nothing** optional still
    /// compiles and stays inert. This is the contract the defaulted arms' doc comments
    /// assert — "every existing `Reporter` (and test-double) keeps compiling untouched"
    /// — and it is what lets a new event be added without touching the ~10 reporters in
    /// the tree. `Unaware` implements only the required methods; each defaulted one is
    /// then driven through `&dyn Reporter` (so the trait's own body runs, not an
    /// override) and must neither panic nor reach the recorder.
    #[test]
    fn a_reporter_that_overrides_nothing_optional_stays_inert() {
        struct Unaware(Mutex<Vec<String>>);
        impl Reporter for Unaware {
            fn service_armed(&self, service: &str) {
                self.0.lock().unwrap().push(format!("armed:{service}"));
            }
            fn service_paused(&self, _service: &str, _paused: bool) {}
            fn service_stopping(&self, _service: &str) {}
            fn run_started(&self, _service: &str) {}
            fn step_entered(&self, _service: &str, _breadcrumb: &str) {}
            fn run_ok(&self, _service: &str, _elapsed: Duration) {}
            fn run_failed(&self, _service: &str, _reason: &str, _elapsed: Duration) {}
            fn agent_finished(
                &self,
                _service: &str,
                _turns: Option<u32>,
                _tokens: Option<u64>,
                _cost: Option<f64>,
            ) {
            }
            fn service_error(&self, _service: &str, _reason: &str) {}
            fn service_crashed(&self, _service: &str, _reason: &str) {}
        }

        let unaware = Unaware(Mutex::new(Vec::new()));
        let reporter: &dyn Reporter = &unaware;
        reporter.service_abandoned(
            "lunchbox::develop",
            "force-stopped; thread abandoned — it reclaims once the thread finishes",
        );
        reporter.quit_requested("lunchbox::develop");
        assert_eq!(
            reporter.reload_requested("lunchbox::develop"),
            Ok(()),
            "the default queues the reload",
        );
        reporter.draining();
        reporter.service_next_run("lunchbox::develop", Some(Duration::from_secs(16_260)));
        reporter.service_next_run("lunchbox::develop", None);
        reporter.queue_waiting("lunchbox::develop", "lunchbox::heavy");
        reporter.check_started("lunchbox::develop");
        reporter.check_finished("lunchbox::develop");
        assert!(
            unaware.0.lock().unwrap().is_empty(),
            "a defaulted arm is inert: it reaches nothing the reporter did override",
        );
        // And the one method it *did* override still works — the inertia above is the
        // defaults, not a dead reporter.
        reporter.service_armed("lunchbox::develop");
        assert_eq!(
            *unaware.0.lock().unwrap(),
            vec!["armed:lunchbox::develop".to_string()]
        );
    }

    #[test]
    fn default_handle_is_the_noop_handle() {
        // `ReportHandle::default()` is the zero-cost no-op handle: every forwarder
        // is inert and the Debug carries an empty bound service.
        let handle = ReportHandle::default();
        handle.service_armed();
        handle.run_ok(Duration::ZERO);
        assert!(format!("{handle:?}").contains("\"\""));
    }

    #[test]
    fn handle_forwards_service_paused_with_the_bound_name() {
        // Covers the paused forwarder and the recorder's paused arm.
        let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
        ReportHandle::new(rec.clone(), "svc").service_paused(true);
        assert_eq!(*rec.0.lock().unwrap(), vec!["paused:svc:true"]);
    }

    #[test]
    fn noop_handle_is_inert_and_debug_hides_the_reporter() {
        let handle = ReportHandle::noop();
        // Every forwarder is a no-op (it does not panic and records nothing).
        handle.service_armed();
        handle.run_ok(Duration::ZERO);
        // The hand Debug impl prints the bound service and a reporter placeholder.
        let shown = format!("{handle:?}");
        assert!(shown.contains("service"));
        assert!(shown.contains("<reporter>"));
    }
}
